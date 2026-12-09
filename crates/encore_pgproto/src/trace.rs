//! The trace data model.
//!
//! [`Event`]s are the streaming output of a [`Session`](crate::Session) — one
//! per protocol milestone. [`TraceRecorder`] is an optional higher-level
//! accumulator that folds events into a `Vec<`[`Operation`]`>`, joining each
//! executed query with its arguments, canonical form, rows scanned, and
//! outcome — the concrete "trace of operations" a consumer would store per test.

use crate::value::ParamValue;
use postgres_protocol::Oid;

/// A column described by a `RowDescription`.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Column {
    /// Column name.
    pub name: String,
    /// OID of the source table, or 0 if not from a table.
    pub table_oid: Oid,
    /// Attribute number of the column, or 0.
    pub column_id: i16,
    /// The column's data type OID.
    pub type_oid: Oid,
    /// Wire format code (0 = text, 1 = binary).
    pub format: i16,
}

/// The transaction status reported by `ReadyForQuery`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum TxnStatus {
    /// Idle — not in a transaction (`'I'`).
    Idle,
    /// In a transaction block (`'T'`).
    InTransaction,
    /// In a failed transaction block (`'E'`).
    Failed,
    /// An unrecognized status byte.
    Unknown(u8),
}

impl TxnStatus {
    pub(crate) fn from_byte(b: u8) -> TxnStatus {
        match b {
            b'I' => TxnStatus::Idle,
            b'T' => TxnStatus::InTransaction,
            b'E' => TxnStatus::Failed,
            other => TxnStatus::Unknown(other),
        }
    }
}

/// An error reported by the server (`ErrorResponse`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct PgError {
    /// SQLSTATE code (e.g. `"23505"`), if present.
    pub code: Option<String>,
    /// Human-readable message.
    pub message: String,
    /// Severity (e.g. `"ERROR"`), if present.
    pub severity: Option<String>,
}

/// A milestone in the protocol stream, emitted by [`Session`](crate::Session).
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Event {
    /// A simple-protocol query was submitted.
    SimpleQuery {
        /// The SQL text.
        sql: String,
        /// The canonicalized form, if canonicalization succeeded.
        canonical: Option<String>,
    },
    /// A prepared statement was created (`Parse`).
    Prepare {
        /// Statement name (empty = unnamed).
        statement: String,
        /// The SQL text.
        sql: String,
        /// The canonicalized form, if canonicalization succeeded.
        canonical: Option<String>,
        /// Explicitly declared parameter type OIDs.
        param_types: Vec<Oid>,
    },
    /// A portal was bound to a statement (`Bind`).
    Bind {
        /// Portal name (empty = unnamed).
        portal: String,
        /// Source statement name.
        statement: String,
        /// Decoded bound parameter values.
        params: Vec<ParamValue>,
    },
    /// A portal was executed (`Execute`).
    Execute {
        /// Portal name.
        portal: String,
        /// Source statement name.
        statement: String,
        /// The SQL text of the underlying statement.
        sql: String,
        /// The canonicalized form, if available.
        canonical: Option<String>,
        /// Row limit; `0` means "no limit".
        max_rows: i32,
    },
    /// The result shape of a query/portal was described.
    RowDescription {
        /// The result columns.
        columns: Vec<Column>,
    },
    /// Rows were scanned for the in-flight execute.
    Rows {
        /// The portal the rows came from, if known.
        portal: Option<String>,
        /// Number of rows scanned during this execute.
        scanned: u64,
        /// True if the execute stopped at `max_rows` (`PortalSuspended`) rather
        /// than running to completion — i.e. a partial cursor fetch.
        suspended: bool,
    },
    /// A command finished (`CommandComplete`).
    CommandComplete {
        /// The raw command tag (e.g. `"INSERT 0 3"`).
        tag: String,
        /// The affected/returned row count parsed from the tag.
        rows_affected: Option<u64>,
    },
    /// A prepared statement was closed.
    CloseStatement {
        /// Statement name.
        name: String,
    },
    /// A portal was closed.
    ClosePortal {
        /// Portal name.
        name: String,
    },
    /// The server reported an error.
    Error(PgError),
    /// The server is ready for the next query.
    ReadyForQuery {
        /// The transaction status.
        txn_status: TxnStatus,
    },
}

/// The kind of operation an [`Operation`] represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum OperationKind {
    /// A simple-protocol query.
    SimpleQuery,
    /// An extended-protocol `Parse` (prepared statement creation).
    Prepare,
    /// An extended-protocol `Execute` of a portal.
    Execute,
}

