//! Parse errors.

/// An error produced while parsing the PostgreSQL wire protocol.
#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    /// A message body ended before all of its declared fields were read.
    #[error("unexpected end of message body")]
    UnexpectedEof,

    /// A frontend message declared a length that is too small to be valid
    /// (the length field itself counts for 4 bytes).
    #[error("invalid frontend message length {len} for tag {tag:?}")]
    InvalidLength {
        /// The message tag byte.
        tag: u8,
        /// The declared length.
        len: i32,
    },

    /// The underlying `postgres-protocol` backend parser rejected the bytes.
    #[error("postgres protocol error: {0}")]
    Protocol(#[from] std::io::Error),
}
