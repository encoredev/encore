/// Error type for encore-miniredis.
pub type Error = Box<dyn std::error::Error + Send + Sync>;

/// Result type for encore-miniredis.
pub type Result<T> = std::result::Result<T, Error>;
