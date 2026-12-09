//! Messages and message IDs.

use std::time::{SystemTime, UNIX_EPOCH};

pub use encore_nsq::protocol::{Message, MsgId};

/// The current time in nanoseconds since the Unix epoch (clamped to non-negative).
pub fn now_nanos() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}
