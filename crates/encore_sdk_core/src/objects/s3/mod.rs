use std::sync::Arc;

use crate::encore::runtime::v1 as pb;
use crate::objects;
use crate::objects::s3::bucket::Bucket;
use crate::secrets::Secret;
use aws_sdk_s3 as s3;

mod bucket;

#[derive(Debug)]
pub struct Cluster {
    client: Arc<LazyS3Client>,
}

impl Cluster {
    /// `access_key_id` is the resolver of the config's `access_key_id_data`,
    /// and `secret_access_key` of its `secret_access_key`.
    pub fn new(
        cfg: pb::bucket_cluster::S3,
        access_key_id: Option<Secret>,
        secret_access_key: Option<Secret>,
    ) -> Self {
        let client = Arc::new(LazyS3Client::new(cfg, access_key_id, secret_access_key));
        Self { client }
    }
}

impl objects::ClusterImpl for Cluster {
    fn bucket(self: Arc<Self>, cfg: &pb::Bucket) -> Arc<dyn objects::BucketImpl + 'static> {
        Arc::new(Bucket::new(self.client.clone(), cfg))
    }
}

struct LazyS3Client {
    cfg: pb::bucket_cluster::S3,
    /// The access key id from `cfg.access_key_id_data`, which takes the
    /// place of `cfg.access_key_id` when there is one.
    access_key_id: Option<Secret>,
    secret_access_key: Option<Secret>,
    /// Whether the endpoint is Cloudflare R2's, which lacks some S3 features.
    is_r2: bool,
    cell: tokio::sync::OnceCell<Arc<s3::Client>>,
}

impl std::fmt::Debug for LazyS3Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LazyS3Client").finish()
    }
}

impl LazyS3Client {
    fn new(
        cfg: pb::bucket_cluster::S3,
        access_key_id: Option<Secret>,
        secret_access_key: Option<Secret>,
    ) -> Self {
        let is_r2 = cfg.endpoint.as_deref().is_some_and(is_r2_endpoint);
        Self {
            cfg,
            access_key_id,
            secret_access_key,
            is_r2,
            cell: tokio::sync::OnceCell::new(),
        }
    }

    async fn get(&self) -> &Arc<s3::Client> {
        self.cell
            .get_or_init(|| async {
                let region = aws_config::Region::new(self.cfg.region.clone());
                let mut builder =
                    crate::tls::aws_config(aws_config::BehaviorVersion::v2026_01_12())
                        .region(region);
                if let Some(endpoint) = self.cfg.endpoint.as_ref() {
                    builder = builder.endpoint_url(endpoint.clone());
                }

                // The key id is resolved only for explicit credentials:
                // without a secret key, the default credential chain is used,
                // whatever the key id says or whether it resolves.
                let explicit = self
                    .secret_access_key
                    .as_ref()
                    .and_then(|secret| Some((self.access_key_id()?, secret)));
                if let Some((access_key_id, secret_access_key)) = explicit {
                    use aws_credential_types::Credentials;
                    let secret_access_key = secret_access_key
                        .get()
                        .expect("unable to resolve s3 secret access key");
                    let secret_access_key = std::str::from_utf8(secret_access_key)
                        .expect("unable to parse s3 secret access key as utf-8");

                    builder = builder.credentials_provider(Credentials::new(
                        access_key_id,
                        secret_access_key,
                        None,
                        None,
                        "encore-runtime",
                    ));
                }

                let cfg = builder.load().await;
                let cfg = s3::config::Builder::from(&cfg)
                    .force_path_style(self.cfg.force_path_style)
                    .build();
                Arc::new(s3::Client::from_conf(cfg))
            })
            .await
    }
}

impl LazyS3Client {
    /// The explicit access key id, if any: `access_key_id_data`'s, resolved
    /// by the process, or else the config's plain `access_key_id`.
    fn access_key_id(&self) -> Option<String> {
        match &self.access_key_id {
            Some(secret) => {
                let id = secret.get().expect("unable to resolve s3 access key id");
                let id =
                    std::str::from_utf8(id).expect("unable to parse s3 access key id as utf-8");
                Some(id.to_string())
            }
            None => self.cfg.access_key_id.clone(),
        }
    }
}

