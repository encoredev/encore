use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use futures::{stream, FutureExt, StreamExt};
use google_cloud_pubsub as gcp;
use google_cloud_pubsub::apiv1::default_retry_setting;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::api::{self, APIResult};
use crate::encore::parser::meta::v1 as meta;
use crate::encore::runtime::v1 as pb;
use crate::pubsub::gcp::LazyGCPClient;
use crate::pubsub::manager::SubHandler;
use crate::pubsub::{self, MessageId};

#[derive(Debug)]
pub struct Subscription {
    inner: Arc<InnerSubscription>,
}

impl Subscription {
    pub(super) fn new(
        client: Arc<LazyGCPClient>,
        cfg: &pb::PubSubSubscription,
        meta: &meta::pub_sub_topic::Subscription,
    ) -> Self {
        let inner = InnerSubscription::new(client, cfg, meta);
        Self {
            inner: Arc::new(inner),
        }
    }
}

impl pubsub::Subscription for Subscription {
    fn subscribe(
        &self,
        handler: Arc<SubHandler>,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = APIResult<()>> + Send + 'static>> {
        let inner = self.inner.clone();
        Box::pin(async move {
            let sub = inner.get_sub().await.map_err(api::Error::internal)?;
            let cfg = &inner.subscriber_cfg;
            let (_, subscription) = sub
                .config(cfg.retry_setting.clone())
                .await
                .map_err(api::Error::internal)?;
            let slots = if cfg.max_outstanding_messages > 0 {
                cfg.max_outstanding_messages as usize
            } else {
                Semaphore::MAX_PERMITS
            };
            let slots = &Semaphore::new(slots);
            let handler = handler.as_ref();
            let deadline = cfg.stream_ack_deadline_seconds;
            if subscription.enable_message_ordering {
                return receive_ordered(
                    slots,
                    cancel,
                    |limit| sub.pull(limit, cfg.retry_setting.clone()),
                    |message| async move {
                        // Give the handler its configured processing window. Once it
                        // expires, Pub/Sub may redeliver even if the handler is still running.
                        if let Err(err) = message.modify_ack_deadline(deadline).await {
                            log::warn!("failed to set ordered Pub/Sub message deadline: {err}");
                            return;
                        }
                        handle_message(handler, message).await;
                    },
                )
                .await
                .map_err(api::Error::internal);
            }
            let config = gcp::subscription::SubscribeConfig::default()
                .with_enable_multiple_subscriber(false)
                .with_subscriber_config(cfg.clone());
            let stream = sub
                .subscribe(Some(config))
                .await
                .map_err(api::Error::internal)?;
            stream
                .take_until(cancel.cancelled())
                .for_each_concurrent(None, |message| async move {
                    let ready = async { slots.acquire().await.expect("semaphore stays open") };
                    let _slot =
                        wait_for_handler(ready, Duration::from_secs(deadline as u64), || {
                            message.modify_ack_deadline(deadline)
                        })
                        .await;
                    handle_message(handler, message).await;
                })
                .await;
            Ok(())
        })
    }
}

#[derive(Debug)]
struct InnerSubscription {
    client: Arc<LazyGCPClient>,
    project_id: String,
    sub_name: String,
    subscriber_cfg: gcp::subscriber::SubscriberConfig,
    cell: tokio::sync::OnceCell<Result<gcp::subscription::Subscription>>,
}

impl InnerSubscription {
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

        let subscriber_cfg = gcp::subscriber::SubscriberConfig {
            stream_ack_deadline_seconds: stream_ack_deadline(meta.ack_deadline),
            max_outstanding_messages: i64::from(
                meta.max_concurrency.filter(|&v| v != 0).unwrap_or(100),
            ),
            retry_setting: Some(google_cloud_gax::retry::RetrySetting {
                from_millis: meta.retry_policy.as_ref().map_or(10, |retry| {
                    let min_backoff = retry.min_backoff.max(0) as u64;
                    min_backoff / 1_000_000 // nanos to millis
                }),
                max_delay: meta.retry_policy.as_ref().map(|retry| {
                    let max_backoff = retry.max_backoff.max(0) as u64;
                    std::time::Duration::from_nanos(max_backoff)
                }),
                ..default_retry_setting()
            }),
            ..Default::default()
        };

