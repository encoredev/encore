use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use anyhow::Result;
use google_cloud_pubsub as gcp;

use crate::encore::runtime::v1 as pb;
use crate::pubsub::batch::Batch;
use crate::pubsub::gcp::LazyGCPClient;
use crate::pubsub::{self, MessageData, MessageId};

#[derive(Debug)]
pub struct Topic {
    client: Arc<LazyGCPClient>,
    /// `projects/<project>/topics/<name>`.
    name: String,
    publisher: tokio::sync::OnceCell<Result<gcp::client::Publisher>>,
}

impl Topic {
    pub(super) fn new(client: Arc<LazyGCPClient>, cfg: &pb::PubSubTopic) -> Self {
        let Some(pb::pub_sub_topic::ProviderConfig::GcpConfig(gcp_cfg)) =
            cfg.provider_config.as_ref()
        else {
            panic!("missing gcp config for topic")
        };

        Self {
            client,
            name: format!("projects/{}/topics/{}", gcp_cfg.project_id, cfg.cloud_name),
            publisher: tokio::sync::OnceCell::new(),
        }
    }

    /// The topic's publisher, which batches the messages published at about
    /// the same time into one request, as Go's does.
    async fn publisher(&self) -> Result<&gcp::client::Publisher> {
        let res = self
            .publisher
            .get_or_init(|| async {
                match self.client.publisher().await {
                    Ok(base) => Ok(base.publisher(self.name.clone()).build()),
                    Err(e) => anyhow::bail!("failed to get gcp client: {e:#}"),
                }
            })
            .await;
        match res {
            Ok(publisher) => Ok(publisher),
            Err(e) => anyhow::bail!("failed to get topic: {e:#}"),
        }
    }
}

fn to_pubsub_message(msg: MessageData, ordering_key: Option<String>) -> gcp::model::Message {
    gcp::model::Message::new()
        .set_data(msg.raw_body)
        .set_attributes(msg.attrs)
        .set_ordering_key(ordering_key.unwrap_or_default())
}

impl pubsub::Topic for Topic {
    fn publish(
        &self,
        msg: MessageData,
        ordering_key: Option<String>,
    ) -> Pin<Box<dyn Future<Output = Result<MessageId>> + Send + '_>> {
        Box::pin(async move {
            let publisher = self.publisher().await?;
            let key = ordering_key.clone();
            match publisher
                .publish(to_pubsub_message(msg, ordering_key))
                .await
            {
                Ok(id) => Ok(id as MessageId),
                Err(err) => {
                    // The publisher stops taking a key's messages after one
                    // fails; each publish stands on its own.
                    if let Some(key) = key {
                        publisher.resume_publish(key);
                    }
                    Err(err.into())
                }
            }
        })
    }

    /// Hands the publisher the whole batch, which it sends in as many
    /// requests as it takes. After a message with an ordering key fails, the
    /// publisher fails the key's later ones, so none is published out of
    /// order; the key is then taken again.
    fn publish_batch(
        &self,
        batch: Batch,
    ) -> Pin<Box<dyn Future<Output = Vec<Result<MessageId>>> + Send + '_>> {
        Box::pin(async move {
            let publisher = match self.publisher().await {
                Ok(publisher) => publisher,
                Err(err) => {
                    let err = format!("{err:#}");
                    return batch
                        .iter()
                        .map(|_| Err(anyhow::anyhow!("{err}")))
                        .collect();
                }
            };

            let (keys, publishing): (Vec<_>, Vec<_>) = batch
                .into_iter()
                .map(|(msg, key)| {
                    let publishing = publisher.publish(to_pubsub_message(msg, key.clone()));
                    (key, publishing)
                })
                .unzip();
            let results = futures_util::future::join_all(publishing).await;

            let mut failed_keys = HashSet::new();
            let results = results
                .into_iter()
                .zip(keys)
                .map(|(result, key)| {
                    result.map_err(|err| {
                        if let Some(key) = key {
                            failed_keys.insert(key);
                        }
                        err.into()
                    })
                })
                .collect();
            for key in failed_keys {
                publisher.resume_publish(key);
            }
            results
        })
    }
}
