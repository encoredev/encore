use std::sync::Arc;

use crate::encore::runtime::v1 as pb;
use crate::pubsub;
use crate::pubsub::sqs_sns::sub::Subscription;
use crate::pubsub::sqs_sns::topic::Topic;

mod body;
mod fetcher;
mod sub;
mod topic;

#[derive(Debug)]
pub struct Cluster {
    /// publisher_id is a unique ID for this Encore app instance, used as the Message Group ID
    /// for topics which don't specify a grouping field. This is based on [AWS's recommendation]
    /// that each producer should have a unique message group ID to send all it's messages.
    ///
    /// [AWS's recommendation]: https://docs.aws.amazon.com/AWSSimpleQueueService/latest/SQSDeveloperGuide/FIFO-queues-understanding-logic.html
    _publisher_id: xid::Id,

    client: Arc<LazyClient>,
}

impl Cluster {
    pub fn new() -> Self {
        let publisher_id = xid::new();
        let client = Arc::new(LazyClient::new());
        Self {
            _publisher_id: publisher_id,
            client,
        }
    }
}

impl pubsub::Cluster for Cluster {
    fn topic(
        &self,
        cfg: &pb::PubSubTopic,
        publisher_id: xid::Id,
    ) -> Arc<dyn pubsub::Topic + 'static> {
        Arc::new(Topic::new(self.client.clone(), cfg, publisher_id))
    }

    fn subscription(
        &self,
        cfg: &pb::PubSubSubscription,
    ) -> Arc<dyn pubsub::Subscription + 'static> {
        Arc::new(Subscription::new(self.client.clone(), cfg))
    }
}

#[derive(Debug)]
struct LazyClient {
    sns_cell: tokio::sync::OnceCell<aws_sdk_sns::Client>,
    sqs_cell: tokio::sync::OnceCell<aws_sdk_sqs::Client>,
}

impl LazyClient {
    fn new() -> Self {
        Self {
            sns_cell: tokio::sync::OnceCell::new(),
            sqs_cell: tokio::sync::OnceCell::new(),
        }
    }

    async fn config(&self) -> aws_config::SdkConfig {
        // The region is looked up as the rest is, with the config's HTTPS
        // client: a `RegionProviderChain` of its own has none, as the AWS
        // crates are built without their default one, and panics.
        crate::tls::aws_config(aws_config::BehaviorVersion::v2026_01_12())
            .load()
            .await
    }

    async fn get_sns(&self) -> &aws_sdk_sns::Client {
        self.sns_cell
            .get_or_init(|| async {
                let cfg = self.config().await;
                aws_sdk_sns::Client::new(&cfg)
            })
            .await
    }

    async fn get_sqs(&self) -> &aws_sdk_sqs::Client {
        self.sqs_cell
            .get_or_init(|| async {
                let cfg = self.config().await;
                aws_sdk_sqs::Client::new(&cfg)
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Set in the process [`the_config_loads`] runs [`load_config`] in.
    const LOAD: &str = "ENCORE_TEST_LOAD_AWS_CONFIG";

    /// Does nothing on its own: see [`the_config_loads`].
    #[tokio::test]
    async fn load_config() {
        if std::env::var_os(LOAD).is_some() {
            let cfg = LazyClient::new().config().await;
            assert_eq!(cfg.region().unwrap().as_ref(), "eu-north-1");
        }
    }

    /// Loading the config reads the process's environment, so it is done in
    /// another, whose region is set and where there is no metadata server to
    /// ask.
    #[test]
    fn the_config_loads() {
        let test = concat!(module_path!(), "::load_config");
        let (_, test) = test.split_once("::").unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([test, "--exact", "--nocapture"])
            .env(LOAD, "1")
            .env("AWS_REGION", "eu-north-1")
            .env("AWS_EC2_METADATA_DISABLED", "true")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{stdout}{stderr}");
        assert!(stdout.contains("1 passed"), "{stdout}{stderr}");
    }
}