        Self {
            client,
            project_id: gcp_cfg.project_id.clone(),
            sub_name: cfg.subscription_cloud_name.clone(),
            subscriber_cfg,
            cell: tokio::sync::OnceCell::new(),
        }
    }

    async fn get_sub(&self) -> Result<&gcp::subscription::Subscription> {
        let res = self
            .cell
            .get_or_init(|| async {
                match self.client.get().await {
                    Ok(client) => {
                        let fqdn = format!(
                            "projects/{}/subscriptions/{}",
                            self.project_id, self.sub_name
                        );
                        Ok(client.subscription(&fqdn))
                    }
                    Err(e) => anyhow::bail!("failed to get gcp client: {}", e),
                }
            })
            .await;
        match res {
            Ok(sub) => Ok(sub),
            Err(e) => anyhow::bail!("failed to get topic: {}", e),
        }
    }
}

// GCP allows only one outstanding unary Pull batch per ordering key. A batch
// of one leaves retry and dead-letter progression with the broker, even when
// the previous handler nacks or its acknowledgement fails.
async fn receive_ordered<M, E, P, H>(
    slots: &Semaphore,
    cancel: CancellationToken,
    pull: impl Fn(i32) -> P,
    handle: impl Fn(M) -> H,
) -> Result<(), E>
where
    P: Future<Output = Result<Vec<M>, E>>,
    H: Future<Output = ()>,
{
    let pulls = stream::repeat_with(|| async {
        let slot = slots.acquire().await.expect("semaphore stays open");
        pull(1).await.map(|messages| (slot, messages))
    });
    let mut result = Ok(());
    // The SDK retries transient RPC errors. End intake on a final error and
    // drain deliveries already handed to handlers before returning it.
    pulls
        .buffer_unordered(10)
        .take_until(cancel.cancelled())
        .scan((), |_, batch| {
            futures::future::ready(match batch {
                Ok(batch) => Some(batch),
                Err(err) => {
                    result = Err(err);
                    None
                }
            })
        })
        .for_each_concurrent(None, |(slot, messages)| {
            let handle = &handle;
            async move {
                for message in messages {
                    handle(message).await;
                }
                drop(slot);
            }
        })
        .await;
    result
}

fn stream_ack_deadline(nanos: i64) -> i32 {
    // Older metadata may omit the deadline. The TypeScript default is 30 seconds.
    if nanos <= 0 {
        return 30;
    }
    (nanos as u64).div_ceil(1_000_000_000).clamp(10, 600) as i32
}

async fn wait_for_handler<T, E: std::fmt::Display, F: Future<Output = Result<(), E>>>(
    ready: impl Future<Output = T>,
    deadline: Duration,
    renew: impl Fn() -> F,
) -> T {
    tokio::pin!(ready);
    if let Some(slot) = ready.as_mut().now_or_never() {
        return slot;
    }

    let renew_interval = deadline / 2;
    loop {
        let slot = tokio::select! {
            slot = &mut ready => Some(slot),
            _ = tokio::time::sleep(renew_interval) => None,
        };
        // Refresh on dispatch too, so queue time does not consume the handler's deadline.
        if let Err(err) = renew().await {
            log::warn!("failed to extend queued Pub/Sub message deadline: {err}");
        }
        if let Some(slot) = slot {
            return slot;
        }
    }
}

async fn handle_message(handler: &SubHandler, message: gcp::subscriber::ReceivedMessage) {
    if AssertUnwindSafe(handle_and_settle(handler, message))
        .catch_unwind()
        .await
        .is_err()
    {
        log::error!("Pub/Sub handler panicked");
    }
}

