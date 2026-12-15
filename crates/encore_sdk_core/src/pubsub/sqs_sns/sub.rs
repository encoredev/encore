use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use aws_sdk_sqs::types::MessageSystemAttributeName;
use serde::Deserialize;
use tokio_retry::{Action, Retry};

use tokio_util::sync::CancellationToken;

use crate::api::APIResult;
use crate::encore::runtime::v1 as pb;
use crate::names::CloudName;
use crate::pubsub;
use crate::pubsub::backoff::Backoff;
use crate::pubsub::lease::{self, Lease, Leased};
use crate::pubsub::manager::SubHandler;
use crate::pubsub::sqs_sns::{LazyClient, body, fetcher};

/// The most messages SQS returns at once.
const MAX_BATCH_SIZE: usize = 10;

/// The most receives at once from an ordered topic's queue, each of which
/// returns a single message.
const MAX_ORDERED_RECEIVES: usize = 10;

/// The longest SQS keeps a message invisible, from when it is received.
const MAX_VISIBILITY: Duration = Duration::from_secs(12 * 3600);

#[derive(Debug)]
pub struct Subscription {
    client: Arc<LazyClient>,
    cloud_name: CloudName,
    max_lease: Duration,
    max_concurrency: usize,
    backoff: Backoff,
}

impl Subscription {
    pub(super) fn new(client: Arc<LazyClient>, cfg: &pb::PubSubSubscription) -> Self {
        Self {
            client,
            cloud_name: cfg.subscription_cloud_name.clone().into(),
            max_lease: lease::max_lease(cfg).min(MAX_VISIBILITY),
            max_concurrency: pubsub::max_concurrency(cfg) as usize,
            backoff: Backoff::new(cfg.retry_policy.as_ref()),
        }
    }
}

/// How to receive messages, of an ordered topic or not.
fn fetcher_cfg(max_concurrency: usize, ordered: bool) -> fetcher::Config {
    // A queue returns no message of a group one of whose messages is in
    // flight, so receiving them one by one keeps each group's in order, across
    // receives and instances. A single receive returns several of a group,
    // which would count as an attempt of each, so that those behind one that
    // keeps failing would be dead-lettered with it, unhandled.
    let (max_batch_size, max_fetches) = if ordered {
        (1, MAX_ORDERED_RECEIVES)
    } else {
        (MAX_BATCH_SIZE, 1)
    };
    fetcher::Config {
        max_concurrency,
        max_batch_size,
        max_fetches,
    }
}

impl pubsub::Subscription for Subscription {
    fn subscribe(
        &self,
        handler: Arc<SubHandler>,
        cancel: CancellationToken,
    ) -> Pin<Box<dyn Future<Output = APIResult<()>> + Send + 'static>> {
        let client = self.client.clone();
        let cloud_name = self.cloud_name.clone();
        let max_lease = self.max_lease;
        let backoff = self.backoff;
        let fetcher_cfg = fetcher_cfg(self.max_concurrency, handler.ordered());

        Box::pin(async move {
            let client = client.get_sqs().await.clone();

            let sqs_fetcher = Arc::new(SqsFetcher {
                handler,
                client,
                queue_url: cloud_name.into(),
                max_lease,
                backoff,
            });
            fetcher::process_concurrently(fetcher_cfg, sqs_fetcher, cancel).await;

            Ok(())
        })
    }
}

struct SqsFetcher {
    client: aws_sdk_sqs::Client,
    queue_url: String,
    /// How long a message's visibility is extended for at most, while its
    /// handler runs.
    max_lease: Duration,
    /// How long a message that failed waits before it is delivered again.
    backoff: Backoff,
    handler: Arc<SubHandler>,
}

impl fetcher::Fetcher for Arc<SqsFetcher> {
    type Item = aws_sdk_sqs::types::Message;
    type Error = anyhow::Error;

