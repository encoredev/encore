use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use google_cloud_pubsub as gcp;
use google_cloud_pubsub::subscriber::handler::Handler;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;

use crate::api::{self, APIResult};
use crate::encore::parser::meta::v1 as meta;
use crate::encore::runtime::v1 as pb;
use crate::pubsub;
use crate::pubsub::gcp::LazyGCPClient;
use crate::pubsub::manager::{InFlightGuard, SubHandler};

const DEFAULT_MAX_LEASE: Duration = Duration::from_secs(60 * 60);

/// Backoff when a stream fails after the client's own retries.
const MIN_REOPEN_DELAY: Duration = Duration::from_secs(1);
const MAX_REOPEN_DELAY: Duration = Duration::from_secs(60);

/// The streaming client extends leases for queued and running messages until
/// acknowledgement, for up to an hour or the configured ack deadline if longer.
#[derive(Debug)]
pub struct Subscription {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    client: Arc<LazyGCPClient>,
    /// `projects/<project>/subscriptions/<name>`.
    name: String,
    max_concurrency: i32,
    ack_deadline: Duration,
    max_lease: Duration,
}

impl Subscription {
    pub(super) fn new(
        client: Arc<LazyGCPClient>,
        cfg: &pb::PubSubSubscription,
        meta: &meta::pub_sub_topic::Subscription,
    ) -> Self {
        let Some(pb::pub_sub_subscription::ProviderConfig::GcpConfig(gcp_cfg)) =
            cfg.provider_config.as_ref()
        else {
            panic!("missing gcp config for subscription")
        };

        Self {
            inner: Arc::new(Inner {
                client,
                name: format!(
                    "projects/{}/subscriptions/{}",
                    gcp_cfg.project_id, cfg.subscription_cloud_name
                ),
                max_concurrency: meta.max_concurrency.filter(|&n| n != 0).unwrap_or(100),
                ack_deadline: stream_ack_deadline(meta.ack_deadline),
                max_lease: DEFAULT_MAX_LEASE
                    .max(Duration::from_nanos(meta.ack_deadline.max(0) as u64)),
            }),
        }
    }
}

/// The client uses this for both the initial streaming pull deadline and
/// each renewal. GCP accepts whole seconds from 10 to 600. Older metadata
/// may omit the deadline, in which case use Encore's 30-second default.
fn stream_ack_deadline(nanos: i64) -> Duration {
    if nanos <= 0 {
        return Duration::from_secs(30);
    }
    Duration::from_secs((nanos as u64).div_ceil(1_000_000_000).clamp(10, 600))
}

impl pubsub::Subscription for Subscription {
    fn subscribe(
        &self,
        handler: Arc<SubHandler>,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = APIResult<()>> + Send + 'static>> {
        let inner = self.inner.clone();
        Box::pin(async move {
            let client = match inner.client.subscriber().await {
                Ok(client) => client.clone(),
                Err(err) => return Err(api::Error::internal(anyhow::anyhow!("{err:#}"))),
            };
            inner.receive(&client, handler, cancel).await;
            Ok(())
        })
    }
}

impl Inner {
    /// Each running or queued message holds one permit. V1 uses a negative
    /// maxConcurrency for unlimited delivery, which the client also supports.
    fn permits(&self) -> Arc<Semaphore> {
        Arc::new(Semaphore::new(
            usize::try_from(self.max_concurrency).unwrap_or(Semaphore::MAX_PERMITS),
        ))
    }

    /// Hands the subscription's messages to `handler` until `cancel`, opening
    /// the stream again when it fails.
    async fn receive(
        &self,
        client: &gcp::client::Subscriber,
        handler: Arc<SubHandler>,
        cancel: CancellationToken,
    ) {
        let permits = self.permits();
        let dispatcher = Dispatcher {
            handler,
            keys: Arc::default(),
        };
        let mut reopen_delay = MIN_REOPEN_DELAY;

        while !cancel.is_cancelled() {
            // The server sends no more than this many unacked messages at
            // once, and the client keeps the leases of all of them.
            let mut stream = client
                .subscribe(&self.name)
                .set_max_outstanding_messages(i64::from(self.max_concurrency))
                .set_max_lease(self.max_lease)
                .set_max_lease_extension(self.ack_deadline)
                .build();

            // Shutting the stream down ends `next`, and completes once the
            // messages being handled are acked or nacked: their leases are
            // extended until then.
            let shutdown = stream.shutdown_token();
            let shut_on_cancel = tokio::spawn({
                let cancel = cancel.clone();
                let shutdown = shutdown.clone();
                async move {
                    cancel.cancelled().await;
                    shutdown.shutdown().await;
                }
            });

            let mut received = false;
            let err = loop {
                let permit = tokio::select! {
                    permit = permits.clone().acquire_owned() => {
                        permit.expect("the semaphore is never closed")
                    }
                    _ = cancel.cancelled() => break None,
                };
                match stream.next().await {
                    Some(Ok((msg, ack))) => {
                        received = true;
                        dispatcher.dispatch(msg, ack, permit);
                    }
                    Some(Err(err)) => break Some(err),
                    // Only after a shutdown.
                    None => break None,
                }
            };

            shut_on_cancel.abort();
            drop(stream);
            if cancel.is_cancelled() {
                shutdown.shutdown().await;
                return;
            }

            // The client retries what fails for a while; this failed for good,
            // as it does for a subscription that does not exist. It may later.
            let err = err.map_or_else(|| "the stream ended".to_string(), |e| e.to_string());
            if received {
                reopen_delay = MIN_REOPEN_DELAY;
            }
            log::error!(
                "the GCP Pub/Sub subscription {} cannot receive messages, \
                 trying again in {reopen_delay:?}: {err}",
                self.name
            );
            tokio::select! {
                _ = tokio::time::sleep(reopen_delay) => {}
                _ = cancel.cancelled() => return,
            }
            reopen_delay = (reopen_delay * 2).min(MAX_REOPEN_DELAY);
        }
    }
}

