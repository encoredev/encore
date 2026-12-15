//! Keeping a pulled message's lease while its handler runs, as Go's GCP
//! client does: the provider would deliver it again once its lease runs out.
//! GCP's client keeps its own leases; SQS and NSQ messages are kept here.
// GCP manages renewals in its streaming client.
#![cfg_attr(not(any(feature = "aws", feature = "local")), allow(dead_code))]

use std::future::Future;
use std::time::Duration;

use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::encore::runtime::v1 as pb;
use crate::pubsub::duration_nanos;

/// How long a message is leased at a time: from when it is received, then
/// from each extension.
pub(super) const LEASE_PERIOD: Duration = Duration::from_secs(60);

/// How long before a lease runs out it is extended.
const EXTEND_MARGIN: Duration = Duration::from_secs(10);

/// How soon an extension that failed is tried again.
const RETRY_DELAY: Duration = Duration::from_secs(1);

/// How long a message is kept leased at most, unless the subscription's ack
/// deadline is longer: Go's default `MaxExtension`.
const MAX_LEASE: Duration = Duration::from_secs(60 * 60);

/// The total renewal window from receipt. Older configs omit the limit.
/// Providers may impose a lower ceiling, independent of the ack deadline.
pub(super) fn max_lease(cfg: &pb::PubSubSubscription) -> Duration {
    let limit = duration_nanos(cfg.max_lease_duration.as_ref());
    let ack_deadline = Duration::from_nanos(duration_nanos(cfg.ack_deadline.as_ref()) as u64);
    if limit > 0 {
        Duration::from_nanos(limit as u64).max(ack_deadline)
    } else {
        MAX_LEASE.max(ack_deadline)
    }
}

/// A received message whose lease can be extended.
pub(super) trait Leased: Send + 'static {
    /// Extends the lease to `period` from now.
    fn extend(&mut self, period: Duration) -> impl Future<Output = anyhow::Result<()>> + Send + '_;
}

/// A message whose lease is being kept, until [`release`](Lease::release).
/// Dropped instead, it is no longer kept, and runs out.
pub(super) struct Lease<T> {
    stop: CancellationToken,
    task: Option<JoinHandle<T>>,
}

impl<T> Drop for Lease<T> {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl<T: Leased> Lease<T> {
    /// Keeps the lease of `msg`, received at `received` with a lease of
    /// [`LEASE_PERIOD`], for at most `max` from then. `label` names the
    /// message in logs.
    pub(super) fn keep(msg: T, label: String, received: Instant, max: Duration) -> Self {
        let stop = CancellationToken::new();
        let task = tokio::spawn(keep(msg, label, received, max, stop.clone()));
        Self {
            stop,
            task: Some(task),
        }
    }

