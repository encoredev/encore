use std::sync::Arc;

use anyhow::Context;
use google_cloud_pubsub as gcp;

use crate::encore::runtime::v1 as pb;
use crate::pubsub;
use crate::pubsub::gcp::sub::Subscription;
use crate::pubsub::gcp::topic::Topic;

mod push_sub;
mod sub;
mod topic;
#[derive(Debug)]
pub struct Cluster {
    client: Arc<LazyGCPClient>,
}

impl Cluster {
    pub fn new() -> Self {
        let client = Arc::new(LazyGCPClient::new());
        Self { client }
    }
}

impl pubsub::Cluster for Cluster {
    fn topic(
        &self,
        cfg: &pb::PubSubTopic,
        _publisher_id: xid::Id,
    ) -> Arc<dyn pubsub::Topic + 'static> {
        Arc::new(Topic::new(self.client.clone(), cfg))
    }

    fn subscription(
        &self,
        cfg: &pb::PubSubSubscription,
    ) -> Arc<dyn pubsub::Subscription + 'static> {
        // A push subscription's messages come to the push server; the
        // gateway, which receives them, verifies them with the push config.
        if cfg.push_only {
            return Arc::new(push_sub::PushSubscription::new(cfg));
        }

        Arc::new(Subscription::new(self.client.clone(), cfg))
    }
}

/// The Pub/Sub clients, made when first used: with the credentials the
/// environment gives (Application Default Credentials).
#[derive(Debug)]
struct LazyGCPClient {
    publisher: tokio::sync::OnceCell<anyhow::Result<gcp::client::BasePublisher>>,
    subscriber: tokio::sync::OnceCell<anyhow::Result<gcp::client::Subscriber>>,
}

impl LazyGCPClient {
    fn new() -> Self {
        Self {
            publisher: tokio::sync::OnceCell::new(),
            subscriber: tokio::sync::OnceCell::new(),
        }
    }

    async fn publisher(&self) -> &anyhow::Result<gcp::client::BasePublisher> {
        self.publisher
            .get_or_init(|| async {
                gcp::client::BasePublisher::builder()
                    .build()
                    .await
                    .inspect_err(|e| {
                        tracing::error!("failed to make the GCP Pub/Sub publisher: {e:?}")
                    })
                    .context("make the GCP Pub/Sub publisher")
            })
            .await
    }

    async fn subscriber(&self) -> &anyhow::Result<gcp::client::Subscriber> {
        self.subscriber
            .get_or_init(|| async {
                gcp::client::Subscriber::builder()
                    .build()
                    .await
                    .inspect_err(|e| {
                        tracing::error!("failed to make the GCP Pub/Sub subscriber: {e:?}")
                    })
                    .context("make the GCP Pub/Sub subscriber")
            })
            .await
    }
}