    fn fetch(
        self,
        max_items: usize,
    ) -> Pin<
        Box<
            dyn Future<Output = std::result::Result<Vec<Self::Item>, Self::Error>> + Send + 'static,
        >,
    > {
        let client = self.client.clone();
        let queue_url = self.queue_url.clone();
        let initial_lease = lease::LEASE_PERIOD.min(self.max_lease);

        Box::pin(async move {
            let result = client
                .receive_message()
                .queue_url(queue_url)
                .message_system_attribute_names(MessageSystemAttributeName::ApproximateReceiveCount)
                .message_system_attribute_names(MessageSystemAttributeName::MessageGroupId)
                // The first lease; it is extended while the handler runs.
                .visibility_timeout(visibility(initial_lease, Duration::ZERO))
                .wait_time_seconds(20) // maximum allowed time
                .max_number_of_messages(max_items as i32)
                .send()
                .await;
            result
                .map(|res| res.messages.unwrap_or_default())
                .context("unable to receive messages")
        })
    }

    /// Handles a message, and deletes it or makes it visible again after its
    /// backoff.
    fn process(self, message: Self::Item) -> Pin<Box<dyn Future<Output = ()> + Send + 'static>> {
        Box::pin(async move {
            let received = tokio::time::Instant::now();
            let attempt = parse_attempt(&message);
            let receipt_handle = message
                .receipt_handle
                .clone()
                .expect("missing receipt handle");
            let label = format!(
                "SQS message {} of {}",
                message.message_id.as_deref().unwrap_or("?"),
                self.queue_url
            );
            let lease = Lease::keep(
                SqsLease {
                    fetcher: self.clone(),
                    receipt_handle,
                },
                label,
                received,
                self.max_lease,
            );

            let result = match parse_message(message, attempt) {
                Ok(msg) => self
                    .handler
                    .handle_message(msg)
                    .await
                    .map_err(|err| err.into()),
                Err(err) => {
                    tracing::error!(
                        "encore: internal error: failed to parse message from SQS: {:#?}",
                        err
                    );
                    Err(err)
                }
            };

            // Stopped before the message is deleted or made visible again,
            // so no extension comes after.
            let Some(SqsLease { receipt_handle, .. }) = lease.release().await else {
                tracing::error!(
                    "encore: internal error: keeping an SQS message's lease failed, \
                     so it is delivered again when its visibility timeout ends"
                );
                return;
            };

            match result {
                Ok(()) => {
                    let delete_action = DeleteMessageAction {
                        fetcher: self,
                        receipt_handle,
                    };
                    // If we can't delete the message, it'll be redelivered. Not much we can do.
                    if let Err(err) = Retry::start(retries(), delete_action).await {
                        tracing::error!(
                            "encore: internal error: failed to delete aws pub/sub message: {}",
                            err
                        );
                    }
                }
                Err(_) => {
                    let visibility_timeout =
                        visibility(self.backoff.after(attempt), received.elapsed());
                    let requeue_action = RequeueMessageAction {
                        fetcher: self,
                        receipt_handle,
                        visibility_timeout,
                    };
                    if let Err(err) = Retry::start(retries(), requeue_action).await {
                        tracing::error!(
                            "encore: internal error: failed to requeue aws pub/sub message: {}",
                            err
                        );
                    }
                }
            }
        })
    }
}

/// How long to keep a message that was received `elapsed` ago invisible for,
/// to wait `delay`, as SQS takes it: in whole seconds, rounded up, and within
/// what is left of the longest it keeps one.
fn visibility(delay: Duration, elapsed: Duration) -> i32 {
    // Some seconds short of it, for the time the request takes.
    let left = MAX_VISIBILITY.saturating_sub(elapsed + Duration::from_secs(5));
    let secs = delay.as_secs() + u64::from(delay.subsec_nanos() > 0);
    secs.min(left.as_secs()) as i32
}

/// How long to wait before each retry of a request that says what became of a
/// message: 3 seconds in all, as the message's lease may have as little as 10
/// left.
fn retries() -> impl Iterator<Item = Duration> {
    (0..5).map(|n| Duration::from_millis(100 << n))
}

/// An SQS message being handled, whose visibility is extended meanwhile.
struct SqsLease {
    fetcher: Arc<SqsFetcher>,
    receipt_handle: String,
}

impl Leased for SqsLease {
    async fn extend(&mut self, period: Duration) -> Result<()> {
        self.fetcher
            .client
            .change_message_visibility()
            .queue_url(self.fetcher.queue_url.clone())
            .receipt_handle(self.receipt_handle.clone())
            .visibility_timeout(visibility(period, Duration::ZERO))
            .send()
            .await
            .map(|_| ())
            .context("unable to extend the message's visibility")
    }
}