    /// Stops extending the lease, waiting for an extension being sent, and
    /// gives the message back to be acked or nacked. `None` if keeping the
    /// lease panicked.
    pub(super) async fn release(mut self) -> Option<T> {
        self.stop.cancel();
        self.task.take()?.await.ok()
    }
}

async fn keep<T: Leased>(
    mut msg: T,
    label: String,
    received: Instant,
    max: Duration,
    stop: CancellationToken,
) -> T {
    let end = received + max;
    let mut expires = received + LEASE_PERIOD;
    let mut next = expires - EXTEND_MARGIN;
    while expires < end {
        tokio::select! {
            _ = tokio::time::sleep_until(next) => {}
            _ = stop.cancelled() => return msg,
        }

        let now = Instant::now();
        if now >= expires {
            tracing::warn!(
                "the lease of {label} ran out while it was being handled, \
                 so it may be delivered again"
            );
            return msg;
        }
        let period = LEASE_PERIOD.min(end - now);
        match msg.extend(period).await {
            Ok(()) => {
                expires = now + period;
                next = expires - EXTEND_MARGIN;
            }
            Err(err) => {
                tracing::warn!("cannot extend the lease of {label}, trying again: {err:#}");
                next = now + RETRY_DELAY;
            }
        }
    }

    // The existing lease already covers the rest of the window. Warn only
    // if the message is still outstanding when the window actually ends.
    tokio::select! {
        _ = stop.cancelled() => {}
        _ = tokio::time::sleep_until(end) => {
            tracing::warn!("{label} reached its {max:?} renewal limit and may be delivered again");
        }
    }
    msg
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    /// Records each extension: when, and for how long.
    #[derive(Clone, Default)]
    struct Recorder {
        start: Option<Instant>,
        extensions: Arc<Mutex<Vec<(Duration, Duration)>>>,
        fail_first: Arc<Mutex<u32>>,
    }

    impl Leased for Recorder {
        async fn extend(&mut self, period: Duration) -> anyhow::Result<()> {
            let at = Instant::now() - self.start.unwrap();
            let mut fails = self.fail_first.lock().unwrap();
            if *fails > 0 {
                *fails -= 1;
                anyhow::bail!("unavailable");
            }
            self.extensions.lock().unwrap().push((at, period));
            Ok(())
        }
    }

    fn recorder(fail_first: u32) -> Recorder {
        Recorder {
            start: Some(Instant::now()),
            fail_first: Arc::new(Mutex::new(fail_first)),
            ..Default::default()
        }
    }

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    #[tokio::test(start_paused = true)]
    async fn extends_before_each_lease_runs_out() {
        let msg = recorder(0);
        let lease = Lease::keep(msg.clone(), "m".into(), Instant::now(), secs(3600));
        tokio::time::sleep(secs(155)).await;
        lease.release().await.expect("not panicked");
        assert_eq!(
            *msg.extensions.lock().unwrap(),
            [
                (secs(50), secs(60)),
                (secs(100), secs(60)),
                (secs(150), secs(60))
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn stops_at_the_most_a_lease_is_kept() {
        let msg = recorder(0);
        let lease = Lease::keep(msg.clone(), "m".into(), Instant::now(), secs(130));
        tokio::time::sleep(secs(600)).await;
        lease.release().await.expect("not panicked");
        // The last extension covers only what is left, to 130s.
        assert_eq!(
            *msg.extensions.lock().unwrap(),
            [(secs(50), secs(60)), (secs(100), secs(30))]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn retries_a_failed_extension() {
        let msg = recorder(2);
        let lease = Lease::keep(msg.clone(), "m".into(), Instant::now(), secs(3600));
        tokio::time::sleep(secs(55)).await;
        lease.release().await.expect("not panicked");
        assert_eq!(*msg.extensions.lock().unwrap(), [(secs(52), secs(60))]);
    }

    #[tokio::test(start_paused = true)]
    async fn release_stops_extending() {
        let msg = recorder(0);
        let lease = Lease::keep(msg.clone(), "m".into(), Instant::now(), secs(3600));
        tokio::time::sleep(secs(10)).await;
        lease.release().await.expect("not panicked");
        tokio::time::sleep(secs(600)).await;
        assert!(msg.extensions.lock().unwrap().is_empty());
    }

    #[test]
    fn explicit_limit_replaces_the_default_but_preserves_the_ack_deadline() {
        for (limit, expected) in [(0, 3600), (15, 30), (30, 30), (90, 90), (10800, 10800)] {
            let cfg = pb::PubSubSubscription {
                ack_deadline: Some(secs(30).try_into().unwrap()),
                max_lease_duration: Some(secs(limit).try_into().unwrap()),
                ..Default::default()
            };
            assert_eq!(max_lease(&cfg), secs(expected));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_short_window_stops_without_an_extension_and_still_allows_ack() {
        let msg = recorder(0);
        let lease = Lease::keep(msg.clone(), "m".into(), Instant::now(), secs(30));
        tokio::time::sleep(secs(31)).await;
        assert!(lease.task.as_ref().unwrap().is_finished());
        assert!(lease.release().await.is_some());
        assert!(msg.extensions.lock().unwrap().is_empty());
    }

    #[test]
    fn max_lease_is_an_hour_or_a_longer_ack_deadline() {
        let with = |secs: i64| pb::PubSubSubscription {
            ack_deadline: Some(prost_types::Duration {
                seconds: secs,
                nanos: 0,
            }),
            ..Default::default()
        };
        assert_eq!(max_lease(&pb::PubSubSubscription::default()), MAX_LEASE);
        assert_eq!(max_lease(&with(30)), MAX_LEASE);
        assert_eq!(max_lease(&with(7200)), secs(7200));
    }
}
