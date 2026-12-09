//! Error type for the NSQ emulator.

/// Result alias used throughout the NSQ emulator.
pub type Result<T> = std::result::Result<T, Error>;

/// An NSQ emulator error.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// A malformed or unsupported protocol message. Carries the wire error code
    /// (e.g. `E_INVALID`, `E_BAD_TOPIC`) the connection should report back.
    #[error("protocol error: {0}")]
    Protocol(String),

    /// A message larger than the broker takes. Nothing of it is stored.
    #[error("the message is {size} bytes; the local broker takes at most {limit}")]
    TooLarge { size: usize, limit: usize },

    /// What was asked about does not exist: a channel, a message.
    #[error("{0}")]
    NotFound(String),

    /// The message store failed.
    #[error("message store: {0}")]
    Store(String),

    #[error("{0}")]
    Other(String),
}

impl From<encore_nsq::protocol::Error> for Error {
    fn from(err: encore_nsq::protocol::Error) -> Self {
        match err {
            encore_nsq::protocol::Error::Io(e) => Error::Io(e),
            encore_nsq::protocol::Error::Protocol(code) => Error::Protocol(code),
        }
    }
}
