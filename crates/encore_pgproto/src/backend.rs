//! Backend (server -> client) message parsing.
//!
//! Parsing is reused wholesale from [`postgres_protocol::message::backend`];
//! this module only adds small *owned* extractors that flatten the upstream
//! `FallibleIterator`-based bodies into the plain values the [`Session`] needs.
//!
//! [`Session`]: crate::Session

use fallible_iterator::FallibleIterator;
use postgres_protocol::Oid;
use postgres_protocol::message::backend::{
    CommandCompleteBody, DataRowBody, ErrorResponseBody, ParameterDescriptionBody,
    RowDescriptionBody,
};

pub use postgres_protocol::message::backend::Message as BackendMessage;

use crate::trace::{Column, PgError};

/// The number of column values in a `DataRow`.
pub fn data_row_len(body: &DataRowBody) -> usize {
    // `ranges()` yields one item per column; count them, ignoring malformed
    // trailing bytes (a tracer should never panic on odd input).
    body.ranges().count().unwrap_or(0)
}

/// The columns described by a `RowDescription`.
pub fn row_description_columns(body: &RowDescriptionBody) -> Vec<Column> {
    let mut out = Vec::new();
    let mut fields = body.fields();
    while let Ok(Some(f)) = fields.next() {
        out.push(Column {
            name: f.name().to_string(),
            table_oid: f.table_oid(),
            column_id: f.column_id(),
            type_oid: f.type_oid(),
            format: f.format(),
        });
    }
    out
}

/// The parameter type OIDs described by a `ParameterDescription`.
pub fn parameter_oids(body: &ParameterDescriptionBody) -> Vec<Oid> {
    let mut out = Vec::new();
    let mut params = body.parameters();
    while let Ok(Some(oid)) = params.next() {
        out.push(oid);
    }
    out
}

/// Parse a `CommandComplete` tag (e.g. `"INSERT 0 3"`, `"SELECT 5"`,
/// `"UPDATE 2"`) into its command tag and, when present, the affected/returned
/// row count (the trailing integer).
pub fn command_tag(body: &CommandCompleteBody) -> (String, Option<u64>) {
    let tag = body.tag().unwrap_or("").to_string();
    // The row count is the last whitespace-separated token, when it parses as
    // an integer. For `INSERT` the format is `INSERT <oid> <rows>`.
    let rows = tag
        .rsplit(' ')
        .next()
        .and_then(|t| t.parse::<u64>().ok())
        // A bare tag with no count (e.g. "BEGIN") must not be read as a count.
        .filter(|_| tag.contains(' '));
    (tag, rows)
}

/// Extract the `code`/`message`/`severity` fields from an `ErrorResponse`.
pub fn error_fields(body: &ErrorResponseBody) -> PgError {
    let mut err = PgError::default();
    let mut fields = body.fields();
    while let Ok(Some(field)) = fields.next() {
        let value = String::from_utf8_lossy(field.value_bytes()).into_owned();
        match field.type_() {
            b'S' | b'V' if err.severity.is_none() => err.severity = Some(value),
            b'C' => err.code = Some(value),
            b'M' => err.message = value,
            _ => {}
        }
    }
    err
}