async fn handle_and_settle(handler: &SubHandler, mut message: gcp::subscriber::ReceivedMessage) {
    let attempt = message.delivery_attempt().unwrap_or(1) as u32;
    let publish_time = message
        .message
        .publish_time
        .as_ref()
        .and_then(|ts| chrono::DateTime::from_timestamp(ts.seconds, ts.nanos as u32));

    let raw_body = std::mem::take(&mut message.message.data);

    let msg = pubsub::Message {
        id: message.message.message_id.clone() as MessageId,
        publish_time,
        attempt,
        data: pubsub::MessageData {
            attrs: message.message.attributes.clone().into_iter().collect(),
            raw_body,
        },
    };

    // Process the message asynchronously.
    match handler.handle_message(msg).await {
        Ok(()) => {
            // Acknowledge the message.
            if let Err(err) = message.ack().await {
                log::error!("failed to ack message: {:?}", err);
            }
        }
        Err(err) => {
            log::info!("message handler failed, nacking message: {:?}", err);
            if let Err(err) = message.nack().await {
                log::error!("failed to nack message: {:?}", err);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[tokio::test]
    async fn ordered_pulls_reserve_capacity_and_delegate_retry_order_to_broker() {
        let cancel = CancellationToken::new();
        let other_key_started = tokio::sync::Notify::new();
        let failed = Cell::new(false);
        let retried = Cell::new(false);
        let pulls = Cell::new(0);

        let slots = Semaphore::new(2);
        let receive = receive_ordered(
            &slots,
            cancel.clone(),
            |limit| {
                assert_eq!(
                    limit, 1,
                    "a second same-key message could enter a larger batch"
                );
                async {
                    let index = pulls.replace(pulls.get() + 1);
                    let message = match index {
                        0 => "A1",
                        1 => "B1",
                        2 => {
                            assert!(failed.get(), "both handler slots were still occupied");
                            "A1 retry"
                        }
                        3 => {
                            assert!(retried.get());
                            "A2"
                        }
                        _ => panic!("pull after shutdown"),
                    };
                    Ok::<_, anyhow::Error>(vec![message])
                }
            },
            async |message| match message {
                "A1" => {
                    other_key_started.notified().await;
                    failed.set(true);
                }
                "B1" => {
                    other_key_started.notify_one();
                    cancel.cancelled().await;
                }
                "A1 retry" => retried.set(true),
                "A2" => cancel.cancel(),
                _ => unreachable!(),
            },
        );
        tokio::time::timeout(Duration::from_secs(2), receive)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(pulls.get(), 4);
    }

    #[tokio::test]
    async fn ordered_pull_error_drains_accepted_deliveries_and_returns_the_error() {
        let slots = Semaphore::new(2);
        let attempts = Cell::new(0);
        let failed = tokio::sync::Notify::new();
        let handled = Cell::new(false);
        let receive = receive_ordered(
            &slots,
            CancellationToken::new(),
            |_| async {
                match attempts.replace(attempts.get() + 1) {
                    0 => Ok(vec![()]),
                    1 => {
                        failed.notify_one();
                        Err("permission denied")
                    }
                    _ => panic!("pull after terminal error"),
                }
            },
            |()| async {
                failed.notified().await;
                handled.set(true);
            },
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), receive)
                .await
                .unwrap(),
            Err("permission denied")
        );
        assert!(handled.get());
    }

    #[test]
    fn converts_metadata_to_stream_deadlines() {
        for (nanos, seconds) in [
            (0, 30),
            (1_000_000_000, 10),
            (30_000_000_000, 30),
            (90_000_000_001, 91),
            (i64::MAX, 600),
        ] {
            assert_eq!(stream_ack_deadline(nanos), seconds);
        }
    }

    #[tokio::test]
    async fn immediate_dispatch_uses_stream_deadline() {
        let renewed = Cell::new(false);
        wait_for_handler(async {}, Duration::from_secs(30), || async {
            renewed.set(true);
            Ok::<(), anyhow::Error>(())
        })
        .await;
        assert!(!renewed.get());
    }

    #[tokio::test]
    async fn renews_while_waiting_and_on_dispatch() {
        let renewals = Cell::new(0);
        let ready = tokio::sync::Notify::new();
        wait_for_handler(ready.notified(), Duration::from_millis(10), || async {
            renewals.set(renewals.get() + 1);
            if renewals.get() == 2 {
                ready.notify_one();
            }
            Ok::<(), anyhow::Error>(())
        })
        .await;
        assert_eq!(renewals.get(), 3);
    }
}
