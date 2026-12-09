use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::SystemTime;

use futures::future;
use tokio::io::AsyncRead;

use crate::objects;
use crate::{EncoreName, encore::runtime::v1 as pb};

use super::{
    AttrsOptions, DeleteOptions, DownloadOptions, DownloadUrlOptions, ExistsOptions,
    ExtendRetentionOptions, ListOptions, PublicUrlError, UpdateAttrs, UpdateAttrsOptions,
    UploadUrlOptions,
};

/// Buckets that do nothing: of a cluster with no provider, or one whose
/// provider this build was compiled without, which `reason` then says.
#[derive(Debug, Default)]
pub struct Cluster {
    reason: Option<Arc<str>>,
}

impl Cluster {
    /// A cluster whose provider this build was compiled without: `reason`
    /// says which feature it needs.
    #[allow(dead_code)] // Unused when every provider is compiled in.
    pub fn not_compiled(reason: String) -> Self {
        Self {
            reason: Some(reason.into()),
        }
    }
}

#[derive(Debug)]
pub struct Bucket {
    name: EncoreName,
    reason: Option<Arc<str>>,
}

impl Bucket {
    pub fn new(name: EncoreName) -> Self {
        Self { name, reason: None }
    }

    /// The error of every operation: `what` can't be done.
    fn unsupported(&self, what: &str) -> anyhow::Error {
        match &self.reason {
            Some(reason) => anyhow::anyhow!("bucket {:?} cannot {what}: {reason}", self.name),
            None => anyhow::anyhow!("noop bucket does not support {what}"),
        }
    }
}

#[derive(Debug)]
pub struct Object {
    bkt: Arc<Bucket>,
    name: String,
}

impl objects::ClusterImpl for Cluster {
    fn bucket(self: Arc<Self>, cfg: &pb::Bucket) -> Arc<dyn objects::BucketImpl> {
        Arc::new(Bucket {
            name: cfg.encore_name.clone().into(),
            reason: self.reason.clone(),
        })
    }
}

impl objects::BucketImpl for Bucket {
    fn name(&self) -> &EncoreName {
        &self.name
    }

    fn object(self: Arc<Self>, name: String) -> Arc<dyn objects::ObjectImpl> {
        Arc::new(Object {
            name,
            bkt: self.clone(),
        })
    }

    fn list(
        self: Arc<Self>,
        _options: ListOptions,
    ) -> Pin<Box<dyn Future<Output = Result<objects::ListStream, objects::Error>> + Send + 'static>>
    {
        let err = self.unsupported("list");
        Box::pin(async move { Err(objects::Error::Internal(err)) })
    }

    fn list_versions(
        self: Arc<Self>,
        _options: ListOptions,
    ) -> Pin<
        Box<dyn Future<Output = Result<objects::VersionStream, objects::Error>> + Send + 'static>,
    > {
        Box::pin(future::ready(Err(objects::Error::Internal(
            self.unsupported("list versions"),
        ))))
    }
}

impl objects::ObjectImpl for Object {
    fn bucket_name(&self) -> &EncoreName {
        &self.bkt.name
    }

    fn key(&self) -> &str {
        &self.name
    }

    fn update_attrs(
        self: Arc<Self>,
        _attrs: UpdateAttrs,
        _options: UpdateAttrsOptions,
    ) -> Pin<Box<dyn Future<Output = Result<objects::ObjectAttrs, objects::Error>> + Send>> {
        Box::pin(future::ready(Err(objects::Error::Internal(
            self.bkt.unsupported("update attributes"),
        ))))
    }

    fn extend_retention(
        self: Arc<Self>,
        _until: SystemTime,
        _options: ExtendRetentionOptions,
    ) -> Pin<Box<dyn Future<Output = Result<objects::ObjectAttrs, objects::Error>> + Send>> {
        Box::pin(future::ready(Err(objects::Error::Internal(
            self.bkt.unsupported("extend retention"),
        ))))
    }

    fn attrs(
        self: Arc<Self>,
        _options: AttrsOptions,
    ) -> Pin<Box<dyn Future<Output = Result<objects::ObjectAttrs, objects::Error>> + Send>> {
        Box::pin(future::ready(Err(objects::Error::Internal(
            self.bkt.unsupported("attrs"),
        ))))
    }

    fn signed_upload_url(
        self: Arc<Self>,
        _options: UploadUrlOptions,
    ) -> Pin<Box<dyn Future<Output = Result<String, objects::Error>> + Send>> {
        Box::pin(future::ready(Err(objects::Error::Internal(
            self.bkt.unsupported("getting upload URL"),
        ))))
    }

    fn signed_download_url(
        self: Arc<Self>,
        _options: DownloadUrlOptions,
    ) -> Pin<Box<dyn Future<Output = Result<String, objects::Error>> + Send>> {
        Box::pin(future::ready(Err(objects::Error::Internal(
            self.bkt.unsupported("getting download URL"),
        ))))
    }

    fn exists(
        self: Arc<Self>,
        _options: ExistsOptions,
    ) -> Pin<Box<dyn Future<Output = Result<bool, objects::Error>> + Send>> {
        Box::pin(future::ready(Err(objects::Error::Internal(
            self.bkt.unsupported("exists"),
        ))))
    }

    fn upload(
        self: Arc<Self>,
        _data: Box<dyn AsyncRead + Unpin + Send + Sync + 'static>,
        _options: objects::UploadOptions,
    ) -> Pin<Box<dyn Future<Output = Result<objects::ObjectAttrs, objects::Error>> + Send>> {
        Box::pin(future::ready(Err(objects::Error::Other(
            self.bkt.unsupported("upload"),
        ))))
    }

    fn download(
        self: Arc<Self>,
        _options: DownloadOptions,
    ) -> Pin<Box<dyn Future<Output = Result<objects::Download, objects::Error>> + Send>> {
        let err = self.bkt.unsupported("download");
        Box::pin(async move { Err(objects::Error::Internal(err)) })
    }

    fn delete(
        self: Arc<Self>,
        _options: DeleteOptions,
    ) -> Pin<Box<dyn Future<Output = Result<(), objects::Error>> + Send>> {
        Box::pin(future::ready(Err(objects::Error::Internal(
            self.bkt.unsupported("delete"),
        ))))
    }

    fn public_url(&self) -> Result<String, PublicUrlError> {
        Err(PublicUrlError::NoopBucket)
    }
}
