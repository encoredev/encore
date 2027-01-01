//! A database's errors as every SDK reports them: a [`DatabaseError`] with
//! the server's fields and an [`ErrorCode`] that classifies its SQLSTATE.
//!
//! The Rust, TypeScript and Python SDKs read these through the core. Go,
//! which decodes the FFI's fields itself, holds a copy of the SQLSTATE table
//! (`sqlerr.MapCode`), which its tests check against
//! `postgres/testdata/error_codes.json`, written from this. The code an API
//! answers one with is [`crate::api::ErrCode::from_sqlstate`] of its
//! SQLSTATE.

use std::fmt;

use tokio_postgres::error::DbError;

use super::Error;

/// Categorized Postgres error codes derived from SQLSTATE for common
/// application-handled errors. Unmapped SQLSTATE values use [`ErrorCode::Other`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ErrorCode {
    /// Any other SQLSTATE not covered by the variants below.
    Other,
    /// A `NOT NULL` constraint was violated (`23502`).
    NotNullViolation,
    /// A foreign key constraint was violated (`23503`).
    ForeignKeyViolation,
    /// A unique constraint was violated (`23505`).
    UniqueViolation,
    /// A check constraint was violated (`23514`).
    CheckViolation,
    /// An exclusion constraint was violated (`23P01`).
    ExcludeViolation,
    /// A statement ran in a transaction that was already aborted by an earlier
    /// error (`25P02`).
    TransactionFailed,
    /// A deadlock was detected (`40P01`).
    DeadlockDetected,
    /// The server rejected the connection because its connection limit was
    /// reached (`53300`).
    TooManyConnections,
    /// A `SERIALIZABLE` or `REPEATABLE READ` transaction conflicted with a
    /// concurrent transaction (`40001`); retrying may succeed.
    SerializationFailure,
    /// A write was attempted in a read-only transaction (`25006`), such as on
    /// a read handle.
    ReadOnlyTransaction,
    /// A lock could not be acquired without waiting (`55P03`), such as with
    /// `FOR UPDATE NOWAIT` or `lock_timeout`.
    LockNotAvailable,
    /// The statement was canceled (`57014`), either by a timeout or explicitly.
    QueryCanceled,
    /// The database could not be reached or the connection was lost (class `08`).
    ConnectionFailure,
}

impl ErrorCode {
    /// Every code.
    pub const ALL: [ErrorCode; 14] = [
        ErrorCode::Other,
        ErrorCode::NotNullViolation,
        ErrorCode::ForeignKeyViolation,
        ErrorCode::UniqueViolation,
        ErrorCode::CheckViolation,
        ErrorCode::ExcludeViolation,
        ErrorCode::TransactionFailed,
        ErrorCode::DeadlockDetected,
        ErrorCode::TooManyConnections,
        ErrorCode::SerializationFailure,
        ErrorCode::ReadOnlyTransaction,
        ErrorCode::LockNotAvailable,
        ErrorCode::QueryCanceled,
        ErrorCode::ConnectionFailure,
    ];

