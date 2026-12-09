//! The runtime's clock, so paused test time applies.

use std::time::Instant;

/// Now, by the runtime's clock.
pub(crate) fn now() -> Instant {
    tokio::time::Instant::now().into_std()
}