/// Runs each message's handler: at once without an ordering key, and after
/// the key's earlier messages with one, in the order an ordered subscription
/// delivers them.
#[derive(Debug)]
struct Dispatcher {
    handler: Arc<SubHandler>,
    keys: Arc<KeyQueues<Job>>,
}

#[derive(Debug)]
struct Job {
    msg: gcp::model::Message,
    ack: Handler,
    permit: OwnedSemaphorePermit,
    /// Held until the message is acked or nacked, also while it waits on its
    /// key's earlier ones: nothing of the key is in flight between two of
    /// them, and a shutdown would not wait for the rest.
    in_flight: InFlightGuard,
}

impl Dispatcher {
    fn dispatch(&self, msg: gcp::model::Message, ack: Handler, permit: OwnedSemaphorePermit) {
        let job = Job {
            msg,
            ack,
            permit,
            in_flight: self.handler.track(),
        };
        if job.msg.ordering_key.is_empty() {
            tokio::spawn(handle(self.handler.clone(), job));
            return;
        }
        let key = job.msg.ordering_key.clone();
        let handler = self.handler.clone();
        self.keys
            .run(key, job, move |job| handle(handler.clone(), job));
    }
}

/// Jobs run one after another for each key, whether or not they succeed, as
/// Go's client does.
///
/// When an ordered subscription's message fails, the provider delivers it
/// again, and the key's messages after it, handled or not. Those already
/// waiting here are handled meanwhile. To nack them instead would keep them
/// behind the failed one, but a nack counts as an attempt of theirs: a message
/// that keeps failing would have those behind it dead-lettered without any of
/// them being handled.
#[derive(Debug)]
struct KeyQueues<J> {
    /// The jobs waiting on their key's job being run, by key. A key is here
    /// while one of its jobs runs.
    keys: Mutex<HashMap<String, VecDeque<J>>>,
}

impl<J> Default for KeyQueues<J> {
    fn default() -> Self {
        Self {
            keys: Mutex::default(),
        }
    }
}

impl<J: Send + 'static> KeyQueues<J> {
    /// Runs `job` once `key`'s earlier jobs are done.
    fn run<F, Fut>(self: &Arc<Self>, key: String, job: J, run: F)
    where
        F: Fn(J) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        {
            let mut keys = self.keys.lock().unwrap();
            if let Some(waiting) = keys.get_mut(&key) {
                waiting.push_back(job);
                return;
            }
            keys.insert(key.clone(), VecDeque::new());
        }

        let this = self.clone();
        tokio::spawn(async move {
            let mut job = job;
            loop {
                // A task of its own, so a job that panics doesn't leave the
                // key's later jobs waiting.
                let _ = tokio::spawn(run(job)).await;
                let mut keys = this.keys.lock().unwrap();
                match keys.get_mut(&key).and_then(VecDeque::pop_front) {
                    Some(next) => job = next,
                    None => {
                        keys.remove(&key);
                        return;
                    }
                }
            }
        });
    }
}