    /// The code as every SDK spells it: `"unique_violation"`.
    pub const fn as_str(self) -> &'static str {
        match self {
            ErrorCode::Other => "other",
            ErrorCode::NotNullViolation => "not_null_violation",
            ErrorCode::ForeignKeyViolation => "foreign_key_violation",
            ErrorCode::UniqueViolation => "unique_violation",
            ErrorCode::CheckViolation => "check_violation",
            ErrorCode::ExcludeViolation => "exclude_violation",
            ErrorCode::TransactionFailed => "transaction_failed",
            ErrorCode::DeadlockDetected => "deadlock_detected",
            ErrorCode::TooManyConnections => "too_many_connections",
            ErrorCode::SerializationFailure => "serialization_failure",
            ErrorCode::ReadOnlyTransaction => "read_only_transaction",
            ErrorCode::LockNotAvailable => "lock_not_available",
            ErrorCode::QueryCanceled => "query_canceled",
            ErrorCode::ConnectionFailure => "connection_failure",
        }
    }

    /// The code of SQLSTATE `sqlstate`; [`ErrorCode::Other`] for one not in
    /// the table. See
    /// <https://www.postgresql.org/docs/current/errcodes-appendix.html>.
    pub fn from_sqlstate(sqlstate: &str) -> ErrorCode {
        match sqlstate {
            "23502" => ErrorCode::NotNullViolation,
            "23503" => ErrorCode::ForeignKeyViolation,
            "23505" => ErrorCode::UniqueViolation,
            "23514" => ErrorCode::CheckViolation,
            "23P01" => ErrorCode::ExcludeViolation,
            "25P02" => ErrorCode::TransactionFailed,
            "40P01" => ErrorCode::DeadlockDetected,
            "53300" => ErrorCode::TooManyConnections,
            "40001" => ErrorCode::SerializationFailure,
            "25006" => ErrorCode::ReadOnlyTransaction,
            "55P03" => ErrorCode::LockNotAvailable,
            "57014" => ErrorCode::QueryCanceled,
            s if s.len() == 5 && s.starts_with("08") => ErrorCode::ConnectionFailure,
            _ => ErrorCode::Other,
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An error reported by Postgres, or a connection failure.
///
/// Connection failures use [`DatabaseError::CONNECTION_FAILURE_SQLSTATE`],
/// [`ErrorCode::ConnectionFailure`], the client error message, and empty
/// [`ErrorDetails`].
///
/// Fields in [`ErrorDetails`] are populated only when Postgres includes them
/// for that error (see
/// <https://www.postgresql.org/docs/current/protocol-error-fields.html>).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseError {
    /// What kind of error it is, by its SQLSTATE.
    pub code: ErrorCode,
    /// The SQLSTATE: `"23505"`.
    pub sql_state: String,
    /// `ERROR`, `FATAL` or `PANIC`.
    pub severity: String,
    /// The primary message: accurate, terse, one line.
    pub message: String,
    /// The optional fields, boxed so the error stays small: a `Result` with
    /// it costs little where nothing fails. [`DatabaseError::detail`] and the
    /// other accessors read them.
    pub details: Box<ErrorDetails>,
}

/// The optional fields of a [`DatabaseError`]: the server sends each only
/// for some errors.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ErrorDetails {
    /// A secondary message with more detail, such as the key a unique
    /// violation conflicted on.
    pub detail: Option<String>,
    /// A suggestion what to do about it.
    pub hint: Option<String>,
    /// The schema of the object the error is about.
    pub schema_name: Option<String>,
    /// The table the error is about.
    pub table_name: Option<String>,
    /// The column the error is about.
    pub column_name: Option<String>,
    /// The data type the error is about.
    pub data_type_name: Option<String>,
    /// The constraint the error is about; an index counts as one.
    pub constraint_name: Option<String>,
}

impl DatabaseError {
    /// The SQLSTATE of a database that couldn't be reached:
    /// `sqlclient_unable_to_establish_sqlconnection`.
    pub const CONNECTION_FAILURE_SQLSTATE: &'static str = "08001";

    /// The error the server reported in `err`.
    pub fn from_db_error(err: &DbError) -> Self {
        let opt = |s: Option<&str>| s.filter(|s| !s.is_empty()).map(str::to_owned);
        let sql_state = err.code().code().to_owned();
        Self {
            code: ErrorCode::from_sqlstate(&sql_state),
            sql_state,
            severity: err.severity().to_owned(),
            message: err.message().to_owned(),
            details: Box::new(ErrorDetails {
                detail: opt(err.detail()),
                hint: opt(err.hint()),
                schema_name: opt(err.schema()),
                table_name: opt(err.table()),
                column_name: opt(err.column()),
                data_type_name: opt(err.datatype()),
                constraint_name: opt(err.constraint()),
            }),
        }
    }

    /// A failure to reach the database, or to stay connected to it, which
    /// `message` describes.
    pub fn connection_failure(message: impl Into<String>) -> Self {
        Self {
            code: ErrorCode::ConnectionFailure,
            sql_state: Self::CONNECTION_FAILURE_SQLSTATE.to_owned(),
            severity: "ERROR".to_owned(),
            message: message.into(),
            details: Box::default(),
        }
    }

