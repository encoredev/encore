use std::fmt::{Debug, Display};
use std::str::FromStr;

use crate::error::{AppError, StackTrace};
use serde::Serialize;
use serde::ser::SerializeStruct;
use serde_with::{DeserializeFromStr, SerializeDisplay};

use super::PValues;

pub type APIResult<T> = Result<T, Error>;

/// Represents an API Error.
#[derive(Serialize, Debug, Clone)]
pub struct Error {
    pub code: ErrCode,
    pub message: String,
    pub internal_message: Option<String>,
    pub details: ErrDetails,

    #[serde(skip_serializing)]
    pub stack: Option<StackTrace>,

    /// The exception the app's language raised, when the error is one: for
    /// telemetry, never in a response.
    #[serde(skip_serializing)]
    pub exception: Option<Box<Exception>>,
}

/// An exception an SDK's language raised, as OpenTelemetry records one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exception {
    /// Its type, as the language names it: `ValueError`.
    pub type_name: String,
    /// Its message, without the type: `card declined`.
    pub message: String,
    /// Its stack trace in the language's native format.
    pub stacktrace: Option<String>,
}

pub type ErrDetails = Option<Box<PValues>>;

/// ErrorExternal hides internal information on `Error` when it serializes
#[derive(Debug)]
pub struct ExternalError<'a>(&'a Error);

/// Cached environment variable for whether to include internal message in all errors.
static ENCORE_API_INCLUDE_INTERNAL_MESSAGE: once_cell::sync::Lazy<bool> =
    once_cell::sync::Lazy::new(|| {
        std::env::var("ENCORE_API_INCLUDE_INTERNAL_MESSAGE")
            .map(|v| !v.is_empty() && v != "0")
            .unwrap_or(false)
    });

/// Cached environment variable for whether to include the stack in error responses.
static ENCORE_API_INCLUDE_ERROR_STACK: once_cell::sync::Lazy<bool> =
    once_cell::sync::Lazy::new(|| {
        std::env::var("ENCORE_API_INCLUDE_ERROR_STACK")
            .map(|v| !v.is_empty() && v != "0")
            .unwrap_or(false)
    });

impl Serialize for ExternalError<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut error = serializer.serialize_struct("Error", 3)?;
        error.serialize_field("code", &self.0.code)?;
        error.serialize_field("message", &self.0.message)?;
        error.serialize_field("details", &self.0.details)?;

        // Include internal message even in external errors iff the environment variable is set.
        if *ENCORE_API_INCLUDE_INTERNAL_MESSAGE {
            error.serialize_field("internal_message", &self.0.internal_message)?;
        }

        // Do the same for stack traces.
        if *ENCORE_API_INCLUDE_ERROR_STACK {
            error.serialize_field("stack", &self.0.stack)?;
        }

        error.end()
    }
}

impl Error {
    pub fn as_external(&self) -> ExternalError<'_> {
        ExternalError(self)
    }

    pub fn internal<E>(cause: E) -> Self
    where
        E: Into<anyhow::Error>,
    {
        Self {
            code: ErrCode::Internal,
            message: ErrCode::Internal.default_public_message().into(),
            internal_message: Some(format!("{:#?}", cause.into())),
            stack: None,
            details: None,
            exception: None,
        }
    }

    pub fn invalid_argument<S, E>(public_msg: S, cause: E) -> Self
    where
        S: Into<String>,
        E: Into<anyhow::Error>,
    {
        Self {
            code: ErrCode::InvalidArgument,
            message: format!("{}: {:?}", public_msg.into(), cause.into()),
            internal_message: None,
            stack: None,
            details: None,
            exception: None,
        }
    }

    pub fn not_found<S>(public_msg: S) -> Self
    where
        S: Into<String>,
    {
        Self {
            code: ErrCode::NotFound,
            message: public_msg.into(),
            internal_message: None,
            stack: None,
            details: None,
            exception: None,
        }
    }

    pub fn unauthenticated() -> Self {
        Self {
            code: ErrCode::Unauthenticated,
            message: ErrCode::Unauthenticated.default_public_message().into(),
            internal_message: None,
            stack: None,
            details: None,
            exception: None,
        }
    }
}

impl From<Error> for AppError {
    fn from(val: Error) -> Self {
        let message = match val.internal_message {
            Some(ref internal_msg) => format!("{}: {}", val.message, internal_msg),
            None => val.message,
        };
        AppError::new(message)
    }
}

