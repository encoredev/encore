use bb8_redis::redis;
use thiserror::Error;

/// Result type for internal cache operations (without operation context).
pub type Result<T> = std::result::Result<T, Error>;

/// Result type for pool operations with operation context.
pub type OpResult<T> = std::result::Result<T, OpError>;

/// Error wrapper with operation context (operation name + key).
/// Analogous to Go's `cache.OpError`.
#[derive(Error, Debug)]
#[error("cache {operation} \"{key}\": {source}")]
pub struct OpError {
    pub operation: &'static str,
    pub key: String,
    #[source]
    pub source: Error,
}

impl OpError {
    pub fn new(operation: &'static str, key: &str, source: Error) -> Self {
        Self {
            operation,
            key: key.to_string(),
            source,
        }
    }
}

/// Error type for cache operations.
#[derive(Error, Debug, Clone)]
pub enum Error {
    /// Redis error.
    #[error("redis error: {0}")]
    Redis(#[from] redis::RedisError),

    /// Connection pool error.
    #[error("connection pool timeout")]
    PoolTimeout,

    /// A command rejected by the client before sending—either disallowed by
    /// Redis's command table (see [`Command::raw`](super::Command::raw)) or a
    /// blocking command used on a shared or batched connection.
    #[error("{0}")]
    Refused(String),
}
