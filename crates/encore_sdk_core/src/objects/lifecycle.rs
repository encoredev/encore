//! Provider handles and response bodies remain owned by the manager after an
//! SDK handle has been cloned, or an application stops polling a stream.
use super::*;
use crate::resource_lifecycle::{Lifecycle, Resource};

pub(super) struct ManagedBucket {
    name: EncoreName,
    provider: Option<&'static str>,
    metadata_limit: usize,
    default_storage_class: Option<StorageClass>,
    imp: Resource<Arc<dyn BucketImpl>>,
    lifecycle: Lifecycle,
}
impl Debug for ManagedBucket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("ManagedBucket").field(&self.name).finish()
    }
}
impl ManagedBucket {
    pub fn wrap(imp: Arc<dyn BucketImpl>, lifecycle: Lifecycle) -> Arc<dyn BucketImpl> {
        Arc::new(Self {
            name: imp.name().clone(),
            provider: imp.provider(),
            metadata_limit: imp.metadata_limit(),
            default_storage_class: imp.default_storage_class(),
            imp: lifecycle.resource(imp),
            lifecycle,
        })
    }
}
fn closed() -> Error {
    Error::Other(crate::resource_lifecycle::Closed.into())
}
impl BucketImpl for ManagedBucket {
    fn name(&self) -> &EncoreName {
        &self.name
    }
    fn provider(&self) -> Option<&'static str> {
        self.provider
    }
    fn metadata_limit(&self) -> usize {
        self.metadata_limit
    }
    fn default_storage_class(&self) -> Option<StorageClass> {
        self.default_storage_class
    }
    fn object(self: Arc<Self>, name: String) -> Arc<dyn ObjectImpl> {
        let imp = self.imp.get().map(|imp| imp.object(name.clone()));
        Arc::new(ManagedObject {
            name,
            bucket: self.name.clone(),
            imp: self.lifecycle.resource(imp),
            lifecycle: self.lifecycle.clone(),
        })
    }
    fn list_versions(
        self: Arc<Self>,
        options: ListOptions,
    ) -> Pin<Box<dyn Future<Output = Result<VersionStream, Error>> + Send>> {
        Box::pin(async move {
            let imp = self.imp.get().ok_or_else(closed)?;
            let lifecycle = self.lifecycle.clone();
            // Begun here, in the caller's context, as every operation is:
            // the task `run` owns it in has none, and a bucket of a test
            // session reads which test the operation is for from it.
            let listing = imp.list_versions(options);
            self.lifecycle
                .run(async move {
                    let stream = listing.await?;
                    Ok(
                        Box::new(lifecycle.stream(stream.into(), Some(Err(closed()))))
                            as VersionStream,
                    )
                })
                .await
                .map_err(|_| closed())?
        })
    }
    fn list(
        self: Arc<Self>,
        options: ListOptions,
    ) -> Pin<Box<dyn Future<Output = Result<ListStream, Error>> + Send>> {
        Box::pin(async move {
            let imp = self.imp.get().ok_or_else(closed)?;
            let lifecycle = self.lifecycle.clone();
            // Begun in the caller's context: see `list_versions`.
            let listing = imp.list(options);
            self.lifecycle
                .run(async move {
                    let stream = listing.await?;
                    Ok(
                        Box::new(lifecycle.stream(stream.into(), Some(Err(closed()))))
                            as ListStream,
                    )
                })
                .await
                .map_err(|_| closed())?
        })
    }
}
struct ManagedObject {
    name: String,
    bucket: EncoreName,
    imp: Resource<Option<Arc<dyn ObjectImpl>>>,
    lifecycle: Lifecycle,
}
impl Debug for ManagedObject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("ManagedObject").field(&self.name).finish()
    }
}
impl ObjectImpl for ManagedObject {
    fn bucket_name(&self) -> &EncoreName {
        &self.bucket
    }
    fn key(&self) -> &str {
        &self.name
    }
    fn public_url(&self) -> Result<String, PublicUrlError> {
        self.imp
            .get()
            .flatten()
            .ok_or(PublicUrlError::NoopBucket)?
            .public_url()
    }
    fn update_attrs(
        self: Arc<Self>,
        attrs: UpdateAttrs,
        options: UpdateAttrsOptions,
    ) -> Pin<Box<dyn Future<Output = Result<ObjectAttrs, Error>> + Send>> {
        Box::pin(async move {
            let imp = self.imp.get().flatten().ok_or_else(closed)?;
            self.lifecycle
                .run(imp.update_attrs(attrs, options))
                .await
                .map_err(|_| closed())?
        })
    }
    fn extend_retention(
        self: Arc<Self>,
        until: std::time::SystemTime,
        options: ExtendRetentionOptions,
    ) -> Pin<Box<dyn Future<Output = Result<ObjectAttrs, Error>> + Send>> {
        Box::pin(async move {
            let imp = self.imp.get().flatten().ok_or_else(closed)?;
            self.lifecycle
                .run(imp.extend_retention(until, options))
                .await
                .map_err(|_| closed())?
        })
    }
    fn exists(
        self: Arc<Self>,
        options: ExistsOptions,
    ) -> Pin<Box<dyn Future<Output = Result<bool, Error>> + Send>> {
        Box::pin(async move {
            let imp = self.imp.get().flatten().ok_or_else(closed)?;
            let result = self
                .lifecycle
                .run(imp.exists(options))
                .await
                .map_err(|_| closed())??;
            Ok(result)
        })
    }
    fn signed_upload_url(
        self: Arc<Self>,
        options: UploadUrlOptions,
    ) -> Pin<Box<dyn Future<Output = Result<String, Error>> + Send>> {
        Box::pin(async move {
            let imp = self.imp.get().flatten().ok_or_else(closed)?;
            let result = self
                .lifecycle
                .run(imp.signed_upload_url(options))
                .await
                .map_err(|_| closed())??;
            Ok(result)
        })
    }
    fn signed_download_url(
        self: Arc<Self>,
        options: DownloadUrlOptions,
    ) -> Pin<Box<dyn Future<Output = Result<String, Error>> + Send>> {
        Box::pin(async move {
            let imp = self.imp.get().flatten().ok_or_else(closed)?;
            let result = self
                .lifecycle
                .run(imp.signed_download_url(options))
                .await
                .map_err(|_| closed())??;
            Ok(result)
        })
    }
    fn attrs(
        self: Arc<Self>,
        options: AttrsOptions,
    ) -> Pin<Box<dyn Future<Output = Result<ObjectAttrs, Error>> + Send>> {
        Box::pin(async move {
            let imp = self.imp.get().flatten().ok_or_else(closed)?;
            let result = self
                .lifecycle
                .run(imp.attrs(options))
                .await
                .map_err(|_| closed())??;
            Ok(result)
        })
    }
    fn delete(
        self: Arc<Self>,
        options: DeleteOptions,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send>> {
        Box::pin(async move {
            let imp = self.imp.get().flatten().ok_or_else(closed)?;
            self.lifecycle
                .run(imp.delete(options))
                .await
                .map_err(|_| closed())??;
            Ok(())
        })
    }
    fn upload(
        self: Arc<Self>,
        data: Box<dyn AsyncRead + Unpin + Send + Sync + 'static>,
        options: UploadOptions,
    ) -> Pin<Box<dyn Future<Output = Result<ObjectAttrs, Error>> + Send>> {
        Box::pin(async move {
            let imp = self.imp.get().flatten().ok_or_else(closed)?;
            let result = self
                .lifecycle
                .run(imp.upload(data, options))
                .await
                .map_err(|_| closed())??;
            Ok(result)
        })
    }
    fn download(
        self: Arc<Self>,
        options: DownloadOptions,
    ) -> Pin<Box<dyn Future<Output = Result<Download, Error>> + Send>> {
        Box::pin(async move {
            let imp = self.imp.get().flatten().ok_or_else(closed)?;
            let lifecycle = self.lifecycle.clone();
            // Begun in the caller's context: see `ManagedBucket::list_versions`.
            let download = imp.download(options);
            self.lifecycle
                .run(async move {
                    let download = download.await?;
                    Ok(Download {
                        stream: lifecycle.stream(download.stream, Some(Err(closed()))),
                        ..download
                    })
                })
                .await
                .map_err(|_| closed())?
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[derive(Debug)]
    struct PendingObject {
        name: EncoreName,
        _retained: Arc<()>,
        waiting: Arc<tokio::sync::Notify>,
    }
    impl ObjectImpl for PendingObject {
        fn bucket_name(&self) -> &EncoreName {
            &self.name
        }
        fn key(&self) -> &str {
            "key"
        }
        fn public_url(&self) -> Result<String, PublicUrlError> {
            Err(PublicUrlError::NoopBucket)
        }
        fn update_attrs(
            self: Arc<Self>,
            _: UpdateAttrs,
            _: UpdateAttrsOptions,
        ) -> Pin<Box<dyn Future<Output = Result<ObjectAttrs, Error>> + Send>> {
            Box::pin(async { panic!("closed provider must not be called") })
        }
        fn extend_retention(
            self: Arc<Self>,
            _: std::time::SystemTime,
            _: ExtendRetentionOptions,
        ) -> Pin<Box<dyn Future<Output = Result<ObjectAttrs, Error>> + Send>> {
            Box::pin(async { panic!("closed provider must not be called") })
        }
        fn download(
            self: Arc<Self>,
            _: DownloadOptions,
        ) -> Pin<Box<dyn Future<Output = Result<Download, Error>> + Send>> {
            Box::pin(async move {
                let pending = futures::stream::once(async move {
                    self.waiting.notify_one();
                    let _keep_alive = self;
                    std::future::pending::<Result<Bytes, Error>>().await
                });
                Ok(Download {
                    info: DownloadInfo {
                        revision: Revision::from_parts("etag".into(), None),
                        size: 100,
                        content_type: None,
                        last_modified: None,
                    },
                    length: 100,
                    stream: Box::pin(
                        futures::stream::once(async { Ok(Bytes::from_static(b"partial")) })
                            .chain(pending),
                    ),
                })
            })
        }
        fn exists(
            self: Arc<Self>,
            _: ExistsOptions,
        ) -> Pin<Box<dyn Future<Output = Result<bool, Error>> + Send>> {
            Box::pin(async { panic!("closed provider must not be called") })
        }
        fn signed_upload_url(
            self: Arc<Self>,
            _: UploadUrlOptions,
        ) -> Pin<Box<dyn Future<Output = Result<String, Error>> + Send>> {
            Box::pin(async { panic!("closed provider must not be called") })
        }
        fn signed_download_url(
            self: Arc<Self>,
            _: DownloadUrlOptions,
        ) -> Pin<Box<dyn Future<Output = Result<String, Error>> + Send>> {
            Box::pin(async { panic!("closed provider must not be called") })
        }
        fn attrs(
            self: Arc<Self>,
            _: AttrsOptions,
        ) -> Pin<Box<dyn Future<Output = Result<ObjectAttrs, Error>> + Send>> {
            Box::pin(async { panic!("closed provider must not be called") })
        }
        fn delete(
            self: Arc<Self>,
            _: DeleteOptions,
        ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send>> {
            Box::pin(async { panic!("closed provider must not be called") })
        }
        fn upload(
            self: Arc<Self>,
            _: Box<dyn AsyncRead + Unpin + Send + Sync + 'static>,
            _: UploadOptions,
        ) -> Pin<Box<dyn Future<Output = Result<ObjectAttrs, Error>> + Send>> {
            Box::pin(async { panic!("closed provider must not be called") })
        }
    }

    fn object(lifecycle: &Lifecycle) -> (Object, std::sync::Weak<()>, Arc<tokio::sync::Notify>) {
        let retained = Arc::new(());
        let weak = Arc::downgrade(&retained);
        let waiting = Arc::new(tokio::sync::Notify::new());
        let provider: Arc<dyn ObjectImpl> = Arc::new(PendingObject {
            name: "bucket".into(),
            _retained: retained,
            waiting: waiting.clone(),
        });
        let managed: Arc<dyn ObjectImpl> = Arc::new(ManagedObject {
            name: "key".into(),
            bucket: "bucket".into(),
            imp: lifecycle.resource(Some(provider)),
            lifecycle: lifecycle.clone(),
        });
        (
            Object {
                tracer: telemetry::Pipeline::noop().tracer(),
                provider: None,
                imp: managed,
                bucket: Arc::new(noop::Bucket::new("bucket".into())),
            },
            weak,
            waiting,
        )
    }

    #[tokio::test]
    async fn shutdown_drops_unpolled_body_and_rejects_retained_object() {
        let lifecycle = Lifecycle::new();
        let (object, weak, _) = object(&lifecycle);
        let mut download = object.download(DownloadOptions::default()).await.unwrap();
        lifecycle.shutdown().await;
        assert!(weak.upgrade().is_none());
        assert!(download.stream.next().await.unwrap().is_err());
        assert!(object.exists(ExistsOptions::default()).await.is_err());
        assert!(object.download(DownloadOptions::default()).await.is_err());
    }

    #[tokio::test]
    async fn interrupted_buffered_download_cannot_succeed_with_partial_body() {
        let lifecycle = Lifecycle::new();
        let (object, _, waiting) = object(&lifecycle);
        let download = object.download(DownloadOptions::default()).await.unwrap();
        let download = tokio::spawn(download.bytes());
        tokio::time::timeout(Duration::from_secs(1), waiting.notified())
            .await
            .unwrap();
        lifecycle.shutdown().await;
        assert!(
            tokio::time::timeout(Duration::from_secs(1), download)
                .await
                .unwrap()
                .unwrap()
                .is_err()
        );
    }
}
