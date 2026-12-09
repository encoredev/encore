//! Error type for the emulator, with HTTP status mapping (port of `errors.go`).

use http::StatusCode;

/// Result alias used throughout the emulator.
pub type Result<T> = std::result::Result<T, Error>;

/// An emulator error. Most variants carry the HTTP status code they should map
/// to; [`Error::status`] resolves the code for any error (defaulting to 500),
/// mirroring Go's `httpStatusCodeOf` + `fmtErrorfCode`.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// An error with an explicit HTTP status code (port of `httpError`).
    #[error("http error {code}: {message}")]
    Http { code: StatusCode, message: String },

    /// The bucket or object does not exist (port of `os.ErrNotExist`); maps to
    /// 404 at the HTTP boundary where the handler chooses to surface it.
    #[error("does not exist")]
    NotExist,

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    /// A delete or overwrite that a retention policy or the object's own
    /// retention forbids: GCS's 403 with the reason `retentionPolicyNotMet`.
    #[error("{0}")]
    Retained(String),

    #[error("{0}")]
    Other(String),
}

impl Error {
    /// Construct an [`Error::Http`] with the given status and message.
    pub fn http(code: StatusCode, message: impl Into<String>) -> Self {
        Error::Http {
            code,
            message: message.into(),
        }
    }

    /// Shorthand for a 400 Bad Request error.
    pub fn bad_request(message: impl Into<String>) -> Self {
        Error::http(StatusCode::BAD_REQUEST, message)
    }

    /// Shorthand for a 404 Not Found error.
    pub fn not_found(message: impl Into<String>) -> Self {
        Error::http(StatusCode::NOT_FOUND, message)
    }

    /// The HTTP status code this error should produce. Plain/internal errors
    /// map to 500, matching `gapiError`'s `code == 0 => 500` fallback.
    pub fn status(&self) -> StatusCode {
        match self {
            Error::Http { code, .. } => *code,
            Error::NotExist => StatusCode::NOT_FOUND,
            Error::Retained(_) => StatusCode::FORBIDDEN,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// The reason GCS gives for the error, in its body's `error.errors`.
    pub fn reason(&self) -> &'static str {
        match self {
            Error::Retained(_) => "retentionPolicyNotMet",
            other => reason_for(other.status()),
        }
    }

    /// The message to surface to the client.
    pub fn message(&self) -> String {
        match self {
            Error::Http { message, .. } => message.clone(),
            other => other.to_string(),
        }
    }
}

/// The reason GCS gives for an error of the status `code`.
pub(crate) fn reason_for(code: StatusCode) -> &'static str {
    match code {
        StatusCode::BAD_REQUEST => "invalid",
        StatusCode::FORBIDDEN => "forbidden",
        StatusCode::NOT_FOUND => "notFound",
        StatusCode::CONFLICT => "conflict",
        StatusCode::PRECONDITION_FAILED => "conditionNotMet",
        StatusCode::NOT_MODIFIED => "notModified",
        StatusCode::RANGE_NOT_SATISFIABLE => "requestedRangeNotSatisfiable",
        _ => "backendError",
    }
}
