use crate::ast;
use crate::goast::{GoFile, ToValue};
use crate::goparser;
use crate::scanner;
use crate::token::FileSet;
use bitflags::bitflags;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Mode: u32 {
        const PACKAGE_CLAUSE_ONLY = 1 << 0;
        const IMPORTS_ONLY = 1 << 1;
        const PARSE_COMMENTS = 1 << 2;
        const TRACE = 1 << 3;
        const DECLARATION_ERRORS = 1 << 4;
        const SPURIOUS_ERRORS = 1 << 5;
        const SKIP_OBJECT_RESOLUTION = 1 << 6;
        const ALL_ERRORS = Self::SPURIOUS_ERRORS.bits();
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParseError {
    pub position: crate::token::Position,
    pub message: String,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorList(pub Vec<ParseError>);

impl ErrorList {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParseOutput {
    pub ast: Option<Value>,
    pub errors: Vec<ParseError>,
}

#[derive(Debug, Error)]
pub enum Error {
    #[error("failed to read Go source directory {path}: {source}")]
    ReadDir {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("failed to read Go source file {path}: {source}")]
    ReadFile {
        path: PathBuf,
        source: std::io::Error,
    },
}

/// Parse a Go source file into the typed [`GoFile`] AST, returning an
/// [`ErrorList`] if it does not parse cleanly. This is the normal entry point —
/// the Encore frontend (layer 2) walks the typed nodes directly.
#[tracing::instrument(
    level = "debug",
    skip_all,
    fields(filename = %filename.as_ref(), bytes = src.as_ref().len(), mode = mode.bits())
)]
pub fn parse_file(
    fset: &FileSet,
    filename: impl AsRef<str>,
    src: impl AsRef<[u8]>,
    mode: Mode,
) -> Result<GoFile, ErrorList> {
    let (ast, errors) = parse_file_output(fset, filename, src, mode).map_err(|err| {
        ErrorList(vec![ParseError {
            position: Default::default(),
            message: err.to_string(),
        }])
    })?;
    if errors.is_empty() {
        // `goparser::parse_file` always returns a `GoFile` (an empty one on a
        // fatal failure), so an empty error list means the AST is present.
        Ok(ast.expect("parse produced no errors but no AST"))
    } else {
        Err(ErrorList(errors))
    }
}

/// Parse a Go source file into the typed [`GoFile`] AST together with its
/// diagnostics, without failing on errors (the AST is `None` only on a fatal
/// failure). Use [`parse_file`] when you just want the AST or an error.
pub fn parse_file_output(
    fset: &FileSet,
    filename: impl AsRef<str>,
    src: impl AsRef<[u8]>,
    mode: Mode,
) -> Result<(Option<GoFile>, Vec<ParseError>), Error> {
    let filename = filename.as_ref();
    let src = src.as_ref();
    let file = fset.add_file(filename, -1, src.len() as i32);
    file.set_lines_for_content(src);
    Ok(goparser::parse_file(file, src, parser_mode(mode)))
}

/// Like [`parse_file_output`], but serializes the AST to the JSON `go/ast` shape
/// ([`ParseOutput::ast`] as a [`Value`]) instead of returning the typed tree.
/// Only the Go-oracle golden tests need this form; everything else should use
/// [`parse_file`] / [`parse_file_output`].
#[tracing::instrument(
    level = "debug",
    skip_all,
    fields(filename = %filename.as_ref(), bytes = src.as_ref().len(), mode = mode.bits())
)]
pub fn parse_file_json_output(
    fset: &FileSet,
    filename: impl AsRef<str>,
    src: impl AsRef<[u8]>,
    mode: Mode,
) -> Result<ParseOutput, Error> {
    let (ast, errors) = parse_file_output(fset, filename, src, mode)?;
    let ast = ast.map(|gofile| gofile.to_value(fset));
    tracing::debug!(
        errors = errors.len(),
        has_ast = ast.is_some(),
        "parse file json output produced"
    );
    Ok(ParseOutput { ast, errors })
}