    /// The error in `err`, if it is one the server reported or a failure to
    /// reach it; `None` for the caller's mistakes, such as a parameter of the
    /// wrong type.
    pub fn from_client_error(err: &tokio_postgres::Error) -> Option<Self> {
        if let Some(db) = err.as_db_error() {
            Some(Self::from_db_error(db))
        } else if err.is_connection_failure() {
            Some(Self::connection_failure(err.to_string()))
        } else {
            None
        }
    }

    /// A secondary message with more detail, such as the key a unique
    /// violation conflicted on.
    pub fn detail(&self) -> Option<&str> {
        self.details.detail.as_deref()
    }

    /// A suggestion what to do about it.
    pub fn hint(&self) -> Option<&str> {
        self.details.hint.as_deref()
    }

    /// The schema of the object the error is about.
    pub fn schema_name(&self) -> Option<&str> {
        self.details.schema_name.as_deref()
    }

    /// The table the error is about.
    pub fn table_name(&self) -> Option<&str> {
        self.details.table_name.as_deref()
    }

    /// The column the error is about.
    pub fn column_name(&self) -> Option<&str> {
        self.details.column_name.as_deref()
    }

    /// The data type the error is about.
    pub fn data_type_name(&self) -> Option<&str> {
        self.details.data_type_name.as_deref()
    }

    /// The constraint the error is about; an index counts as one.
    pub fn constraint_name(&self) -> Option<&str> {
        self.details.constraint_name.as_deref()
    }
}

/// `ERROR: duplicate key value violates unique constraint "users_pkey" (Code
/// unique_violation: SQLSTATE 23505)`, as Go's `postgres.Error` reads.
impl fmt::Display for DatabaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: {} (Code {}: SQLSTATE {})",
            self.severity, self.message, self.code, self.sql_state
        )?;
        if self.sql_state == "42501" {
            f.write_str(INSUFFICIENT_PRIVILEGE_NOTE)?;
        }
        Ok(())
    }
}

impl std::error::Error for DatabaseError {}

/// Said of an `insufficient_privilege` error (42501): what the app's code
/// asks for is what its service is granted, so a use Encore did not see
/// shows up as one.
pub(super) const INSUFFICIENT_PRIVILEGE_NOTE: &str = " (a service is granted the access to a database that its code's \
     uses of it ask for, as Encore finds them; a use it can't see, \
     such as through require(), is granted none)";