struct RequeueMessageAction {
    fetcher: Arc<SqsFetcher>,
    receipt_handle: String,
    visibility_timeout: i32,
}

impl Action for RequeueMessageAction {
    type Future = Pin<Box<dyn Future<Output = Result<()>> + Send>>;
    type Item = ();
    type Error = anyhow::Error;

    fn run(&mut self) -> Self::Future {
        let fetcher = self.fetcher.clone();
        let receipt_handle = self.receipt_handle.clone();
        let visibility_timeout = self.visibility_timeout;

        Box::pin(async move {
            fetcher
                .client
                .change_message_visibility()
                .queue_url(fetcher.queue_url.clone())
                .receipt_handle(receipt_handle)
                .visibility_timeout(visibility_timeout)
                .send()
                .await
                .map(|_| ())
                .context("unable to requeue message")
        })
    }
}

struct DeleteMessageAction {
    fetcher: Arc<SqsFetcher>,
    receipt_handle: String,
}

impl Action for DeleteMessageAction {
    type Future = Pin<Box<dyn Future<Output = Result<()>> + Send>>;
    type Item = ();
    type Error = anyhow::Error;

    fn run(&mut self) -> Self::Future {
        let fetcher = self.fetcher.clone();
        let receipt_handle = self.receipt_handle.clone();

        Box::pin(async move {
            fetcher
                .client
                .delete_message()
                .queue_url(fetcher.queue_url.clone())
                .receipt_handle(receipt_handle)
                .send()
                .await
                .map(|_| ())
                .context("unable to delete message")
        })
    }
}

fn parse_attempt(message: &aws_sdk_sqs::types::Message) -> u32 {
    message
        .attributes
        .as_ref()
        .and_then(|attrs| attrs.get(&MessageSystemAttributeName::ApproximateReceiveCount))
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(1)
}

/// The SNS FIFO message group a message was published in: an ordered topic's
/// ordering key.
fn parse_group_id(message: &aws_sdk_sqs::types::Message) -> Option<String> {
    message
        .attributes
        .as_ref()
        .and_then(|attrs| attrs.get(&MessageSystemAttributeName::MessageGroupId))
        .cloned()
}

fn parse_message(message: aws_sdk_sqs::types::Message, attempt: u32) -> Result<pubsub::Message> {
    let ordering_key = parse_group_id(&message);
    // We currently have to clone the message data because we can't move it out of the
    // ReceivedMessage as we need to call ack/nack afterwards.
    let sns_message: SNSMessageWrapper =
        serde_json::from_str(message.body.as_deref().unwrap_or_default())
            .context("failed to decode SNS message body")?;

    let publish_time = chrono::DateTime::parse_from_rfc3339(&sns_message.timestamp)
        .context("failed to parse publish timestamp")?
        .with_timezone(&chrono::Utc);

    let mut attrs = sns_message
        .message_attributes
        .into_iter()
        .filter_map(|(k, v)| {
            if v.r#type == "String" {
                Some((k, v.value))
            } else {
                None
            }
        })
        .collect::<HashMap<_, _>>();

    let raw_body = body::decode(sns_message.message, &mut attrs)?;
    Ok(pubsub::Message {
        id: sns_message.message_id,
        publish_time,
        attempt,
        ordering_key,
        data: pubsub::MessageData { attrs, raw_body },
    })
}

/// SNSMessageWrapper matches the JSON that is sent to SQS from an SNS subscription
#[derive(Debug, Deserialize)]
#[allow(dead_code)]
struct SNSMessageWrapper {
    #[serde(rename = "Type")]
    r#type: String,
    #[serde(rename = "MessageId")]
    message_id: String,
    #[serde(rename = "TopicArn")]
    topic_arn: String,
    #[serde(rename = "Message")]
    message: String,
    #[serde(rename = "Timestamp")]
    timestamp: String,
    #[serde(rename = "SignatureVersion", default)]
    signature_version: String,
    #[serde(rename = "SigningCertURL", default)]
    signing_cert_url: String,
    #[serde(rename = "UnsubscribeURL")]
    unsubscribe_url: String,
    #[serde(rename = "MessageAttributes", default)]
    message_attributes: HashMap<String, MessageAttribute>,
}