#[tracing::instrument(
    level = "debug",
    skip_all,
    fields(filename = %filename.as_ref(), bytes = src.as_ref().len(), mode = mode.bits())
)]
pub fn parse_expr_output(
    fset: &FileSet,
    filename: impl AsRef<str>,
    src: impl AsRef<[u8]>,
    mode: Mode,
) -> Result<ParseOutput, Error> {
    let filename = filename.as_ref();
    let src = src.as_ref();
    let file = fset.add_file(filename, -1, src.len() as i32);
    file.set_lines_for_content(src);
    let (ast, errors) = goparser::parse_expr(fset, file, src, parser_mode(mode));
    tracing::debug!(
        errors = errors.len(),
        has_ast = ast.is_some(),
        "parse expr output produced"
    );
    Ok(ParseOutput { ast, errors })
}

#[tracing::instrument(
    level = "debug",
    skip_all,
    fields(path = %path.as_ref().display(), mode = mode.bits())
)]
pub fn parse_dir<F>(
    fset: &FileSet,
    path: impl AsRef<Path>,
    mut filter: F,
    mode: Mode,
) -> Result<BTreeMap<String, ast::Package>, Error>
where
    F: FnMut(&fs::DirEntry) -> bool,
{
    let path = path.as_ref();
    let entries = fs::read_dir(path).map_err(|source| Error::ReadDir {
        path: path.to_path_buf(),
        source,
    })?;
    let mut packages: BTreeMap<String, ast::Package> = BTreeMap::new();
    let mut seen_files = 0usize;
    let mut parsed_files = 0usize;

    for entry in entries {
        let entry = entry.map_err(|source| Error::ReadDir {
            path: path.to_path_buf(),
            source,
        })?;
        let file_name = entry.file_name();
        let file_name = file_name.to_string_lossy();
        if !file_name.ends_with(".go") || !filter(&entry) {
            continue;
        }
        seen_files += 1;

        let file_path = entry.path();
        let src = fs::read(&file_path).map_err(|source| Error::ReadFile {
            path: file_path.clone(),
            source,
        })?;
        let filename = file_path.to_string_lossy();
        let parsed = parse_file_json_output(fset, &filename, &src, mode)?;
        let Some(raw) = parsed.ast else {
            tracing::debug!(filename = %filename, errors = parsed.errors.len(), "skipping file without AST");
            continue;
        };
        let file = ast::File::new(raw);
        let Some(name) = file.name().map(str::to_owned) else {
            tracing::debug!(filename = %filename, "skipping file without package name");
            continue;
        };
        parsed_files += 1;
        packages
            .entry(name.clone())
            .or_insert_with(|| ast::Package {
                name,
                files: BTreeMap::new(),
            })
            .files
            .insert(filename.into_owned(), file);
    }

    tracing::debug!(
        files_seen = seen_files,
        files_parsed = parsed_files,
        packages = packages.len(),
        "parse directory complete"
    );
    Ok(packages)
}

#[tracing::instrument(
    level = "debug",
    skip_all,
    fields(filename = %filename.as_ref(), bytes = src.as_ref().len(), mode = mode.bits())
)]
pub fn scan_source(
    filename: impl AsRef<str>,
    src: impl AsRef<[u8]>,
    mode: scanner::Mode,
) -> scanner::ScanOutput {
    let fset = FileSet::new();
    let file = fset.add_file(filename.as_ref(), -1, src.as_ref().len() as i32);
    scanner::Scanner::scan_all(file, src, mode)
}

/// Object resolution (the deprecated `Ident.Obj`/`File.Scope` machinery) is
/// never performed, so always set `SKIP_OBJECT_RESOLUTION`; it has no effect on
/// the produced AST otherwise.
fn parser_mode(mode: Mode) -> Mode {
    mode | Mode::SKIP_OBJECT_RESOLUTION
}
