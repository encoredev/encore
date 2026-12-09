//! How long a message waits after its handler failed before it is delivered
//! again, where the provider leaves that to the subscriber: SQS and NSQ. GCP
//! applies a subscription's retry policy itself.
#![cfg_attr(not(any(feature = "aws", feature = "local")), allow(dead_code))]

use std::time::Duration;

use crate::encore::runtime::v1::pub_sub_subscription::RetryPolicy;
use crate::pubsub::duration_nanos;

/// The wait after a message's first failure, doubled with each one after, up
/// to a longest wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Backoff {
    pub min: Duration,
    pub max: Duration,
}

/// What a subscription without a retry policy backs off by: a self-hosted
/// one, as Encore's always have one.
impl Default for Backoff {
    fn default() -> Self {
        Backoff {
            min: Duration::from_secs(1),
            max: Duration::from_secs(600),
        }
    }
}

impl Backoff {
    pub fn new(policy: Option<&RetryPolicy>) -> Self {
        let duration =
            |d: Option<&prost_types::Duration>| Duration::from_nanos(duration_nanos(d) as u64);
        match policy {
            None => Self::default(),
            Some(p) => Backoff {
                min: duration(p.min_backoff.as_ref()),
                max: duration(p.max_backoff.as_ref()),
            },
        }
    }

    /// The wait after the `attempt`th attempt, from 1, failed.
    pub fn after(&self, attempt: u32) -> Duration {
        let doublings = attempt.saturating_sub(1).min(31);
        self.min.saturating_mul(1 << doublings).min(self.max)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_doubles_from_the_minimum_to_the_maximum() {
        let secs = |min, max| -> Vec<u64> {
            let backoff = Backoff {
                min: Duration::from_secs(min),
                max: Duration::from_secs(max),
            };
            (1..=8).map(|n| backoff.after(n).as_secs()).collect()
        };
        assert_eq!(secs(10, 600), [10, 20, 40, 80, 160, 320, 600, 600]);
        assert_eq!(secs(1, 60), [1, 2, 4, 8, 16, 32, 60, 60]);
        assert_eq!(secs(0, 600), [0; 8]);
        // A maximum below the minimum is the wait.
        assert_eq!(secs(30, 5), [5; 8]);
    }

    #[test]
    fn any_attempt_has_one() {
        let backoff = Backoff::default();
        assert_eq!(backoff.after(0), backoff.min);
        assert_eq!(backoff.after(u32::MAX), backoff.max);
    }
}