/// Whether `endpoint` is Cloudflare R2's: `https://<account>.r2.cloudflarestorage.com`,
/// or a jurisdiction's, such as `<account>.eu.r2.cloudflarestorage.com`.
fn is_r2_endpoint(endpoint: &str) -> bool {
    url::Url::parse(endpoint)
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
        .is_some_and(|host| host.ends_with(".r2.cloudflarestorage.com"))
}

#[cfg(test)]
mod access_key_id_tests {
    use super::{LazyS3Client, pb};
    use crate::secrets::Secret;

    fn s3(access_key_id: Option<&str>) -> pb::bucket_cluster::S3 {
        pb::bucket_cluster::S3 {
            access_key_id: access_key_id.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn the_resolved_access_key_id_takes_the_plain_ones_place() {
        let client = LazyS3Client::new(
            s3(Some("plain")),
            Some(Secret::new_for_test("resolved")),
            None,
        );
        assert_eq!(client.access_key_id().as_deref(), Some("resolved"));
    }

    /// Without a secret key, the default credential chain is used, and the
    /// key id is not resolved: a reference to a variable that isn't set
    /// doesn't stop the client from being made.
    #[tokio::test]
    async fn a_key_id_without_a_secret_key_is_not_resolved() {
        use crate::encore::runtime::v1::{SecretData, secret_data};
        let unset = crate::secrets::Manager::new(Vec::new(), &[]).load(SecretData {
            source: Some(secret_data::Source::Env(
                "ENCORE_TEST_S3_KEY_ID_THAT_IS_NOT_SET".to_string(),
            )),
            ..Default::default()
        });
        let cfg = pb::bucket_cluster::S3 {
            region: "us-east-1".to_string(),
            ..Default::default()
        };
        LazyS3Client::new(cfg, Some(unset), None).get().await;
    }

    #[test]
    fn the_plain_access_key_id_is_used_without_a_resolved_one() {
        let client = LazyS3Client::new(s3(Some("plain")), None, None);
        assert_eq!(client.access_key_id().as_deref(), Some("plain"));
        let client = LazyS3Client::new(s3(None), None, None);
        assert_eq!(client.access_key_id(), None);
    }
}

#[cfg(test)]
mod path_style_tests {
    use super::{LazyS3Client, pb};
    use crate::secrets::Secret;

    /// The path and Host of the first request a client with
    /// `force_path_style` makes to an endpoint named by host name, as a
    /// Docker Compose service's is.
    async fn first_path_style_request() -> (String, String) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let tx = std::sync::Arc::new(std::sync::Mutex::new(Some(tx)));
        let app = axum::Router::new().fallback(move |req: axum::extract::Request| {
            let host = req
                .headers()
                .get(axum::http::header::HOST)
                .and_then(|h| h.to_str().ok())
                .unwrap_or_default()
                .to_string();
            if let Some(tx) = tx.lock().unwrap().take() {
                let _ = tx.send((req.uri().path().to_string(), host));
            }
            async { axum::http::StatusCode::NOT_FOUND }
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let cfg = pb::bucket_cluster::S3 {
            region: "us-east-1".to_string(),
            endpoint: Some(format!("http://localhost:{port}")),
            access_key_id: Some("minio".to_string()),
            force_path_style: true,
            ..Default::default()
        };
        let client = LazyS3Client::new(cfg, None, Some(Secret::new_for_test("minio-secret")));
        let request = client
            .get()
            .await
            .head_object()
            .bucket("files")
            .key("a/b.txt")
            .send();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(10), request).await;
        let seen = tokio::time::timeout(std::time::Duration::from_secs(1), rx).await;
        server.abort();
        seen.expect("the request reached the endpoint").unwrap()
    }

    #[tokio::test]
    async fn force_path_style_puts_the_bucket_in_the_path() {
        let (path, host) = first_path_style_request().await;
        assert_eq!(path, "/files/a/b.txt");
        assert!(host.starts_with("localhost:"), "{host}");
    }
}

#[cfg(test)]
mod r2_tests {
    #[test]
    fn r2_endpoints_are_recognized() {
        assert!(super::is_r2_endpoint(
            "https://abc123.r2.cloudflarestorage.com"
        ));
        assert!(super::is_r2_endpoint(
            "https://abc123.eu.r2.cloudflarestorage.com/"
        ));
        assert!(!super::is_r2_endpoint("https://s3.us-east-1.amazonaws.com"));
        assert!(!super::is_r2_endpoint(
            "https://r2.cloudflarestorage.com.example.com"
        ));
        assert!(!super::is_r2_endpoint("not a url"));
    }
}