impl From<&Error> for AppError {
    fn from(val: &Error) -> Self {
        let message = match val.internal_message {
            Some(ref internal_msg) => format!("{}: {}", val.message, internal_msg),
            None => val.message.clone(),
        };

        // TODO: capture the JS stack trace for this error
        AppError {
            message,
            stack: vec![],
            cause: None,
        }
    }
}

impl std::error::Error for Error {}

impl Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.internal_message {
            Some(msg) => write!(f, "{msg}"),
            None => write!(f, "{}", self.message),
        }
    }
}

impl AsRef<Error> for Error {
    fn as_ref(&self) -> &Self {
        self
    }
}

/// Represents an API Error.
#[derive(SerializeDisplay, DeserializeFromStr, Debug, Copy, Clone, PartialEq, Eq)]
pub enum ErrCode {
    /// Canceled indicates the operation was canceled (typically by the caller).
    ///
    /// Encore will generate this error code when cancellation is requested.
    Canceled,

    /// Unknown error. An example of where this error may be returned is
    /// if a Status value received from another address space belongs to
    /// an error-space that is not known in this address space. Also
    /// errors raised by APIs that do not return enough error information
    /// may be converted to this error.
    ///
    /// Encore will generate this error code in the above two mentioned cases.
    Unknown,

    /// InvalidArgument indicates client specified an invalid argument.
    /// Note that this differs from FailedPrecondition. It indicates arguments
    /// that are problematic regardless of the state of the system
    /// (e.g., a malformed file name).
    ///
    /// Encore will generate this error code if the request data cannot be parsed.
    InvalidArgument,

    /// DeadlineExceeded means operation expired before completion.
    /// For operations that change the state of the system, this error may be
    /// returned even if the operation has completed successfully. For
    /// example, a successful response from a server could have been delayed
    /// long enough for the deadline to expire.
    ///
    /// Encore will generate this error code when the deadline is exceeded.
    DeadlineExceeded,

    /// NotFound means some requested entity (e.g., file or directory) was
    /// not found.
    ///
    /// Encore will not generate this error code.
    NotFound,

    /// AlreadyExists means an attempt to create an entity failed because one
    /// already exists.
    ///
    /// Encore will not generate this error code.
    AlreadyExists,

    /// PermissionDenied indicates the caller does not have permission to
    /// execute the specified operation. It must not be used for rejections
    /// caused by exhausting some resource (use ResourceExhausted
    /// instead for those errors). It must not be
    /// used if the caller cannot be identified (use Unauthenticated
    /// instead for those errors).
    ///
    /// Encore will not generate this error code.
    PermissionDenied,

    /// ResourceExhausted indicates some resource has been exhausted, perhaps
    /// a per-user quota, or perhaps the entire file system is out of space.
    ///
    /// Encore will generate this error code in out-of-memory and server overload
    /// situations, or when a message is larger than the configured maximum size.
    ResourceExhausted,

    /// FailedPrecondition indicates operation was rejected because the
    /// system is not in a state required for the operation's execution.
    /// For example, directory to be deleted may be non-empty, an rmdir
    /// operation is applied to a non-directory, etc.
    ///
    /// A litmus test that may help a service implementor in deciding
    /// between FailedPrecondition, Aborted, and Unavailable:
    ///  (a) Use Unavailable if the client can retry just the failing call.
    ///  (b) Use Aborted if the client should retry at a higher-level
    ///      (e.g., restarting a read-modify-write sequence).
    ///  (c) Use FailedPrecondition if the client should not retry until
    ///      the system state has been explicitly fixed. E.g., if an "rmdir"
    ///      fails because the directory is non-empty, FailedPrecondition
    ///      should be returned since the client should not retry unless
    ///      they have first fixed up the directory by deleting files from it.
    ///  (d) Use FailedPrecondition if the client performs conditional
    ///      Get/Update/Delete on a resource and the resource on the
    ///      server does not match the condition. E.g., conflicting
    ///      read-modify-write on the same resource.
    ///
    /// Encore will not generate this error code.
    FailedPrecondition,

    /// Aborted indicates the operation was aborted, typically due to a
    /// concurrency issue like sequencer check failures, transaction aborts,
    /// etc.
    ///
    /// See litmus test above for deciding between FailedPrecondition,
    /// Aborted, and Unavailable.
    Aborted,