/// Hands one message to the subscription's handler, then acks it if the
/// handler succeeded and nacks it if not. A `Handler` dropped unused, as when
/// the handler panics, nacks its message.
async fn handle(handler: Arc<SubHandler>, job: Job) {
    let Job {
        msg,
        ack,
        permit,
        in_flight,
    } = job;
    // Dropped in reverse, once the message is acked or nacked.
    let _in_flight = in_flight;
    let _permit = permit;

    let attempt = ack
        .delivery_attempt()
        .filter(|&n| n > 0)
        .map_or(1, |n| n as u32);
    let Some(publish_time) = msg
        .publish_time
        .as_ref()
        .and_then(|ts| chrono::DateTime::from_timestamp(ts.seconds(), ts.nanos() as u32))
    else {
        log::error!("missing or invalid GCP publish timestamp, nacking message");
        ack.nack();
        return;
    };

    let id = msg.message_id;
    let msg = pubsub::Message {
        id: id.clone(),
        publish_time: Some(publish_time),
        attempt,
        data: pubsub::MessageData {
            attrs: msg.attributes,
            raw_body: msg.data.to_vec(),
        },
    };

    match handler.handle_message(msg).await {
        Ok(()) => match ack {
            // On an exactly-once subscription the ack can fail, and then the
            // message is delivered again.
            Handler::ExactlyOnce(ack) => {
                if let Err(err) = ack.confirmed_ack().await {
                    log::error!("failed to ack GCP Pub/Sub message {id}: {err}");
                }
            }
            ack => ack.ack(),
        },
        // The core logged the handler's failure.
        Err(_) => ack.nack(),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::pubsub::manager::InFlightTracker;

    #[test]
    fn converts_metadata_to_stream_deadlines() {
        for (nanos, seconds) in [
            (-1, 30),
            (0, 30),
            (1_000_000_000, 10),
            (30_000_000_000, 30),
            (90_000_000_001, 91),
            (i64::MAX, 600),
        ] {
            assert_eq!(stream_ack_deadline(nanos), Duration::from_secs(seconds));
        }
    }

    #[test]
    fn v1_pull_limits() {
        let cfg = pb::PubSubSubscription {
            provider_config: Some(pb::pub_sub_subscription::ProviderConfig::GcpConfig(
                Default::default(),
            )),
            ..Default::default()
        };
        let subscription = |max_concurrency, deadline: Duration| {
            let meta = meta::pub_sub_topic::Subscription {
                max_concurrency,
                ack_deadline: deadline.as_nanos() as i64,
                ..Default::default()
            };
            Subscription::new(Arc::new(LazyGCPClient::new()), &cfg, &meta).inner
        };
        for (limit, expected) in [
            (None, 100),
            (Some(0), 100),
            (Some(3), 3),
            (Some(-1), Semaphore::MAX_PERMITS),
        ] {
            let sub = subscription(limit, Duration::from_secs(30));
            assert_eq!(sub.permits().available_permits(), expected);
            assert_eq!(sub.max_lease, Duration::from_secs(3600));
        }
        let longer = Duration::from_secs(7200);
        let sub = subscription(None, longer);
        assert_eq!(sub.ack_deadline, Duration::from_secs(600));
        assert_eq!(sub.max_lease, longer);
    }

    #[tokio::test(start_paused = true)]
    async fn independent_keys_can_run_concurrently() {
        let queues = Arc::new(KeyQueues::default());
        let barrier = Arc::new(tokio::sync::Barrier::new(3));
        for key in ["a", "b"] {
            queues.run(key.into(), barrier.clone(), |barrier| async move {
                barrier.wait().await;
            });
        }
        tokio::time::timeout(Duration::from_secs(1), barrier.wait())
            .await
            .unwrap();
    }

    /// Runs jobs 0 to 3 of one key, all queued before the first finishes,
    /// `panics` panicking: what ran, in order, and the most that ran at once.
    async fn run_key(panics: Option<u32>) -> (Vec<u32>, u32) {
        let log = Arc::new(Mutex::new((Vec::new(), 0, 0)));
        let queues = Arc::new(KeyQueues::default());
        for n in 0..4 {
            let log = log.clone();
            queues.run("k".into(), n, move |n| {
                let log = log.clone();
                async move {
                    {
                        let mut log = log.lock().unwrap();
                        log.0.push(n);
                        log.1 += 1;
                        log.2 = log.2.max(log.1);
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    log.lock().unwrap().1 -= 1;
                    assert_ne!(Some(n), panics, "a job that panics");
                }
            });
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(queues.keys.lock().unwrap().is_empty(), "the key is done");
        let log = log.lock().unwrap();
        (log.0.clone(), log.2)
    }

    #[tokio::test(start_paused = true)]
    async fn jobs_for_one_key_run_in_order() {
        assert_eq!(run_key(None).await, (vec![0, 1, 2, 3], 1));
    }

    /// Draining waits for the jobs of a key still queued, as one that is
    /// tracked from when it is dispatched does.
    #[tokio::test(start_paused = true)]
    async fn queued_jobs_are_in_flight() {
        let tracker = Arc::new(InFlightTracker::new());
        let queues = Arc::new(KeyQueues::default());
        let ran = Arc::new(Mutex::new(0));
        for n in 0..4 {
            let ran = ran.clone();
            let job = (n, tracker.track());
            queues.run("k".into(), job, move |(n, in_flight)| {
                let ran = ran.clone();
                async move {
                    let _in_flight = in_flight;
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    *ran.lock().unwrap() += 1;
                    assert_ne!(n, 1, "a job that panics");
                }
            });
        }
        tracker.drain().await;
        assert_eq!(*ran.lock().unwrap(), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn panic_does_not_block_the_key() {
        assert_eq!(run_key(Some(1)).await, (vec![0, 1, 2, 3], 1));
    }
}
