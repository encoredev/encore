//! API spec frontends: pure functions that turn a spec file's text into its
//! lossless [`crate::ir::SpecContent`] plus extracted endpoints and
//! diagnostics. The salsa layer ([`crate::queries`]) wraps them; nothing here
//! touches the filesystem.
//!
//! Extraction is deliberately a lossy *inventory* — name, route, protocol,
//! doc/tags — never the types. Anything richer reads the stored native spec.
//! See `docs/adr/0001-native-api-spec-storage.md`.

pub(crate) mod framework;
pub mod graphql;
pub mod grpc;
pub mod openapi;

use crate::ir::{Diagnostic, ErrorCode, SourceRange};

/// A file-anchored error diagnostic with no precise span (spec parsing goes
/// through serde/compilers that don't preserve positions). The renderer shows
/// the file; the message carries the location in spec terms ("GET /users").
fn file_error(file_id: u32, message: impl Into<String>) -> Diagnostic {
    Diagnostic::error(
        ErrorCode::InvalidApiSpec,
        message,
        Some(SourceRange::new(file_id, 0, 0)),
    )
}

/// A file-anchored error diagnostic about a sensitive mark (see
/// [`file_error`]).
fn sensitive_mark_error(file_id: u32, message: impl Into<String>) -> Diagnostic {
    Diagnostic::error(
        ErrorCode::InvalidSensitiveMark,
        message,
        Some(SourceRange::new(file_id, 0, 0)),
    )
}

/// Whether `s` is a valid identifier: `[A-Za-z_][A-Za-z0-9_]*`.
pub(crate) fn is_identifier(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}
