use std::collections::HashMap;
use std::fmt::Debug;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

pub use manager::{Manager, Process, SubscriptionObj, TopicObj};

use crate::api;
use crate::api::APIResult;
use crate::encore::runtime::v1 as pb;
use crate::names::EncoreName;
use crate::pubsub::manager::SubHandler;
use crate::telemetry::SpanContext;

#[cfg(any(feature = "aws", feature = "gcp", feature = "local"))]
mod backoff;
mod batch;
#[cfg(feature = "gcp")]
mod gcp;
#[cfg(any(feature = "aws", feature = "gcp", feature = "local"))]
mod lease;
mod manager;
mod noop;
#[cfg(feature = "local")]
mod nsq;
mod push_registry;
#[cfg(feature = "gcp")]
pub(crate) mod push_server;
#[cfg(feature = "aws")]
mod sqs_sns;

pub type MessageId = String;

/// The most messages one batch publish takes. GCP takes at most as many in
/// one request.
pub const MAX_BATCH_SIZE: usize = 1000;

/// Refuses a batch of `count` messages when that is more than
/// [`MAX_BATCH_SIZE`], before anything of it is sent. A wrapper checks this
/// before copying a batch it is given.
pub fn check_batch_size(count: usize) -> anyhow::Result<()> {
    anyhow::ensure!(
        count <= MAX_BATCH_SIZE,
        "a batch has at most {MAX_BATCH_SIZE} messages, and this one has {count}"
    );
    Ok(())
}

/// A message to publish in a batch: its payload, its attributes, and its
/// ordering key, which a message on an ordered topic needs and one on an
/// unordered topic cannot have.
#[derive(Debug, Clone, Default)]
pub struct OutgoingMessage {
    pub payload: Vec<u8>,
    pub attrs: HashMap<String, String>,
    pub ordering_key: Option<String>,
}

/// Takes the messages pushed to the process's push subscriptions at
/// `socket`, until the subscriptions stop, logging why when it cannot.
pub(crate) fn serve_push(manager: &Manager, socket: &str, handle: &tokio::runtime::Handle) {
    #[cfg(feature = "gcp")]
    match manager
        .push_server()
        .serve(std::path::PathBuf::from(socket), handle)
    {
        Ok(()) => tracing::debug!("taking Pub/Sub pushes at {socket}"),
        Err(err) => tracing::error!(
            "cannot take Pub/Sub pushes at {socket}, so the messages of push subscriptions \
             are not delivered: {err}"
        ),
    }
    #[cfg(not(feature = "gcp"))]
    {
        let _ = (manager, handle);
        tracing::error!(
            "{}; their messages, to be taken at {socket}, are not delivered",
            crate::provider_not_compiled("GCP Pub/Sub push subscriptions", "`gcp`")
        );
    }
}

pub struct MessageData {
    pub attrs: HashMap<String, String>,
    pub raw_body: Vec<u8>,
}

pub struct Message {
    pub id: MessageId,
    pub publish_time: chrono::DateTime<chrono::Utc>,
    /// starts at 1
    pub attempt: u32,
    /// The key it was published with, on an ordered topic: the provider's
    /// own ordering key.
    pub ordering_key: Option<String>,
    pub data: MessageData,
}

trait Cluster: Debug + Send + Sync {
    fn topic(&self, cfg: &pb::PubSubTopic, publisher_id: xid::Id) -> Arc<dyn Topic + 'static>;
    fn subscription(&self, cfg: &pb::PubSubSubscription) -> Arc<dyn Subscription + 'static>;
}

/// Converts a subscription config duration into a nanosecond count, the unit
/// the delivery implementations compute in. `None` (and negative values) map
/// to 0, which the implementations treat as "use the provider default".
#[cfg(any(feature = "aws", feature = "gcp", feature = "local"))]
fn duration_nanos(d: Option<&prost_types::Duration>) -> i64 {
    d.map_or(0, |d| {
        d.seconds
            .saturating_mul(1_000_000_000)
            .saturating_add(d.nanos as i64)
            .max(0)
    })
}