    /// OutOfRange means operation was attempted past the valid range.
    /// E.g., seeking or reading past end of file.
    ///
    /// Unlike InvalidArgument, this error indicates a problem that may
    /// be fixed if the system state changes. For example, a 32-bit file
    /// system will generate InvalidArgument if asked to read at an
    /// offset that is not in the range [0,2^32-1], but it will generate
    /// OutOfRange if asked to read from an offset past the current
    /// file size.
    ///
    /// There is a fair bit of overlap between FailedPrecondition and
    /// OutOfRange. We recommend using OutOfRange (the more specific
    /// error) when it applies so that callers who are iterating through
    /// a space can easily look for an OutOfRange error to detect when
    /// they are done.
    ///
    /// Encore will not generate this error code.
    OutOfRange,

    /// Unimplemented indicates operation is not implemented or not
    /// supported/enabled in this service.
    ///
    /// Encore will generate this error code when an endpoint does not exist.
    Unimplemented,

    /// Internal errors. Means some invariants expected by underlying
    /// system has been broken. If you see one of these errors,
    /// something is very broken.
    ///
    /// Encore will generate this error code in several internal error conditions.
    Internal,

    /// Unavailable indicates the service is currently unavailable.
    /// This is a most likely a transient condition and may be corrected
    /// by retrying with a backoff. Note that it is not always safe to retry
    /// non-idempotent operations.
    ///
    /// See litmus test above for deciding between FailedPrecondition,
    /// Aborted, and Unavailable.
    ///
    /// Encore will generate this error code in aubrupt shutdown of a server process
    /// or network connection.
    Unavailable,

    /// DataLoss indicates unrecoverable data loss or corruption.
    ///
    /// Encore will not generate this error code.
    DataLoss,

    /// Unauthenticated indicates the request does not have valid
    /// authentication credentials for the operation.
    ///
    /// Encore will generate this error code when the authentication metadata
    /// is invalid or missing, and expects auth handlers to return errors with
    /// this code when the auth token is not valid.
    Unauthenticated,
}

impl ErrCode {
    /// Every code, in the order of their trace codes.
    pub const ALL: [ErrCode; 16] = [
        ErrCode::Canceled,
        ErrCode::Unknown,
        ErrCode::InvalidArgument,
        ErrCode::DeadlineExceeded,
        ErrCode::NotFound,
        ErrCode::AlreadyExists,
        ErrCode::PermissionDenied,
        ErrCode::ResourceExhausted,
        ErrCode::FailedPrecondition,
        ErrCode::Aborted,
        ErrCode::OutOfRange,
        ErrCode::Unimplemented,
        ErrCode::Internal,
        ErrCode::Unavailable,
        ErrCode::DataLoss,
        ErrCode::Unauthenticated,
    ];