#[derive(Debug, Deserialize)]
struct MessageAttribute {
    #[serde(rename = "Type")]
    r#type: String,
    #[serde(rename = "Value")]
    value: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn received(group: Option<&str>) -> aws_sdk_sqs::types::Message {
        let body = serde_json::json!({
            "Type": "Notification",
            "MessageId": "msg-1",
            "TopicArn": "arn:aws:sns:us-east-1:1:changes.fifo",
            "Message": "{}",
            "Timestamp": "2026-10-19T00:00:00Z",
            "UnsubscribeURL": "",
            "MessageAttributes": { "source": { "Type": "String", "Value": "web" } },
        });
        let mut message = aws_sdk_sqs::types::Message::builder().body(body.to_string());
        if let Some(group) = group {
            message = message.attributes(MessageSystemAttributeName::MessageGroupId, group);
        }
        message.build()
    }

    #[test]
    fn pull_lease_duration_respects_the_sqs_visibility_limit() {
        for hours in [2, 12, 24] {
            let cfg = pb::PubSubSubscription {
                max_lease_duration: Some(Duration::from_secs(hours * 3600).try_into().unwrap()),
                ..Default::default()
            };
            let sub = Subscription::new(Arc::new(LazyClient::new()), &cfg);
            assert_eq!(sub.max_lease, Duration::from_secs(hours.min(12) * 3600));
        }
    }

    #[test]
    fn an_ordered_topic_s_messages_are_received_one_by_one() {
        let cfg = fetcher_cfg(100, true);
        assert_eq!((cfg.max_concurrency, cfg.max_batch_size), (100, 1));
        let cfg = fetcher_cfg(100, false);
        assert_eq!((cfg.max_concurrency, cfg.max_batch_size), (100, 10));
    }

    #[test]
    fn a_visibility_is_whole_seconds_within_what_is_left() {
        let secs = Duration::from_secs;
        assert_eq!(visibility(secs(20), secs(0)), 20);
        assert_eq!(visibility(Duration::ZERO, secs(0)), 0);
        // A wait under a second is not none.
        assert_eq!(visibility(Duration::from_millis(250), secs(0)), 1);
        assert_eq!(visibility(Duration::from_millis(1500), secs(0)), 2);
        // SQS refuses more than 12 hours from when it was received.
        assert_eq!(visibility(secs(600), secs(12 * 3600 - 60)), 55);
        assert_eq!(visibility(secs(600), secs(13 * 3600)), 0);
    }

    #[test]
    fn a_request_is_retried_within_the_lease() {
        let delays: Vec<u64> = retries().map(|d| d.as_millis() as u64).collect();
        assert_eq!(delays, [100, 200, 400, 800, 1600]);
    }

    #[test]
    fn a_message_s_group_is_its_ordering_key() {
        let keyed = parse_message(received(Some("cart-1")), 1).unwrap();
        assert_eq!(keyed.ordering_key.as_deref(), Some("cart-1"));
        assert_eq!(
            keyed.data.attrs.len(),
            1,
            "only the message's own attributes"
        );
        assert_eq!(parse_message(received(None), 1).unwrap().ordering_key, None);
    }

    #[test]
    fn a_base64_body_is_delivered_as_published() {
        let published = [0x08, 0x96, 0x01, 0xff];
        let (message, encoding) = body::encode(published.to_vec());
        let body = serde_json::json!({
            "Type": "Notification",
            "MessageId": "msg-1",
            "TopicArn": "arn:aws:sns:us-east-1:1:changes",
            "Message": message,
            "Timestamp": "2026-10-19T00:00:00Z",
            "UnsubscribeURL": "",
            "MessageAttributes": {
                "source": { "Type": "String", "Value": "web" },
                body::ATTR_BODY_ENCODING: { "Type": "String", "Value": encoding.unwrap() },
            },
        });
        let message = aws_sdk_sqs::types::Message::builder()
            .body(body.to_string())
            .build();
        let msg = parse_message(message, 1).unwrap();
        assert_eq!(msg.data.raw_body, published);
        assert_eq!(
            msg.data.attrs,
            HashMap::from([("source".to_string(), "web".to_string())])
        );
    }
}
