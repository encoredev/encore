use std::fmt::Debug;
use std::sync::Arc;

use crate::encore::runtime::v1 as pb;
use crate::objects;
use crate::objects::gcs::bucket::Bucket;
use anyhow::Context;
use gcloud_storage as gcs;

mod bucket;
mod raw;

#[derive(Debug)]
pub struct Cluster {
    client: Arc<LazyGCSClient>,
}

impl Cluster {
    pub fn new(cfg: pb::bucket_cluster::Gcs) -> Self {
        let client = Arc::new(LazyGCSClient::new(cfg));

        // Initialize on the first managed operation, so authentication and
        // client construction are cancelled and joined during shutdown.
        Self { client }
    }
}

impl objects::ClusterImpl for Cluster {
    fn bucket(self: Arc<Self>, cfg: &pb::Bucket) -> Arc<dyn objects::BucketImpl + 'static> {
        Arc::new(Bucket::new(self.client.clone(), cfg))
    }
}

struct LazyGCSClient {
    cfg: pb::bucket_cluster::Gcs,
    cell: tokio::sync::OnceCell<anyhow::Result<Arc<Clients>>>,
}

/// The GCS clients of a cluster: the `gcloud-storage` client, and the
/// raw JSON API calls it can't express, with the same credentials.
struct Clients {
    storage: gcs::client::Client,
    raw: raw::Raw,
}

impl Debug for LazyGCSClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LazyGCPClient").finish()
    }
}

impl LazyGCSClient {
    fn new(cfg: pb::bucket_cluster::Gcs) -> Self {
        Self {
            cfg,
            cell: tokio::sync::OnceCell::new(),
        }
    }

    async fn get(&self) -> &anyhow::Result<Arc<Clients>> {
        self.cell.get_or_init(|| initialize(&self.cfg)).await
    }
}

async fn initialize(cfg: &pb::bucket_cluster::Gcs) -> anyhow::Result<Arc<Clients>> {
    let mut config = gcs::client::ClientConfig {
        // The core's TLS, rather than the client's default, which is
        // reqwest's own: that verifies with the system's CA certificates, and
        // a client of it does not build, and panics, on a Linux machine that
        // has none, even for the local emulator over plain HTTP. Ours trusts
        // the webpki roots too, as the client did before.
        http: Some(
            reqwest_middleware::ClientBuilder::new(
                reqwest::Client::builder()
                    .tls_backend_preconfigured(crate::tls::gcs_client_config())
                    .build()
                    .context("build the GCS client's HTTP client")?,
            )
            .build(),
        ),
        ..Default::default()
    };
    if let Some(endpoint) = &cfg.endpoint {
        config.storage_endpoint.clone_from(endpoint);
    }

    if cfg.anonymous {
        config = config.anonymous();
    } else {
        // The credentials build HTTP clients of their own, with reqwest's
        // TLS, and unwrap them: an error here, in place of that panic.
        reqwest::Client::builder()
            .build()
            .context("Google's credentials need the system's CA certificates")?;
        config = config
            .with_auth()
            .await
            .inspect_err(|e| tracing::error!("unable to resolve client config: {e:?}"))
            .context("unable to resolve client config")?;
    }

    let token = config
        .token_source_provider
        .as_ref()
        .map(|provider| provider.token_source());
    let raw = raw::Raw::new(&config.storage_endpoint, token);
    Ok(Arc::new(Clients {
        storage: gcs::client::Client::new(config),
        raw,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cluster_new_works_without_a_tokio_runtime() {
        // Constructing a GCS cluster must not require an ambient tokio runtime:
        // the slim-fork SDKs build the runtime (and its objects manager) off any
        // tokio context, e.g. Python's `Runtime()`. Before the fix this panicked
        // with "there is no reactor running".
        let cfg = pb::bucket_cluster::Gcs {
            endpoint: Some("http://127.0.0.1:1".to_string()),
            anonymous: true,
            local_sign: None,
        };
        let _cluster = Cluster::new(cfg);
    }

    #[test]
    fn public_url_appends_only_the_key_to_a_prefixed_bucket() {
        // Encore Cloud gives a partition a key prefix and a public base URL
        // that already addresses the partition; its CDN adds the prefix itself.
        let cluster = Arc::new(Cluster::new(pb::bucket_cluster::Gcs {
            endpoint: Some("http://127.0.0.1:1".to_string()),
            anonymous: true,
            local_sign: None,
        }));
        let bucket = objects::ClusterImpl::bucket(
            cluster,
            &pb::Bucket {
                encore_name: "files".to_string(),
                cloud_name: "shared".to_string(),
                key_prefix: Some("partition/".to_string()),
                public_base_url: Some("https://cdn.example/b/partition-id".to_string()),
                ..Default::default()
            },
        );
        let object = bucket.object("a/test.txt".to_string());
        assert_eq!(
            object.public_url().unwrap(),
            "https://cdn.example/b/partition-id/a/test.txt"
        );
    }
}
