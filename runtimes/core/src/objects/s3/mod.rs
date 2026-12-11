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
    pub fn new(cfg: pb::bucket_cluster::S3, secret_access_key: Option<Secret>) -> Self {
        let client = Arc::new(LazyS3Client::new(cfg, secret_access_key));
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
    secret_access_key: Option<Secret>,
    cell: tokio::sync::OnceCell<Arc<s3::Client>>,
}

impl std::fmt::Debug for LazyS3Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LazyS3Client").finish()
    }
}

impl LazyS3Client {
    fn new(cfg: pb::bucket_cluster::S3, secret_access_key: Option<Secret>) -> Self {
        Self {
            cfg,
            secret_access_key,
            cell: tokio::sync::OnceCell::new(),
        }
    }

    async fn get(&self) -> &Arc<s3::Client> {
        self.cell
            .get_or_init(|| async {
                let region = aws_config::Region::new(self.cfg.region.clone());
                // Keep the pinned behavior version; newer ones change retry and timeout defaults.
                #[allow(deprecated)]
                let mut builder =
                    aws_config::defaults(aws_config::BehaviorVersion::v2025_08_07()).region(region);
                if let Some(endpoint) = self.cfg.endpoint.as_ref() {
                    builder = builder.endpoint_url(endpoint.clone());
                }

                if let (Some(access_key_id), Some(secret_access_key)) = (
                    self.cfg.access_key_id.as_ref(),
                    self.secret_access_key.as_ref(),
                ) {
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
                // Uploads already send Content-MD5. The SDK's default (WhenSupported) adds a
                // CRC32 checksum on top, which S3-compatible stores like Cloudflare R2 reject.
                let cfg = s3::config::Builder::from(&cfg)
                    .request_checksum_calculation(
                        s3::config::RequestChecksumCalculation::WhenRequired,
                    )
                    .build();
                Arc::new(s3::Client::from_conf(cfg))
            })
            .await
    }
}

#[cfg(test)]
mod checksum_tests {
    use super::*;
    use crate::objects::{BucketImpl, UploadOptions};

    /// Uploads `size` bytes to a local endpoint that, like Cloudflare R2,
    /// rejects requests carrying a flexible checksum alongside Content-MD5.
    async fn upload(size: usize) {
        use axum::http::{Method, StatusCode};
        use axum::response::IntoResponse;
        use base64::Engine as _;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let app = axum::Router::new().fallback(|req: axum::extract::Request| async move {
            let query = req.uri().query().unwrap_or_default().to_string();
            let method = req.method().clone();
            let headers = req.headers().clone();
            let body = axum::body::to_bytes(req.into_body(), 16 * 1024 * 1024)
                .await
                .unwrap();
            if method == Method::PUT {
                let md5 = base64::engine::general_purpose::STANDARD
                    .encode(md5::compute(&body).as_ref());
                assert_eq!(headers["content-md5"], md5);
                let flexible = headers.keys().any(|k| k.as_str().starts_with("x-amz-checksum-"))
                    || headers.contains_key("x-amz-sdk-checksum-algorithm")
                    || headers.contains_key("x-amz-trailer");
                if flexible {
                    return (
                        StatusCode::BAD_REQUEST,
                        "<Error><Code>InvalidRequest</Code><Message>You can only specify one non-default checksum at a time.</Message></Error>",
                    )
                        .into_response();
                }
                return ([("etag", "\"uploaded\"")], "").into_response();
            }
            if query.contains("uploads") {
                "<InitiateMultipartUploadResult><UploadId>upload</UploadId></InitiateMultipartUploadResult>".into_response()
            } else {
                "<CompleteMultipartUploadResult><ETag>\"uploaded\"</ETag></CompleteMultipartUploadResult>".into_response()
            }
        });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let client = LazyS3Client::new(
            pb::bucket_cluster::S3 {
                region: "us-east-1".to_string(),
                endpoint: Some(endpoint),
                access_key_id: Some("test".to_string()),
                ..Default::default()
            },
            Some(Secret::new_for_test("test")),
        );
        let bucket = Arc::new(Bucket::new(
            Arc::new(client),
            &pb::Bucket {
                encore_name: "files".to_string(),
                cloud_name: "files".to_string(),
                ..Default::default()
            },
        ));
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            bucket.object("avatar.jpg".to_string()).upload(
                Box::new(std::io::Cursor::new(vec![b'x'; size])),
                UploadOptions::default(),
            ),
        )
        .await;
        server.abort();
        let attrs = result.expect("upload timed out").expect("upload failed");
        assert_eq!(attrs.size, size as u64);
    }

    #[tokio::test]
    async fn single_part_upload_sends_only_md5() {
        upload(17).await;
    }

    #[tokio::test]
    async fn multipart_upload_sends_only_md5() {
        upload(8_388_608 + 17).await;
    }
}