    /// The code as Encore's errors spell it: `"not_found"`.
    pub const fn as_str(self) -> &'static str {
        match self {
            ErrCode::Canceled => "canceled",
            ErrCode::Unknown => "unknown",
            ErrCode::InvalidArgument => "invalid_argument",
            ErrCode::DeadlineExceeded => "deadline_exceeded",
            ErrCode::NotFound => "not_found",
            ErrCode::AlreadyExists => "already_exists",
            ErrCode::PermissionDenied => "permission_denied",
            ErrCode::ResourceExhausted => "resource_exhausted",
            ErrCode::FailedPrecondition => "failed_precondition",
            ErrCode::Aborted => "aborted",
            ErrCode::OutOfRange => "out_of_range",
            ErrCode::Unimplemented => "unimplemented",
            ErrCode::Internal => "internal",
            ErrCode::Unavailable => "unavailable",
            ErrCode::DataLoss => "data_loss",
            ErrCode::Unauthenticated => "unauthenticated",
        }
    }

    pub fn default_public_message(&self) -> &'static str {
        match self {
            ErrCode::Canceled => "the operation was canceled",
            ErrCode::Unknown => "an unknown error occurred",
            ErrCode::InvalidArgument => "the request is invalid",
            ErrCode::DeadlineExceeded => "the operation timed out",
            ErrCode::NotFound => "the requested resource was not found",
            ErrCode::AlreadyExists => "the resource already exists",
            ErrCode::PermissionDenied => {
                "the caller does not have permission to execute the specified operation"
            }
            ErrCode::ResourceExhausted => "the resource has been exhausted",
            ErrCode::FailedPrecondition => {
                "the operation was rejected because the system is not in a state required for the operation's execution"
            }
            ErrCode::Aborted => "the operation was aborted",
            ErrCode::OutOfRange => "the operation was attempted past the valid range",
            ErrCode::Unimplemented => {
                "the operation is not implemented or not supported/enabled in this service"
            }
            ErrCode::Internal => "an internal error occurred",
            ErrCode::Unavailable => "the service is currently unavailable",
            ErrCode::DataLoss => "unrecoverable data loss or corruption occurred",
            ErrCode::Unauthenticated => {
                "the request does not have valid authentication credentials for the operation"
            }
        }
    }

    /// Converts the error code to the trace protocol byte value.
    pub fn to_trace_code(&self) -> u8 {
        match self {
            ErrCode::Canceled => 1,
            ErrCode::Unknown => 2,
            ErrCode::InvalidArgument => 3,
            ErrCode::DeadlineExceeded => 4,
            ErrCode::NotFound => 5,
            ErrCode::AlreadyExists => 6,
            ErrCode::PermissionDenied => 7,
            ErrCode::ResourceExhausted => 8,
            ErrCode::FailedPrecondition => 9,
            ErrCode::Aborted => 10,
            ErrCode::OutOfRange => 11,
            ErrCode::Unimplemented => 12,
            ErrCode::Internal => 13,
            ErrCode::Unavailable => 14,
            ErrCode::DataLoss => 15,
            ErrCode::Unauthenticated => 16,
        }
    }

    /// The HTTP status an error with the code answers with: 404 for
    /// `NotFound`, 499 for `Canceled`, and so on.
    ///
    /// This is the table every SDK answers with. Those that can't call the
    /// core (Go's, Python's, the TypeScript API framework's) hold copies of
    /// it, which their tests check against `api/testdata/error_tables.json`,
    /// written from this.
    pub const fn http_status(self) -> u16 {
        match self {
            ErrCode::Canceled => 499,
            ErrCode::Unknown => 500,
            ErrCode::InvalidArgument => 400,
            ErrCode::DeadlineExceeded => 504,
            ErrCode::NotFound => 404,
            ErrCode::AlreadyExists => 409,
            ErrCode::PermissionDenied => 403,
            ErrCode::ResourceExhausted => 429,
            ErrCode::FailedPrecondition => 400,
            ErrCode::Aborted => 409,
            ErrCode::OutOfRange => 400,
            ErrCode::Unimplemented => 501,
            ErrCode::Internal => 500,
            ErrCode::Unavailable => 503,
            ErrCode::DataLoss => 500,
            ErrCode::Unauthenticated => 401,
        }
    }

    /// [`Self::http_status`], as an [`http::StatusCode`].
    pub fn status_code(&self) -> http::StatusCode {
        http::StatusCode::from_u16(self.http_status()).expect("every code's status is valid")
    }

    /// The code of a database error with SQLSTATE `sqlstate`: `AlreadyExists`
    /// for a unique violation (23505), `FailedPrecondition` for another
    /// integrity constraint violation, `Unavailable` for a database that
    /// can't be reached (08001), and so on; `Internal` for anything else,
    /// such as a syntax error. See
    /// <https://www.postgresql.org/docs/current/errcodes-appendix.html>.
    ///
    /// The SQLSTATE is all it reads, so it needs no Postgres types. Like
    /// [`Self::http_status`], this is the table every SDK answers with, and
    /// the Go API framework holds a copy checked against
    /// `api/testdata/error_tables.json`.
    pub fn from_sqlstate(sqlstate: &str) -> ErrCode {
        let exact = SQLSTATE_CODES.iter().find(|(state, _)| *state == sqlstate);
        let class = || {
            let class = sqlstate.get(..2)?;
            SQLSTATE_CLASSES.iter().find(|(c, _)| *c == class)
        };
        match exact.or_else(class) {
            Some((_, code)) => *code,
            None => ErrCode::Internal,
        }
    }
}

/// SQLSTATEs whose code is not their class's: checked first.
const SQLSTATE_CODES: &[(&str, ErrCode)] = &[
    ("23505", ErrCode::AlreadyExists), // unique_violation
    ("25P02", ErrCode::Aborted),       // in_failed_sql_transaction
    ("55P03", ErrCode::Aborted),       // lock_not_available
    ("57014", ErrCode::Canceled),      // query_canceled
];