impl Error {
    /// The error as a [`DatabaseError`], if it is one the server reported or
    /// a failure to reach the database; `None` for the caller's mistakes,
    /// such as a parameter of the wrong type.
    pub fn database_error(&self) -> Option<DatabaseError> {
        match self {
            Error::DB(err) => DatabaseError::from_client_error(err),
            Error::Closed => Some(DatabaseError::connection_failure(
                "the connection is closed",
            )),
            Error::ConnectTimeout => Some(DatabaseError::connection_failure(
                "timed out waiting for a connection",
            )),
            Error::TestData(why) | Error::UnavailableAccess(why) => {
                Some(DatabaseError::connection_failure(why))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_of_every_sqlstate_in_the_table() {
        let cases = [
            ("23502", ErrorCode::NotNullViolation),
            ("23503", ErrorCode::ForeignKeyViolation),
            ("23505", ErrorCode::UniqueViolation),
            ("23514", ErrorCode::CheckViolation),
            ("23P01", ErrorCode::ExcludeViolation),
            ("25P02", ErrorCode::TransactionFailed),
            ("40P01", ErrorCode::DeadlockDetected),
            ("53300", ErrorCode::TooManyConnections),
            ("40001", ErrorCode::SerializationFailure),
            ("25006", ErrorCode::ReadOnlyTransaction),
            ("55P03", ErrorCode::LockNotAvailable),
            ("57014", ErrorCode::QueryCanceled),
            ("08000", ErrorCode::ConnectionFailure),
            ("08001", ErrorCode::ConnectionFailure),
            ("08006", ErrorCode::ConnectionFailure),
            ("08P01", ErrorCode::ConnectionFailure),
            ("23000", ErrorCode::Other),
            ("40000", ErrorCode::Other),
            ("42601", ErrorCode::Other),
            ("XX000", ErrorCode::Other),
            ("08", ErrorCode::Other),
            ("", ErrorCode::Other),
        ];
        for (sqlstate, want) in cases {
            assert_eq!(ErrorCode::from_sqlstate(sqlstate), want, "{sqlstate:?}");
        }
        // Every code but Other is some SQLSTATE's.
        for code in ErrorCode::ALL {
            assert!(cases.iter().any(|(_, c)| *c == code), "{code}");
        }
    }

    #[test]
    fn display_reads_like_go() {
        let mut err = DatabaseError::connection_failure("connection refused");
        assert_eq!(
            err.to_string(),
            "ERROR: connection refused (Code connection_failure: SQLSTATE 08001)"
        );
        err.sql_state = "42501".into();
        assert!(err.to_string().ends_with(INSUFFICIENT_PRIVILEGE_NOTE));
    }

    /// Small enough that an SDK can hold one in its error unboxed, below
    /// clippy's `result_large_err` limit of 128 bytes.
    #[test]
    fn a_database_error_is_small() {
        assert!(std::mem::size_of::<DatabaseError>() <= 104);
    }

    #[test]
    fn closed_and_timed_out_are_connection_failures() {
        for err in [Error::Closed, Error::ConnectTimeout] {
            let db = err.database_error().expect("a connection failure");
            assert_eq!(db.code, ErrorCode::ConnectionFailure);
            assert_eq!(db.sql_state, "08001");
        }
        let timeout = Error::DB(tokio_postgres::Error::__private_api_timeout());
        assert_eq!(
            timeout.database_error().map(|e| e.code),
            Some(ErrorCode::ConnectionFailure)
        );
    }

    /// Where the table is written for Go, which copies it: its tests check
    /// `sqlerr.MapCode` against this file.
    const FIXTURE: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/postgres/testdata/error_codes.json"
    );

    /// SQLSTATEs the fixture gives the code of: each of the table's, and
    /// some of none.
    const SQLSTATES: &[&str] = &[
        "23502", "23503", "23505", "23514", "23P01", "25P02", "40P01", "53300", "40001", "25006",
        "55P03", "57014", "08000", "08001", "08003", "08006", "08P01", "23000", "40000", "42501",
        "42601", "42P01", "57P01", "XX000", "",
    ];

    fn fixture() -> String {
        let json = |s: &str| serde_json::Value::from(s).to_string();
        let rows = SQLSTATES
            .iter()
            .map(|s| {
                format!(
                    "    {}: {}",
                    json(s),
                    json(ErrorCode::from_sqlstate(s).as_str())
                )
            })
            .collect::<Vec<_>>()
            .join(",\n");
        let codes = ErrorCode::ALL
            .map(|c| format!("    {}", json(c.as_str())))
            .join(",\n");
        format!(
            "{{\n  \"about\": {},\n  \"codes\": [\n{codes}\n  ],\n  \"sqlstate\": {{\n{rows}\n  }}\n}}\n",
            json(
                "Written by encore_sdk_core's postgres::error tests from the core's table: \
                 ENCORE_UPDATE_FIXTURES=1 cargo test -p encore-sdk-core --lib postgres::error"
            ),
        )
    }

    #[test]
    fn fixture_is_current() {
        let want = fixture();
        let value: serde_json::Value = serde_json::from_str(&want).unwrap();
        assert_eq!(
            value["codes"].as_array().unwrap().len(),
            ErrorCode::ALL.len()
        );
        if std::env::var_os("ENCORE_UPDATE_FIXTURES").is_some() {
            std::fs::create_dir_all(std::path::Path::new(FIXTURE).parent().unwrap()).unwrap();
            std::fs::write(FIXTURE, &want).unwrap();
            return;
        }
        let got = std::fs::read_to_string(FIXTURE).unwrap_or_default();
        assert!(
            got == want,
            "{FIXTURE} is not what the core's table says; rewrite it with \
             ENCORE_UPDATE_FIXTURES=1 cargo test -p encore-sdk-core --lib postgres::error"
        );
    }
}
