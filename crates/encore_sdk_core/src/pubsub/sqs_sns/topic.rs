use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use anyhow::{Context, Result};

use crate::encore::runtime::v1 as pb;
use crate::encore::runtime::v1::pub_sub_topic::DeliveryGuarantee;
use crate::names::CloudName;
use crate::pubsub::batch::{self, Batch};
use crate::pubsub::sqs_sns::{LazyClient, body};
use crate::pubsub::{self, MessageData, MessageId};

#[derive(Debug)]
pub struct Topic {
    client: Arc<LazyClient>,
    cloud_name: CloudName,
    delivery_guarantee: DeliveryGuarantee,
    publisher_id: xid::Id,
}

impl Topic {
    pub(super) fn new(
        client: Arc<LazyClient>,
        cfg: &pb::PubSubTopic,
        publisher_id: xid::Id,
    ) -> Self {
        Self {
            client,
            cloud_name: cfg.cloud_name.clone().into(),
            delivery_guarantee: cfg.delivery_guarantee(),
            publisher_id,
        }
    }
}

/// The most entries SNS takes in one PublishBatch request.
const MAX_ENTRIES: usize = 10;

/// The most bytes of messages, attributes included, SNS takes in one
/// request: 256 KiB.
const MAX_REQUEST_BYTES: usize = 256 * 1024;

type SnsAttrs = HashMap<String, aws_sdk_sns::types::MessageAttributeValue>;

/// A message's body and attributes as SNS takes them: a body that is not
/// text SNS takes is base64-encoded (see [`body`]).
fn sns_message(msg: MessageData) -> Result<(String, SnsAttrs)> {
    let (data, encoding) = body::encode(msg.raw_body);
    let mut attrs = msg.attrs;
    // The attribute is the transport's, not the publisher's: one a message
    // carries from where it was received is replaced.
    attrs.remove(body::ATTR_BODY_ENCODING);
    if let Some(encoding) = encoding {
        attrs.insert(body::ATTR_BODY_ENCODING.to_string(), encoding.to_string());
    }
    let attrs = attrs
        .into_iter()
        .map(|(k, v)| {
            aws_sdk_sns::types::MessageAttributeValue::builder()
                .data_type("String".to_string())
                .string_value(v)
                .build()
                .map(|val| (k, val))
        })
        .collect::<Result<SnsAttrs, _>>()
        .context("failed to build message attributes")?;
    Ok((data, attrs))
}

impl Topic {
    /// The message group and deduplication ids a message is published with,
    /// on a FIFO topic.
    fn fifo_ids(&self, ordering_key: Option<String>) -> Option<(String, String)> {
        let dedup = || format!("msg_{}", xid::new());
        if let Some(ordering_key) = ordering_key {
            Some((ordering_key, dedup()))
        } else if self.delivery_guarantee == DeliveryGuarantee::ExactlyOnce {
            Some((format!("inst_{}", self.publisher_id), dedup()))
        } else {
            None
        }
    }

    /// Publishes one run of a batch in one PublishBatch request.
    async fn publish_run(&self, run: Batch) -> Vec<Result<MessageId>> {
        let count = run.len();
        let mut answers: Vec<Option<Result<MessageId>>> = (0..count).map(|_| None).collect();
        let mut entries = Vec::with_capacity(count);
        for (i, (msg, key)) in run.into_iter().enumerate() {
            let (data, attrs) = match sns_message(msg) {
                Ok(m) => m,
                Err(err) => {
                    answers[i] = Some(Err(err));
                    continue;
                }
            };
            let mut entry = aws_sdk_sns::types::PublishBatchRequestEntry::builder()
                .id(i.to_string())
                .message(data)
                .set_message_attributes(Some(attrs));
            if let Some((group, dedup)) = self.fifo_ids(key) {
                entry = entry
                    .message_group_id(group)
                    .message_deduplication_id(dedup);
            }
            match entry.build() {
                Ok(entry) => entries.push(entry),
                Err(err) => answers[i] = Some(Err(anyhow::Error::from(err))),
            }
        }

        if !entries.is_empty() {
            let client = self.client.get_sns().await;
            let result = client
                .publish_batch()
                .topic_arn(self.cloud_name.to_string())
                .set_publish_batch_request_entries(Some(entries))
                .send()
                .await;
            match result {
                Ok(out) => {
                    let index = |id: Option<&str>| id.and_then(|id| id.parse::<usize>().ok());
                    for ok in out.successful() {
                        if let Some(slot) = index(ok.id()).and_then(|i| answers.get_mut(i)) {
                            *slot = Some(Ok(ok.message_id().unwrap_or_default().to_string()));
                        }
                    }
                    for failed in out.failed() {
                        if let Some(slot) =
                            index(Some(failed.id())).and_then(|i| answers.get_mut(i))
                        {
                            *slot = Some(Err(anyhow::anyhow!(
                                "{}: {}",
                                failed.code(),
                                failed.message().unwrap_or("the message was not published")
                            )));
                        }
                    }
                }
                Err(err) => {
                    let err = format!("{:#}", anyhow::Error::from(err));
                    for slot in answers.iter_mut().filter(|a| a.is_none()) {
                        *slot = Some(Err(anyhow::anyhow!("{err}")));
                    }
                }
            }
        }

        answers
            .into_iter()
            .map(|a| {
                a.unwrap_or_else(|| Err(anyhow::anyhow!("SNS did not answer for the message")))
            })
            .collect()
    }
}

impl pubsub::Topic for Topic {
    fn publish(
        &self,
        msg: MessageData,
        ordering_key: Option<String>,
    ) -> Pin<Box<dyn Future<Output = Result<MessageId>> + Send + '_>> {
        Box::pin(async move {
            let (data, attrs) = sns_message(msg)?;

            let client = self.client.get_sns().await;
            let mut params = client
                .publish()
                .topic_arn(self.cloud_name.to_string())
                .message(data);

            if let Some((group, dedup)) = self.fifo_ids(ordering_key) {
                params = params.message_group_id(group);
                params = params.message_deduplication_id(dedup);
            }

            let result = params.set_message_attributes(Some(attrs)).send().await;

            match result {
                Ok(id) => Ok(id.message_id.unwrap_or("".to_string()) as MessageId),
                Err(e) => Err(e.into()),
            }
        })
    }

    /// One PublishBatch request for each run of the batch that fits in one.
    /// SNS answers for each entry of a request on its own, and does not
    /// promise to hold back a later entry of a message group when an earlier
    /// one fails, so a run holds at most one message of each ordering key.
    fn publish_batch(
        &self,
        batch: Batch,
    ) -> Pin<Box<dyn Future<Output = Vec<Result<MessageId>>> + Send + '_>> {
        Box::pin(async move {
            let ranges = batch::chunks_one_per_key(
                batch.iter().map(|(msg, key)| {
                    // SNS counts each attribute's data type too, and the body
                    // as it is sent.
                    let size = batch::message_size(msg, None) - msg.raw_body.len()
                        + body::encoded_size(&msg.raw_body)
                        + msg.attrs.len() * "String".len();
                    (size, key.as_deref())
                }),
                MAX_ENTRIES,
                MAX_REQUEST_BYTES,
            );
            batch::publish_in_chunks(batch, ranges, |run| self.publish_run(run)).await
        })
    }
}