trait Topic: Debug + Send + Sync {
    fn publish(
        &self,
        msg: MessageData,
        ordering_key: Option<String>,
    ) -> Pin<Box<dyn Future<Output = anyhow::Result<MessageId>> + Send + '_>>;

    /// Publishes the messages, answering for each in the order given. The
    /// messages of one ordering key are published in order, and none after
    /// one of them fails. Not atomic: some can fail and the rest be published.
    ///
    /// By default, one [`publish`](Topic::publish) for each, allowing calls
    /// with different ordering keys to run concurrently.
    fn publish_batch(
        &self,
        batch: batch::Batch,
    ) -> Pin<Box<dyn Future<Output = Vec<anyhow::Result<MessageId>>> + Send + '_>> {
        Box::pin(async move {
            let ranges = (0..batch.len()).map(|i| i..i + 1).collect();
            batch::publish_in_chunks(batch, ranges, |mut run| async move {
                let (msg, key) = run.pop().expect("a run of one");
                vec![self.publish(msg, key).await]
            })
            .await
        })
    }
}

trait Subscription: Debug + Send + Sync {
    fn subscribe(
        &self,
        handler: Arc<SubHandler>,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Pin<Box<dyn Future<Output = APIResult<()>> + Send + 'static>>;

    fn push_handler(&self) -> Option<(String, Arc<dyn PushRequestHandler>)> {
        None
    }
}

/// Runs the messages pushed to one subscription through its handler.
// Only GCP pushes, so without it nothing delivers through one.
#[cfg_attr(not(all(feature = "gcp", unix)), allow(dead_code))]
trait PushRequestHandler: Debug + Sync + Send + 'static {
    fn deliver(
        &self,
        msg: Message,
        transport_parent: Option<SpanContext>,
    ) -> Pin<Box<dyn Future<Output = Result<(), PushError>> + Send + 'static>>;
}

/// Why a pushed message was not handled. Either way it is not acknowledged,
/// and the provider redelivers it.
#[derive(Debug)]
#[cfg_attr(not(all(feature = "gcp", unix)), allow(dead_code))]
pub(crate) enum PushError {
    /// Nothing can take it yet: the app has not subscribed, or the process
    /// is shutting down.
    NotReady,
    /// The subscription's handler failed.
    Failed(api::Error),
}

pub trait SubscriptionHandler: Debug + Send + Sync {
    fn handle_message(
        &self,
        msg: Arc<Message>,
        span_ctx: SpanContext,
    ) -> Pin<Box<dyn Future<Output = Result<(), api::Error>> + Send + 'static>>;
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SubName {
    pub topic: EncoreName,
    pub subscription: EncoreName,
}

/// How many of a subscription's messages an instance handles at once when its
/// config does not say.
#[cfg(any(feature = "aws", feature = "gcp", feature = "local"))]
const DEFAULT_MAX_CONCURRENCY: u32 = 100;

/// How many of the subscription's messages an instance handles at once: what
/// its config says, unless that is none, which metadata from before the parser
/// refused it can say.
#[cfg(any(feature = "aws", feature = "gcp", feature = "local"))]
fn max_concurrency(cfg: &pb::PubSubSubscription) -> u32 {
    cfg.max_concurrency
        .and_then(|n| u32::try_from(n).ok())
        .filter(|&n| n > 0)
        .unwrap_or(DEFAULT_MAX_CONCURRENCY)
}

#[cfg(all(test, any(feature = "aws", feature = "gcp", feature = "local")))]
mod tests {
    use super::*;

    #[test]
    fn a_concurrency_of_none_is_the_default() {
        let with = |max_concurrency| {
            super::max_concurrency(&pb::PubSubSubscription {
                max_concurrency,
                ..Default::default()
            })
        };
        assert_eq!(with(None), 100);
        assert_eq!(with(Some(0)), 100);
        assert_eq!(with(Some(-1)), 100);
        assert_eq!(with(Some(1)), 1);
        assert_eq!(with(Some(500)), 500);
    }
}
