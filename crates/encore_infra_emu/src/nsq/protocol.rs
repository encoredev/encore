//! The NSQ TCP wire protocol: `encore-nsq`'s, which the client in the SDK
//! core speaks too, so the two cannot drift apart. The broker's own limits
//! are here.
//!
//! See <https://nsq.io/clients/tcp_protocol_spec.html>.

use tokio::io::AsyncBufRead;

pub use encore_nsq::protocol::{
    Command, E_AUTH_DISABLED, E_BAD_BODY, E_BAD_CHANNEL, E_BAD_MESSAGE, E_BAD_TOPIC, E_FIN_FAILED,
    E_INVALID, E_PUB_FAILED, E_REQ_FAILED, E_TOUCH_FAILED, Frame, MAGIC_V2, valid_name,
};

use super::error::Result;

/// The largest RDY count the server honors, advertised in the IDENTIFY response
/// as `max_rdy_count`. Larger RDY requests are clamped to this.
pub const MAX_RDY_COUNT: i64 = 2500;

/// Reads and parses the next command from `r`, or `Ok(None)` at end of
/// stream.
///
/// Returns [`Error::Protocol`](super::error::Error::Protocol) for unparseable
/// input, which the caller should treat as fatal, since the stream can no
/// longer be reliably framed, and [`Error::Io`](super::error::Error::Io) on
/// transport errors.
pub async fn read_command<R: AsyncBufRead + Unpin>(r: &mut R) -> Result<Option<Command>> {
    Ok(encore_nsq::protocol::read_command(r).await?)
}