/// SQLSTATE classes, a SQLSTATE's first two characters, and their codes.
const SQLSTATE_CLASSES: &[(&str, ErrCode)] = &[
    // Data exception: a value the query was given.
    ("22", ErrCode::InvalidArgument),
    // Integrity constraint violation.
    ("23", ErrCode::FailedPrecondition),
    // Transaction rollback: a serialization failure, a deadlock.
    ("40", ErrCode::Aborted),
    // Connection exception.
    ("08", ErrCode::Unavailable),
    // Insufficient resources.
    ("53", ErrCode::Unavailable),
    // Operator intervention: shutting down, can't connect now.
    ("57", ErrCode::Unavailable),
    // System error.
    ("58", ErrCode::Unavailable),
];

impl Display for ErrCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug)]
pub struct UnknownErrCode {
    pub code: String,
}

impl Display for UnknownErrCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (unknown)", self.code)
    }
}

impl std::error::Error for UnknownErrCode {}

impl FromStr for ErrCode {
    type Err = UnknownErrCode;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        ErrCode::ALL
            .into_iter()
            .find(|code| code.as_str() == s)
            .ok_or_else(|| UnknownErrCode { code: s.to_owned() })
    }
}

impl From<ErrCode> for http::StatusCode {
    fn from(val: ErrCode) -> Self {
        val.status_code()
    }
}

