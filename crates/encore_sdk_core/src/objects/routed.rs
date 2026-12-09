//! A bucket of a service of a test session (see [`crate::test_data`]): what
//! is done on it for a test is done on the test's own instance of the
//! bucket, which the service asks the session for on first use. What is done
//! for no test is done on the session's own bucket.
//!
//! Which test an operation is for is read where the operation begins, from
//! its context, so an object handle made for one request and used for
//! another is each time the object of the request it is used for.
use super::*;
use crate::resolver::ResourceResolver;
use crate::test_data::{PerTest, current_test};

pub(super) struct RoutedBucket {
    /// The session's own: the bucket the service was configured with.
    shared: Arc<dyn BucketImpl>,
    resolver: Arc<dyn ResourceResolver>,
    of_tests: PerTest<Arc<dyn BucketImpl>>,
}

impl Debug for RoutedBucket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("RoutedBucket").field(&self.shared).finish()
    }
}

/// Where a test's instance of a bucket could not be had.
fn unavailable(bucket: &EncoreName, test: &str, err: anyhow::Error) -> Error {
    Error::Other(anyhow::anyhow!(
        "bucket {bucket}: the data of the test {test} is not available: {err:#}"
    ))
}

impl RoutedBucket {
    pub(super) fn wrap(
        shared: Arc<dyn BucketImpl>,
        resolver: Arc<dyn ResourceResolver>,
    ) -> Arc<dyn BucketImpl> {
        Arc::new(Self {
            shared,
            resolver,
            of_tests: PerTest::default(),
        })
    }

    /// `test`'s instance of the bucket, asking the session for it on first
    /// use: it blocks until the session answers.
    fn instance(&self, test: &str) -> Result<Arc<dyn BucketImpl>, Error> {
        self.of_tests.get_or_make(test, || {
            super::manager::bucket_from(self.resolver.as_ref(), self.shared.name(), test, "")
                .map_err(|err| unavailable(self.shared.name(), test, err))
        })
    }

    /// The bucket what the caller begins now is done on: read from the
    /// context here, where the operation begins, and had in the future.
    fn target(
        self: &Arc<Self>,
    ) -> impl Future<Output = Result<Arc<dyn BucketImpl>, Error>> + Send + 'static + use<> {
        let this = self.clone();
        let test = current_test();
        async move {
            let Some(test) = test else {
                return Ok(this.shared.clone());
            };
            if let Some(bucket) = this.of_tests.get(&test) {
                return Ok(bucket);
            }
            // Off the async workers: it blocks until the session answers.
            let asked = test.clone();
            let bucket = this.clone();
            tokio::task::spawn_blocking(move || bucket.instance(&asked))
                .await
                .map_err(|err| unavailable(this.shared.name(), &test, anyhow::anyhow!("{err}")))?
        }
    }
}

impl BucketImpl for RoutedBucket {
    fn name(&self) -> &EncoreName {
        self.shared.name()
    }
    fn provider(&self) -> Option<&'static str> {
        self.shared.provider()
    }
    fn metadata_limit(&self) -> usize {
        self.shared.metadata_limit()
    }
    fn default_storage_class(&self) -> Option<StorageClass> {
        self.shared.default_storage_class()
    }
    fn object(self: Arc<Self>, name: String) -> Arc<dyn ObjectImpl> {
        Arc::new(RoutedObject { name, bucket: self })
    }
    fn list(
        self: Arc<Self>,
        options: ListOptions,
    ) -> Pin<Box<dyn Future<Output = Result<ListStream, Error>> + Send>> {
        let target = self.target();
        Box::pin(async move { target.await?.list(options).await })
    }
    fn list_versions(
        self: Arc<Self>,
        options: ListOptions,
    ) -> Pin<Box<dyn Future<Output = Result<VersionStream, Error>> + Send>> {
        let target = self.target();
        Box::pin(async move { target.await?.list_versions(options).await })
    }
}

struct RoutedObject {
    name: String,
    bucket: Arc<RoutedBucket>,
}

impl Debug for RoutedObject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("RoutedObject").field(&self.name).finish()
    }
}

impl RoutedObject {
    /// The object what the caller begins now is done on.
    fn target(
        &self,
    ) -> impl Future<Output = Result<Arc<dyn ObjectImpl>, Error>> + Send + 'static + use<> {
        let bucket = self.bucket.target();
        let name = self.name.clone();
        async move { Ok(bucket.await?.object(name)) }
    }
}

impl ObjectImpl for RoutedObject {
    fn bucket_name(&self) -> &EncoreName {
        self.bucket.shared.name()
    }
    fn key(&self) -> &str {
        &self.name
    }
    fn public_url(&self) -> Result<String, PublicUrlError> {
        let bucket = match current_test() {
            // A URL is asked for where nothing can wait: the session is
            // asked here, if the test's instance is not had yet.
            Some(test) => self
                .bucket
                .instance(&test)
                .map_err(|_| PublicUrlError::NoopBucket)?,
            None => self.bucket.shared.clone(),
        };
        bucket.object(self.name.clone()).public_url()
    }
    fn exists(
        self: Arc<Self>,
        options: ExistsOptions,
    ) -> Pin<Box<dyn Future<Output = Result<bool, Error>> + Send>> {
        let target = self.target();
        Box::pin(async move { target.await?.exists(options).await })
    }
    fn upload(
        self: Arc<Self>,
        data: Box<dyn AsyncRead + Unpin + Send + Sync + 'static>,
        options: UploadOptions,
    ) -> Pin<Box<dyn Future<Output = Result<ObjectAttrs, Error>> + Send>> {
        let target = self.target();
        Box::pin(async move { target.await?.upload(data, options).await })
    }
    fn update_attrs(
        self: Arc<Self>,
        attrs: UpdateAttrs,
        options: UpdateAttrsOptions,
    ) -> Pin<Box<dyn Future<Output = Result<ObjectAttrs, Error>> + Send>> {
        let target = self.target();
        Box::pin(async move { target.await?.update_attrs(attrs, options).await })
    }
    fn extend_retention(
        self: Arc<Self>,
        until: SystemTime,
        options: ExtendRetentionOptions,
    ) -> Pin<Box<dyn Future<Output = Result<ObjectAttrs, Error>> + Send>> {
        let target = self.target();
        Box::pin(async move { target.await?.extend_retention(until, options).await })
    }
    fn signed_upload_url(
        self: Arc<Self>,
        options: UploadUrlOptions,
    ) -> Pin<Box<dyn Future<Output = Result<String, Error>> + Send>> {
        let target = self.target();
        Box::pin(async move { target.await?.signed_upload_url(options).await })
    }
    fn signed_download_url(
        self: Arc<Self>,
        options: DownloadUrlOptions,
    ) -> Pin<Box<dyn Future<Output = Result<String, Error>> + Send>> {
        let target = self.target();
        Box::pin(async move { target.await?.signed_download_url(options).await })
    }
    fn download(
        self: Arc<Self>,
        options: DownloadOptions,
    ) -> Pin<Box<dyn Future<Output = Result<Download, Error>> + Send>> {
        let target = self.target();
        Box::pin(async move { target.await?.download(options).await })
    }
    fn attrs(
        self: Arc<Self>,
        options: AttrsOptions,
    ) -> Pin<Box<dyn Future<Output = Result<ObjectAttrs, Error>> + Send>> {
        let target = self.target();
        Box::pin(async move { target.await?.attrs(options).await })
    }
    fn delete(
        self: Arc<Self>,
        options: DeleteOptions,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send>> {
        let target = self.target();
        Box::pin(async move { target.await?.delete(options).await })
    }
}