/// A single recorded database operation, assembled from the event stream.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Operation {
    /// What kind of operation this is.
    pub kind: OperationKind,
    /// The SQL text.
    pub sql: String,
    /// The canonicalized form, if available.
    pub canonical: Option<String>,
    /// Bound argument values (extended-protocol executes only).
    pub args: Vec<ParamValue>,
    /// The prepared-statement name, if any.
    pub statement: Option<String>,
    /// The portal name, if any.
    pub portal: Option<String>,
    /// Rows scanned (for queries that return rows).
    pub rows_scanned: Option<u64>,
    /// True if a cursor fetch was suspended at its row limit.
    pub cursor_suspended: bool,
    /// The command-complete tag, if the command finished.
    pub command_tag: Option<String>,
    /// The affected/returned row count from the command tag.
    pub rows_affected: Option<u64>,
    /// The error, if the operation failed.
    pub error: Option<PgError>,
}

impl Operation {
    fn new(kind: OperationKind, sql: String, canonical: Option<String>) -> Operation {
        Operation {
            kind,
            sql,
            canonical,
            args: Vec::new(),
            statement: None,
            portal: None,
            rows_scanned: None,
            cursor_suspended: false,
            command_tag: None,
            rows_affected: None,
            error: None,
        }
    }
}

/// Folds a stream of [`Event`]s into a list of completed [`Operation`]s.
///
/// Feed it every event a [`Session`](crate::Session) emits; call
/// [`take`](TraceRecorder::take) (or [`operations`](TraceRecorder::operations))
/// to read the accumulated trace.
#[derive(Debug, Default)]
pub struct TraceRecorder {
    operations: Vec<Operation>,
    /// Index of the operation currently accumulating results, if any.
    current: Option<usize>,
    /// Args from the most recent `Bind`, attached to the next `Execute`.
    pending_args: Option<Vec<ParamValue>>,
}

impl TraceRecorder {
    /// Create an empty recorder.
    pub fn new() -> TraceRecorder {
        TraceRecorder::default()
    }

    /// Record a single event.
    pub fn record(&mut self, event: &Event) {
        match event {
            Event::SimpleQuery { sql, canonical } => {
                self.push(Operation::new(
                    OperationKind::SimpleQuery,
                    sql.clone(),
                    canonical.clone(),
                ));
            }
            Event::Prepare {
                statement,
                sql,
                canonical,
                ..
            } => {
                let mut op = Operation::new(OperationKind::Prepare, sql.clone(), canonical.clone());
                op.statement = Some(statement.clone());
                // A Prepare is complete on its own; it accumulates no results.
                self.operations.push(op);
                self.current = None;
            }
            Event::Execute {
                portal,
                statement,
                sql,
                canonical,
                ..
            } => {
                let mut op = Operation::new(OperationKind::Execute, sql.clone(), canonical.clone());
                op.portal = Some(portal.clone());
                op.statement = Some(statement.clone());
                op.args = self.pending_args.take().unwrap_or_default();
                self.push(op);
            }
            Event::Bind { params, .. } => {
                // Remember the most recent bind's args to attach to the next Execute.
                self.pending_args = Some(params.clone());
            }
            Event::Rows {
                scanned, suspended, ..
            } => {
                if let Some(op) = self.current_op() {
                    op.rows_scanned = Some(op.rows_scanned.unwrap_or(0) + scanned);
                    op.cursor_suspended = *suspended;
                }
            }
            Event::CommandComplete { tag, rows_affected } => {
                if let Some(op) = self.current_op() {
                    op.command_tag = Some(tag.clone());
                    op.rows_affected = *rows_affected;
                }
                self.current = None;
            }
            Event::Error(err) => {
                if let Some(op) = self.current_op() {
                    op.error = Some(err.clone());
                }
                self.current = None;
            }
            Event::RowDescription { .. }
            | Event::CloseStatement { .. }
            | Event::ClosePortal { .. }
            | Event::ReadyForQuery { .. } => {}
        }
    }

    /// The accumulated operations.
    pub fn operations(&self) -> &[Operation] {
        &self.operations
    }

    /// Take ownership of the accumulated operations, resetting the recorder.
    pub fn take(&mut self) -> Vec<Operation> {
        self.current = None;
        self.pending_args = None;
        std::mem::take(&mut self.operations)
    }

    fn push(&mut self, op: Operation) {
        self.operations.push(op);
        self.current = Some(self.operations.len() - 1);
    }

    fn current_op(&mut self) -> Option<&mut Operation> {
        self.current.map(move |i| &mut self.operations[i])
    }
}