impl From<http::StatusCode> for ErrCode {
    fn from(status: http::StatusCode) -> Self {
        match status.as_u16() {
            400 => ErrCode::InvalidArgument,
            401 => ErrCode::Unauthenticated,
            403 => ErrCode::PermissionDenied,
            404 => ErrCode::NotFound,
            409 => ErrCode::AlreadyExists,
            429 => ErrCode::ResourceExhausted,
            499 => ErrCode::Canceled,
            500 => ErrCode::Internal,
            501 => ErrCode::Unimplemented,
            503 => ErrCode::Unavailable,
            504 => ErrCode::DeadlineExceeded,
            _ => ErrCode::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_status_of_every_code() {
        let want = [
            (ErrCode::Canceled, 499),
            (ErrCode::Unknown, 500),
            (ErrCode::InvalidArgument, 400),
            (ErrCode::DeadlineExceeded, 504),
            (ErrCode::NotFound, 404),
            (ErrCode::AlreadyExists, 409),
            (ErrCode::PermissionDenied, 403),
            (ErrCode::ResourceExhausted, 429),
            (ErrCode::FailedPrecondition, 400),
            (ErrCode::Aborted, 409),
            (ErrCode::OutOfRange, 400),
            (ErrCode::Unimplemented, 501),
            (ErrCode::Internal, 500),
            (ErrCode::Unavailable, 503),
            (ErrCode::DataLoss, 500),
            (ErrCode::Unauthenticated, 401),
        ];
        let got: Vec<_> = ErrCode::ALL.map(|c| (c, c.http_status())).into();
        assert_eq!(got, want);
        for code in ErrCode::ALL {
            assert_eq!(code.status_code().as_u16(), code.http_status());
            // A status read back is a code with the same status.
            assert_eq!(
                ErrCode::from(code.status_code()).http_status(),
                code.http_status()
            );
        }
    }

    #[test]
    fn every_code_by_name_and_trace_code() {
        for (i, code) in ErrCode::ALL.into_iter().enumerate() {
            assert_eq!(code.to_trace_code() as usize, i + 1);
            assert_eq!(code.to_string(), code.as_str());
            assert_eq!(code.as_str().parse::<ErrCode>().unwrap(), code);
        }
        assert!("ok".parse::<ErrCode>().is_err());
    }

    #[test]
    fn code_of_every_sqlstate_row() {
        let cases = [
            // The SQLSTATEs with codes of their own, over their classes'.
            ("23505", ErrCode::AlreadyExists),
            ("25P02", ErrCode::Aborted),
            ("55P03", ErrCode::Aborted),
            ("57014", ErrCode::Canceled),
            // Each class.
            ("22000", ErrCode::InvalidArgument),
            ("22P02", ErrCode::InvalidArgument),
            ("23000", ErrCode::FailedPrecondition),
            ("23502", ErrCode::FailedPrecondition),
            ("23503", ErrCode::FailedPrecondition),
            ("40001", ErrCode::Aborted),
            ("40P01", ErrCode::Aborted),
            ("08001", ErrCode::Unavailable),
            ("08006", ErrCode::Unavailable),
            ("53300", ErrCode::Unavailable),
            ("57P01", ErrCode::Unavailable),
            ("58030", ErrCode::Unavailable),
            // Anything else.
            ("25006", ErrCode::Internal),
            ("55000", ErrCode::Internal),
            ("42601", ErrCode::Internal),
            ("42P01", ErrCode::Internal),
            ("XX000", ErrCode::Internal),
            ("", ErrCode::Internal),
            ("2", ErrCode::Internal),
            ("é", ErrCode::Internal),
        ];
        for (sqlstate, want) in cases {
            assert_eq!(ErrCode::from_sqlstate(sqlstate), want, "{sqlstate:?}");
        }
        // Every row is among the cases.
        for (sqlstate, _) in SQLSTATE_CODES {
            assert!(cases.iter().any(|(s, _)| s == sqlstate), "{sqlstate}");
        }
        for (class, _) in SQLSTATE_CLASSES {
            assert!(cases.iter().any(|(s, _)| s.starts_with(class)), "{class}");
        }
    }

    /// Where the tables are written for the SDKs that copy them: each of
    /// their tests checks its copy against this file.
    const FIXTURE: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/api/testdata/error_tables.json"
    );

    /// SQLSTATEs the fixture gives the code of, besides each of the
    /// SQLSTATEs with a code of their own and each class's `000`: some of
    /// each class, and some of none.
    const SQLSTATE_SAMPLES: &[&str] = &[
        "22P02", "23502", "23503", "23514", "40001", "40P01", "08001", "08006", "53300", "57P01",
        "58030", "25006", "42501", "42601", "42P01", "55000", "XX000", "",
    ];

    /// The fixture's contents: the HTTP status of every code, and the code
    /// of each SQLSTATE in [`SQLSTATE_SAMPLES`] and of those that make up
    /// the table.
    fn fixture() -> String {
        let mut sqlstates: Vec<String> = SQLSTATE_CODES
            .iter()
            .map(|(s, _)| s.to_string())
            .chain(SQLSTATE_CLASSES.iter().map(|(c, _)| format!("{c}000")))
            .chain(SQLSTATE_SAMPLES.iter().map(|s| s.to_string()))
            .collect();
        let mut seen = std::collections::HashSet::new();
        sqlstates.retain(|s| seen.insert(s.clone()));

        let entries = |rows: Vec<(String, String)>| {
            rows.iter()
                .map(|(k, v)| format!("    {k}: {v}"))
                .collect::<Vec<_>>()
                .join(",\n")
        };
        let json = |s: &str| serde_json::Value::from(s).to_string();
        let statuses = ErrCode::ALL
            .map(|c| (json(c.as_str()), c.http_status().to_string()))
            .into();
        let codes = sqlstates
            .iter()
            .map(|s| (json(s), json(ErrCode::from_sqlstate(s).as_str())))
            .collect();
        format!(
            "{{\n  \"about\": {},\n  \"http_status\": {{\n{}\n  }},\n  \"sqlstate\": {{\n{}\n  }}\n}}\n",
            json(
                "Written by encore_sdk_core's api::error tests from the core's tables: \
                 ENCORE_UPDATE_FIXTURES=1 cargo test -p encore-sdk-core --lib api::error"
            ),
            entries(statuses),
            entries(codes),
        )
    }

    #[test]
    fn fixture_is_current() {
        let want = fixture();
        // Valid JSON, with every code and SQLSTATE once.
        let value: serde_json::Value = serde_json::from_str(&want).unwrap();
        assert_eq!(
            value["http_status"].as_object().unwrap().len(),
            ErrCode::ALL.len()
        );

        if std::env::var_os("ENCORE_UPDATE_FIXTURES").is_some() {
            std::fs::write(FIXTURE, &want).unwrap();
            return;
        }
        let got = std::fs::read_to_string(FIXTURE).unwrap_or_default();
        assert!(
            got == want,
            "{FIXTURE} is not what the core's tables say; rewrite it with \
             ENCORE_UPDATE_FIXTURES=1 cargo test -p encore-sdk-core --lib api::error"
        );
    }
}
