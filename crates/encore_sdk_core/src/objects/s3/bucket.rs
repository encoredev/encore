use async_stream::{stream, try_stream};
use aws_sdk_s3 as s3;
use aws_sdk_s3::error::{ProvideErrorMetadata, SdkError};
use aws_sdk_s3::presigning::PresigningConfig;
use aws_smithy_types::byte_stream::ByteStream;
use base64::Engine;
use bytes::{Bytes, BytesMut};
use futures::TryStreamExt;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::SystemTime;
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::encore::runtime::v1 as pb;
use crate::objects::{
    self, AttrsOptions, DeleteOptions, DownloadOptions, DownloadUrlOptions, Error, ExistsOptions,
    ExtendRetentionOptions, ListEntry, ListOptions, ObjectAttrs, ObjectVersion, PublicUrlError,
    StorageClass, UpdateAttrs, UpdateAttrsOptions, UploadPreconditions, UploadUrlOptions,
};
use crate::{CloudName, EncoreName};

use super::LazyS3Client;

const CHUNK_SIZE: usize = 8_388_608; // 8 Mebibytes, min is 5 (5_242_880);

// Bound payload memory and propagate provider backpressure to the source.
const MAX_IN_FLIGHT_PARTS: usize = 4;

// An interrupted multipart upload must release its server-side parts as well
// as the local request. The best-effort abort also covers future cancellation.
struct MultipartAbort {
    runtime: tokio::runtime::Handle,
    request:
        Option<s3::operation::abort_multipart_upload::builders::AbortMultipartUploadFluentBuilder>,
}

impl Drop for MultipartAbort {
    fn drop(&mut self) {
        if let Some(request) = self.request.take() {
            self.runtime.spawn(async move {
                let _ = request.send().await;
            });
        }
    }
}

#[derive(Debug)]
pub struct Bucket {
    client: Arc<LazyS3Client>,
    encore_name: EncoreName,
    cloud_name: CloudName,
    public_base_url: Option<String>,
    key_prefix: Option<String>,
    /// `Some(false)` for a bucket declared unversioned.
    versioned: Option<bool>,
    default_storage_class: Option<StorageClass>,
}

impl Bucket {
    pub(super) fn new(client: Arc<LazyS3Client>, cfg: &pb::Bucket) -> Self {
        Self {
            client,
            encore_name: cfg.encore_name.clone().into(),
            cloud_name: cfg.cloud_name.clone().into(),
            public_base_url: cfg.public_base_url.clone(),
            key_prefix: cfg.key_prefix.clone(),
            versioned: cfg.versioned,
            default_storage_class: StorageClass::from_config(cfg.default_storage_class),
        }
    }

    /// Computes the object name, including the key prefix if present.
    fn obj_name<'a>(&'_ self, name: Cow<'a, str>) -> Cow<'a, str> {
        match &self.key_prefix {
            Some(prefix) => {
                let mut key = prefix.to_owned();
                key.push_str(&name);
                Cow::Owned(key)
            }
            None => name,
        }
    }

    /// Returns the name with the key prefix stripped, if present.
    fn strip_prefix<'a>(&'_ self, name: Cow<'a, str>) -> Cow<'a, str> {
        match &self.key_prefix {
            Some(prefix) => name
                .as_ref()
                .strip_prefix(prefix)
                .map(|s| Cow::Owned(s.to_string()))
                .unwrap_or(name),
            None => name,
        }
    }

    fn is_r2(&self) -> bool {
        self.client.is_r2
    }

    fn is_auto(&self) -> bool {
        self.default_storage_class == Some(StorageClass::Auto)
    }

    /// The provider class to write an object with: `class`, or the bucket's
    /// default when `None`. `None` leaves it to the provider (`STANDARD`).
    fn class_for(&self, class: Option<StorageClass>) -> Option<s3::types::StorageClass> {
        let class = if self.is_auto() {
            Some(StorageClass::Auto)
        } else {
            class.or(self.default_storage_class)
        };
        class.map(|c| provider_class(c, self.is_r2()))
    }

    /// The class an object stored as `class` reads back as.
    fn class_from_provider(&self, class: Option<&s3::types::StorageClass>) -> Option<StorageClass> {
        if self.is_auto() {
            return Some(StorageClass::Auto);
        }
        use s3::types::StorageClass as S;
        match class {
            None | Some(S::Standard) => Some(StorageClass::Standard),
            Some(S::StandardIa) => Some(StorageClass::Infrequent),
            Some(S::GlacierIr) => Some(StorageClass::Cold),
            Some(S::IntelligentTiering) => Some(StorageClass::Auto),
            Some(_) => None,
        }
    }

    /// Refuses what R2 can't do.
    fn require_not_r2(&self, what: &str) -> Result<(), Error> {
        if self.is_r2() {
            return Err(Error::invalid(format!("R2 doesn't support {what}")));
        }
        Ok(())
    }

    /// An object's attributes from its `HeadObject` response.
    fn attrs_from_head(
        &self,
        name: String,
        head: s3::operation::head_object::HeadObjectOutput,
    ) -> ObjectAttrs {
        ObjectAttrs {
            name,
            version: head.version_id,
            size: head.content_length.unwrap_or_default().max(0) as u64,
            content_type: head.content_type,
            etag: parse_etag(head.e_tag),
            cache_control: head.cache_control,
            content_disposition: head.content_disposition,
            metadata: head.metadata.unwrap_or_default().into_iter().collect(),
            last_modified: head.last_modified.and_then(to_system_time),
            storage_class: self.class_from_provider(head.storage_class.as_ref()),
            retain_until: head.object_lock_retain_until_date.and_then(to_system_time),
        }
    }

    async fn head(
        &self,
        client: &s3::Client,
        key: &str,
        version: Option<String>,
    ) -> Result<s3::operation::head_object::HeadObjectOutput, Error> {
        client
            .head_object()
            .bucket(&self.cloud_name)
            .key(key)
            .set_version_id(version)
            .send()
            .await
            .map_err(|err| match err {
                SdkError::ServiceError(err) if err.err().is_not_found() => Error::NotFound,
                err => map_sdk_err(err),
            })
    }

    fn list_prefix(&self, options: &ListOptions) -> Option<String> {
        let mut prefix = self.key_prefix.clone();
        if let Some(p) = &options.prefix {
            prefix = Some(prefix.unwrap_or_default() + p);
        }
        prefix
    }

    /// Lists objects as latest versions: what an unversioned bucket has.
    fn list_as_versions(
        self: Arc<Self>,
        client: Arc<s3::Client>,
        options: ListOptions,
    ) -> objects::VersionStream {
        Box::new(try_stream! {
            let mut stream = client
                .list_objects_v2()
                .bucket(&self.cloud_name)
                .set_prefix(self.list_prefix(&options))
                .into_paginator()
                .page_size(options.limit.unwrap_or(1000).min(1000) as i32)
                .send();
            let mut total_seen = 0;
            'PageLoop:
            while let Some(resp) = stream.try_next().await.map_err(map_sdk_err)? {
                for obj in resp.contents.unwrap_or_default() {
                    total_seen += 1;
                    if options.limit.is_some_and(|limit| total_seen > limit) {
                        break 'PageLoop;
                    }
                    yield ObjectVersion {
                        name: self.strip_prefix(Cow::Owned(obj.key.unwrap_or_default())).into_owned(),
                        version: None,
                        size: obj.size.unwrap_or_default().max(0) as u64,
                        etag: parse_etag(obj.e_tag),
                        latest: true,
                        last_modified: obj.last_modified.and_then(to_system_time),
                    };
                }
            }
        })
    }
}

/// The provider class for `class`; R2 has no cold class and no automatic
/// tiering, and gets the next class towards more frequent access.
fn provider_class(class: StorageClass, r2: bool) -> s3::types::StorageClass {
    use s3::types::StorageClass as S;
    match (class, r2) {
        (StorageClass::Standard, _) => S::Standard,
        (StorageClass::Infrequent, _) => S::StandardIa,
        (StorageClass::Cold, false) => S::GlacierIr,
        (StorageClass::Cold, true) => S::StandardIa,
        (StorageClass::Auto, false) => S::IntelligentTiering,
        (StorageClass::Auto, true) => S::Standard,
    }
}

fn to_system_time(t: aws_smithy_types::DateTime) -> Option<SystemTime> {
    SystemTime::try_from(t).ok()
}

/// The `If-None-Match` and `If-Match` values a precondition sets.
fn write_preconditions(pre: Option<&UploadPreconditions>) -> (Option<String>, Option<String>) {
    match pre {
        Some(pre) if pre.not_exists == Some(true) => (Some("*".to_string()), None),
        Some(pre) => (None, pre.if_match.as_ref().map(|r| quote_etag(&r.etag))),
        None => (None, None),
    }
}

/// An ETag as S3 compares it, in quotes.
fn quote_etag(etag: &str) -> String {
    if etag.starts_with('"') {
        etag.to_string()
    } else {
        format!("\"{etag}\"")
    }
}

/// The `x-amz-copy-source` of an object version.
fn copy_source_header(bucket: &str, key: &str, version: Option<&str>) -> String {
    let key = urlencoding::encode(key);
    match version {
        Some(v) => format!("{bucket}/{key}?versionId={}", urlencoding::encode(v)),
        None => format!("{bucket}/{key}"),
    }
}

/// The core's error for a failed S3 request.
fn map_sdk_err<E>(err: SdkError<E>) -> Error
where
    E: ProvideErrorMetadata + std::error::Error + Send + Sync + 'static,
{
    let status = err.raw_response().map(|r| r.status().as_u16());
    let (code, message) = match &err {
        SdkError::ServiceError(e) => (
            e.err().code().map(str::to_string),
            e.err().message().map(str::to_string),
        ),
        _ => (None, None),
    };
    classify(status, code.as_deref(), message.as_deref())
        .unwrap_or_else(|| Error::Other(anyhow::anyhow!("{}", aws_error_text(&err))))
}

fn aws_error_text<E: std::error::Error + 'static>(err: &SdkError<E>) -> String {
    let mut text = err.to_string();
    let mut source = std::error::Error::source(err);
    while let Some(s) = source {
        text.push_str(": ");
        text.push_str(&s.to_string());
        source = s.source();
    }
    text
}

/// Classifies an S3 error by its status, code and message; `None` for one
/// the core has no kind for.
fn classify(status: Option<u16>, code: Option<&str>, message: Option<&str>) -> Option<Error> {
    let message_lc = message.unwrap_or_default().to_ascii_lowercase();
    let retained = code == Some("ObjectLockedByBucketPolicy")
        || message_lc.contains("object lock")
        || message_lc.contains("retention");
    match (status, code) {
        (_, Some("NoSuchKey" | "NotFound" | "NoSuchVersion")) | (Some(404), _) => {
            Some(Error::NotFound)
        }
        (_, Some("PreconditionFailed")) | (Some(412), _) => Some(Error::PreconditionFailed),
        (Some(409 | 403), _) if retained => Some(Error::Retained),
        (Some(400), _) => Some(Error::invalid(
            message.or(code).unwrap_or("invalid request").to_string(),
        )),
        _ => None,
    }
}

impl objects::BucketImpl for Bucket {
    fn name(&self) -> &EncoreName {
        &self.encore_name
    }

    fn provider(&self) -> Option<&'static str> {
        Some(crate::telemetry::semconv::value::encore_bucket_provider::S3)
    }

    fn metadata_limit(&self) -> usize {
        objects::validate::S3_METADATA_LIMIT
    }

    fn default_storage_class(&self) -> Option<StorageClass> {
        self.default_storage_class
    }

    fn object(self: Arc<Self>, name: String) -> Arc<dyn objects::ObjectImpl> {
        Arc::new(Object {
            bkt: self.clone(),
            name,
        })
    }

    fn list(
        self: Arc<Self>,
        options: ListOptions,
    ) -> Pin<Box<dyn Future<Output = Result<objects::ListStream, objects::Error>> + Send + 'static>>
    {
        Box::pin(async move {
            let mut total_seen = 0;
            let client = self.client.get().await.clone();
            let s: objects::ListStream = Box::new(try_stream! {
                let req = client.list_objects_v2()
                    .bucket(&self.cloud_name)
                    .set_prefix(self.list_prefix(&options))
                    .set_delimiter(options.delimiter.clone());

                let page_size = if let Some(limit) = options.limit {
                    limit.min(1000) as i32
                } else {
                    1000
                };

                let mut stream = req.into_paginator()
                    .page_size(page_size)
                    .send();

                'PageLoop:
                while let Some(resp) = stream.try_next().await.map_err(map_sdk_err)? {
                    // Each page's objects and prefixes are sorted, and pages
                    // split in key order, so merging each page keeps the
                    // whole listing sorted.
                    let mut entries: Vec<ListEntry> = resp
                        .contents
                        .unwrap_or_default()
                        .into_iter()
                        .map(|obj| ListEntry {
                            name: self.strip_prefix(Cow::Owned(obj.key.unwrap_or_default())).into_owned(),
                            size: obj.size.unwrap_or_default() as u64,
                            etag: parse_etag(obj.e_tag),
                            last_modified: obj.last_modified.and_then(to_system_time),
                            is_prefix: false,
                        })
                        .chain(resp.common_prefixes.unwrap_or_default().into_iter().filter_map(|p| {
                            p.prefix.map(|p| ListEntry::prefix(self.strip_prefix(Cow::Owned(p)).into_owned()))
                        }))
                        .collect();
                    entries.sort_by(|a, b| a.name.cmp(&b.name));

                    for entry in entries {
                        total_seen += 1;
                        if options.limit.is_some_and(|limit| total_seen > limit) {
                            // We've reached the limit, stop the stream.
                            break 'PageLoop;
                        }
                        yield entry;
                    }
                }
            });

            Ok(s)
        })
    }

    fn list_versions(
        self: Arc<Self>,
        options: ListOptions,
    ) -> Pin<Box<dyn Future<Output = Result<objects::VersionStream, Error>> + Send + 'static>> {
        Box::pin(async move {
            let client = self.client.get().await.clone();
            // R2 has no versions, and lists none.
            if self.versioned == Some(false) || self.is_r2() {
                return Ok(self.list_as_versions(client, options));
            }

            let s: objects::VersionStream = Box::new(try_stream! {
                let mut key_marker: Option<String> = None;
                let mut version_marker: Option<String> = None;
                let mut total_seen = 0;
                'PageLoop:
                loop {
                    let resp = client
                        .list_object_versions()
                        .bucket(&self.cloud_name)
                        .set_prefix(self.list_prefix(&options))
                        .set_key_marker(key_marker.take())
                        .set_version_id_marker(version_marker.take())
                        .max_keys(1000)
                        .send()
                        .await
                        .map_err(map_sdk_err)?;

                    // S3 lists by key, newest first; delete markers come
                    // separately and are left out.
                    for v in resp.versions.unwrap_or_default() {
                        total_seen += 1;
                        if options.limit.is_some_and(|limit| total_seen > limit) {
                            break 'PageLoop;
                        }
                        yield ObjectVersion {
                            name: self.strip_prefix(Cow::Owned(v.key.unwrap_or_default())).into_owned(),
                            version: v.version_id,
                            size: v.size.unwrap_or_default().max(0) as u64,
                            etag: parse_etag(v.e_tag),
                            latest: v.is_latest.unwrap_or_default(),
                            last_modified: v.last_modified.and_then(to_system_time),
                        };
                    }

                    if resp.is_truncated != Some(true) {
                        break;
                    }
                    // The version marker must never be sent without the key marker.
                    key_marker = resp.next_key_marker;
                    version_marker = resp.next_version_id_marker.filter(|_| key_marker.is_some());
                    if key_marker.is_none() {
                        break;
                    }
                }
            });
            Ok(s)
        })
    }
}

#[derive(Debug)]
struct Object {
    bkt: Arc<Bucket>,
    name: String,
}

impl Object {
    fn cloud_key(&self) -> String {
        self.bkt.obj_name(Cow::Borrowed(&self.name)).into_owned()
    }

    /// This object's attributes after a write: read back, as the write's
    /// response doesn't carry them all.
    async fn written_attrs(
        &self,
        client: &s3::Client,
        version: Option<String>,
    ) -> Result<ObjectAttrs, Error> {
        let head = self.bkt.head(client, &self.cloud_key(), version).await?;
        Ok(self.bkt.attrs_from_head(self.name.clone(), head))
    }
}

fn metadata_map(metadata: &BTreeMap<String, String>) -> Option<HashMap<String, String>> {
    if metadata.is_empty() {
        None
    } else {
        Some(metadata.clone().into_iter().collect())
    }
}

impl objects::ObjectImpl for Object {
    fn bucket_name(&self) -> &EncoreName {
        &self.bkt.encore_name
    }

    fn key(&self) -> &str {
        &self.name
    }

    fn attrs(
        self: Arc<Self>,
        options: AttrsOptions,
    ) -> Pin<Box<dyn Future<Output = Result<ObjectAttrs, Error>> + Send>> {
        Box::pin(async move {
            let client = self.bkt.client.get().await.clone();
            self.written_attrs(&client, options.version).await
        })
    }

    fn signed_upload_url(
        self: Arc<Self>,
        options: UploadUrlOptions,
    ) -> Pin<Box<dyn Future<Output = Result<String, Error>> + Send>> {
        Box::pin(async move {
            let client = self.bkt.client.get().await.clone();
            let obj_name = self.bkt.obj_name(Cow::Borrowed(&self.name));

            let res = client
                .put_object()
                .bucket(&self.bkt.cloud_name)
                .key(obj_name)
                .presigned(
                    PresigningConfig::expires_in(options.ttl)
                        .map_err(|e| Error::Other(e.into()))?,
                )
                .await;
            match res {
                Ok(req) => Ok(String::from(req.uri())),
                Err(err) => Err(Error::Other(err.into())),
            }
        })
    }

    fn signed_download_url(
        self: Arc<Self>,
        options: DownloadUrlOptions,
    ) -> Pin<Box<dyn Future<Output = Result<String, Error>> + Send>> {
        Box::pin(async move {
            let client = self.bkt.client.get().await.clone();
            let obj_name = self.bkt.obj_name(Cow::Borrowed(&self.name));

            let res = client
                .get_object()
                .bucket(&self.bkt.cloud_name)
                .key(obj_name)
                .presigned(
                    PresigningConfig::expires_in(options.ttl)
                        .map_err(|e| Error::Other(e.into()))?,
                )
                .await;
            match res {
                Ok(req) => Ok(String::from(req.uri())),
                Err(err) => Err(Error::Other(err.into())),
            }
        })
    }

    fn exists(
        self: Arc<Self>,
        options: ExistsOptions,
    ) -> Pin<Box<dyn Future<Output = Result<bool, Error>> + Send>> {
        Box::pin(async move {
            let client = self.bkt.client.get().await.clone();
            match self
                .bkt
                .head(&client, &self.cloud_key(), options.version)
                .await
            {
                Ok(_) => Ok(true),
                Err(Error::NotFound) => Ok(false),
                Err(err) => Err(err),
            }
        })
    }

    fn upload(
        self: Arc<Self>,
        mut data: Box<dyn AsyncRead + Unpin + Send + Sync + 'static>,
        options: objects::UploadOptions,
    ) -> Pin<Box<dyn Future<Output = Result<ObjectAttrs, Error>> + Send>> {
        Box::pin(async move {
            if options.retain_until.is_some() {
                self.bkt.require_not_r2("object retention")?;
            }
            let client = self.bkt.client.get().await.clone();
            let cloud_name = self.bkt.obj_name(Cow::Borrowed(&self.name));
            let class = self.bkt.class_for(options.storage_class);
            let retain_until = options.retain_until.map(aws_smithy_types::DateTime::from);
            let lock_mode = retain_until.map(|_| s3::types::ObjectLockMode::Governance);
            let (if_none_match, if_match) = write_preconditions(options.preconditions.as_ref());
            let first_chunk = read_chunk_async(&mut data).await.map_err(|e| {
                Error::Other(anyhow::anyhow!("unable to read from data source: {}", e))
            })?;

            let mut attrs = match first_chunk {
                Chunk::Complete(chunk) => {
                    // The file is small; do a regular upload.
                    let chunk = chunk.freeze();
                    let total_size = chunk.len();
                    let content_md5 = base64::engine::general_purpose::STANDARD
                        .encode(md5::compute(&chunk).as_ref());

                    let req = client
                        .put_object()
                        .bucket(&self.bkt.cloud_name)
                        .key(cloud_name)
                        .content_length(total_size as i64)
                        .content_md5(content_md5)
                        .set_content_type(options.content_type.clone())
                        .set_cache_control(options.cache_control.clone())
                        .set_content_disposition(options.content_disposition.clone())
                        .set_metadata(metadata_map(&options.metadata))
                        .set_storage_class(class.clone())
                        .set_object_lock_mode(lock_mode.clone())
                        .set_object_lock_retain_until_date(retain_until)
                        .set_if_none_match(if_none_match)
                        .set_if_match(if_match)
                        .body(ByteStream::from(chunk));

                    let resp = req.send().await.map_err(map_upload_err)?;
                    ObjectAttrs {
                        name: self.name.clone(),
                        version: resp.version_id,
                        size: total_size as u64,
                        content_type: options.content_type.clone(),
                        etag: parse_etag(resp.e_tag),
                        cache_control: None,
                        content_disposition: None,
                        metadata: BTreeMap::new(),
                        last_modified: None,
                        storage_class: None,
                        retain_until: None,
                    }
                }

                Chunk::Part(chunk) => {
                    // Large file; do a multipart upload.
                    let upload = client
                        .create_multipart_upload()
                        .bucket(&self.bkt.cloud_name)
                        .key(cloud_name.to_string())
                        .set_content_type(options.content_type.clone())
                        .set_cache_control(options.cache_control.clone())
                        .set_content_disposition(options.content_disposition.clone())
                        .set_metadata(metadata_map(&options.metadata))
                        .set_storage_class(class.clone())
                        .set_object_lock_mode(lock_mode)
                        .set_object_lock_retain_until_date(retain_until)
                        .send()
                        .await
                        .map_err(|err| {
                            Error::Other(anyhow::anyhow!(
                                "unable to begin streaming upload: {}",
                                err
                            ))
                        })?;

                    let Some(upload_id) = upload.upload_id else {
                        return Err(Error::Other(anyhow::anyhow!(
                            "missing upload_id in streaming_upload"
                        )));
                    };

                    let mut abort = MultipartAbort {
                        runtime: tokio::runtime::Handle::current(),
                        request: Some(
                            client
                                .abort_multipart_upload()
                                .bucket(&self.bkt.cloud_name)
                                .key(cloud_name.as_ref())
                                .upload_id(&upload_id),
                        ),
                    };

                    let res = upload_multipart_chunks(
                        &client,
                        &mut data,
                        chunk.freeze(),
                        &upload_id,
                        &self.bkt.cloud_name,
                        &cloud_name,
                        &options,
                    )
                    .await;

                    match res {
                        UploadMultipartResult::CompleteSuccess { total_size, output } => {
                            abort.request.take();
                            ObjectAttrs {
                                name: self.name.clone(),
                                version: output.version_id,
                                size: total_size,
                                content_type: options.content_type.clone(),
                                etag: parse_etag(output.e_tag),
                                cache_control: None,
                                content_disposition: None,
                                metadata: BTreeMap::new(),
                                last_modified: None,
                                storage_class: None,
                                retain_until: None,
                            }
                        }
                        UploadMultipartResult::UploadError(err) => {
                            return Err(Error::Other(err.into()));
                        }
                        UploadMultipartResult::CompleteError(err) => {
                            return Err(map_upload_err(err));
                        }
                        UploadMultipartResult::ReadContents(err) => {
                            return Err(Error::Other(anyhow::anyhow!(
                                "unable to read from data source: {}",
                                err
                            )));
                        }
                    }
                }
            };

            // What was written, without another request.
            attrs.cache_control = options.cache_control;
            attrs.content_disposition = options.content_disposition;
            attrs.metadata = options.metadata;
            attrs.storage_class = self
                .bkt
                .class_from_provider(Some(&class.unwrap_or(s3::types::StorageClass::Standard)));
            attrs.retain_until = options.retain_until;
            attrs.last_modified = Some(SystemTime::now());
            Ok(attrs)
        })
    }

    fn update_attrs(
        self: Arc<Self>,
        attrs: UpdateAttrs,
        options: UpdateAttrsOptions,
    ) -> Pin<Box<dyn Future<Output = Result<ObjectAttrs, Error>> + Send>> {
        Box::pin(async move {
            let client = self.bkt.client.get().await.clone();
            let key = self.cloud_key();
            let current = self
                .bkt
                .head(&client, &key, options.version.clone())
                .await?;

            // S3 can't change metadata in place: copy the object onto itself
            // with the new attributes, guarded by the ETag just read. In a
            // versioned bucket that makes a new version.
            let etag = match &options.if_match {
                Some(rev) => quote_etag(&rev.etag),
                None => current
                    .e_tag
                    .clone()
                    .ok_or_else(|| Error::Other(anyhow::anyhow!("object has no ETag")))?,
            };
            let merge = |new: Option<String>, old: Option<String>| match new {
                Some(v) if v.is_empty() => None,
                Some(v) => Some(v),
                None => old,
            };
            let metadata = match attrs.metadata {
                Some(m) => m,
                None => current
                    .metadata
                    .clone()
                    .unwrap_or_default()
                    .into_iter()
                    .collect(),
            };
            let resp = client
                .copy_object()
                .bucket(&self.bkt.cloud_name)
                .key(&key)
                .copy_source(copy_source_header(
                    &self.bkt.cloud_name,
                    &key,
                    current
                        .version_id
                        .as_deref()
                        .filter(|_| options.version.is_some()),
                ))
                .copy_source_if_match(etag)
                .metadata_directive(s3::types::MetadataDirective::Replace)
                .set_content_type(merge(attrs.content_type, current.content_type.clone()))
                .set_cache_control(merge(attrs.cache_control, current.cache_control.clone()))
                .set_content_disposition(merge(
                    attrs.content_disposition,
                    current.content_disposition.clone(),
                ))
                .set_metadata(metadata_map(&metadata))
                // A replacing copy otherwise resets the class to STANDARD.
                .set_storage_class(current.storage_class.clone())
                // The new version carries the object's own retention and legal
                // hold, or it could be deleted at once while the protected
                // version stays underneath.
                .set_object_lock_mode(current.object_lock_mode.clone())
                .set_object_lock_retain_until_date(current.object_lock_retain_until_date)
                .set_object_lock_legal_hold_status(current.object_lock_legal_hold_status.clone())
                .send()
                .await
                .map_err(map_sdk_err)?;
            self.written_attrs(&client, resp.version_id).await
        })
    }

    fn extend_retention(
        self: Arc<Self>,
        until: SystemTime,
        options: ExtendRetentionOptions,
    ) -> Pin<Box<dyn Future<Output = Result<ObjectAttrs, Error>> + Send>> {
        Box::pin(async move {
            self.bkt.require_not_r2("object retention")?;
            let client = self.bkt.client.get().await.clone();
            client
                .put_object_retention()
                .bucket(&self.bkt.cloud_name)
                .key(self.cloud_key())
                .set_version_id(options.version.clone())
                .retention(
                    s3::types::ObjectLockRetention::builder()
                        .mode(s3::types::ObjectLockRetentionMode::Governance)
                        .retain_until_date(aws_smithy_types::DateTime::from(until))
                        .build(),
                )
                .send()
                .await
                .map_err(map_sdk_err)?;
            self.written_attrs(&client, options.version).await
        })
    }

    fn download(
        self: Arc<Self>,
        options: DownloadOptions,
    ) -> Pin<Box<dyn Future<Output = Result<objects::Download, objects::Error>> + Send>> {
        Box::pin(async move {
            let client = self.bkt.client.get().await.clone();
            let cloud_name = self.bkt.obj_name(Cow::Borrowed(&self.name));
            let res = client
                .get_object()
                .bucket(&self.bkt.cloud_name)
                .key(cloud_name.into_owned())
                .set_version_id(options.version)
                .set_range(options.range.as_ref().map(objects::ByteRange::header_value))
                .send()
                .await;

            match res {
                Ok(mut resp) => {
                    let content_length = resp.content_length.and_then(|n| u64::try_from(n).ok());
                    let (size, length) =
                        objects::download_sizes(resp.content_range.as_deref(), content_length)
                            .ok_or_else(|| {
                                objects::Error::Internal(anyhow::anyhow!(
                                    "the download's response has no object size"
                                ))
                            })?;
                    let info = objects::DownloadInfo {
                        revision: objects::Revision::from_parts(
                            parse_etag(resp.e_tag.take()),
                            resp.version_id.take(),
                        ),
                        size,
                        content_type: resp.content_type.take(),
                        last_modified: resp.last_modified.and_then(to_system_time),
                    };
                    let result = stream! {
                        while let Some(chunk) = resp.body.next().await {
                            yield chunk.map_err(|e| objects::Error::Other(e.into()));
                        }
                    };
                    Ok(objects::Download {
                        info,
                        length,
                        stream: Box::pin(result),
                    })
                }
                Err(SdkError::ServiceError(err)) if err.err().is_no_such_key() => {
                    Err(objects::Error::NotFound)
                }
                // 416 Range Not Satisfiable: the requested range lies outside
                // the object.
                Err(SdkError::ServiceError(err)) if err.raw().status().as_u16() == 416 => Err(
                    objects::Error::invalid("the byte range lies outside the object"),
                ),
                Err(err) => Err(objects::Error::Other(err.into())),
            }
        })
    }

    fn delete(
        self: Arc<Self>,
        options: DeleteOptions,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send>> {
        Box::pin(async move {
            if options.if_match.is_some() {
                // R2 would ignore the precondition and delete regardless.
                self.bkt.require_not_r2("conditional deletes")?;
            }
            let client = self.bkt.client.get().await.clone();
            let cloud_name = self.bkt.obj_name(Cow::Borrowed(&self.name));
            let res = client
                .delete_object()
                .bucket(&self.bkt.cloud_name)
                .key(cloud_name.into_owned())
                .set_version_id(options.version)
                .set_if_match(options.if_match.map(|r| quote_etag(&r.etag)))
                .send()
                .await;
            match res {
                Ok(_) => Ok(()),
                Err(err) => Err(map_sdk_err(err)),
            }
        })
    }

    fn public_url(&self) -> Result<String, PublicUrlError> {
        let Some(base_url) = self.bkt.public_base_url.clone() else {
            return Err(PublicUrlError::PrivateBucket);
        };

        let url = objects::public_url(base_url, &self.name);
        Ok(url)
    }
}

enum Chunk {
    Part(BytesMut),
    Complete(BytesMut),
}

impl Chunk {
    fn into_bytes(self) -> BytesMut {
        match self {
            Chunk::Part(buf) => buf,
            Chunk::Complete(buf) => buf,
        }
    }
}

async fn read_chunk_async<R: AsyncRead + Unpin + ?Sized>(reader: &mut R) -> std::io::Result<Chunk> {
    // Use an initial capacity of 10KiB.
    let mut buf = BytesMut::with_capacity(10 * 1024);
    while buf.len() < CHUNK_SIZE {
        // If the buf has no available capacity, we need to allocate more.
        if buf.len() == buf.capacity() {
            buf.reserve(buf.capacity().min(CHUNK_SIZE - buf.len()));
        }

        // BytesMut may have spare capacity beyond the part boundary. Limit the
        // reader too, so an eager source cannot make oversized parts.
        let n = reader
            .take((CHUNK_SIZE - buf.len()) as u64)
            .read_buf(&mut buf)
            .await?;
        if n == 0 {
            // We've reached the end of the stream.
            // This is guaranteed to be the case since in the case
            // where the buffer was full we reserved
            // additional capacity in the buffer before reading.
            return Ok(Chunk::Complete(buf));
        }
    }

    Ok(Chunk::Part(buf))
}

#[allow(clippy::large_enum_variant)]
enum UploadMultipartResult {
    CompleteSuccess {
        total_size: u64,
        output: s3::operation::complete_multipart_upload::CompleteMultipartUploadOutput,
    },
    CompleteError(
        s3::error::SdkError<s3::operation::complete_multipart_upload::CompleteMultipartUploadError>,
    ),
    UploadError(s3::error::SdkError<s3::operation::upload_part::UploadPartError>),
    ReadContents(std::io::Error),
}

async fn upload_multipart_chunks<R: AsyncRead + Unpin + ?Sized>(
    client: &s3::Client,
    reader: &mut R,
    first_chunk: Bytes,
    upload_id: &str,
    bucket: &CloudName,
    key: &str,
    options: &objects::UploadOptions,
) -> UploadMultipartResult {
    let mut part_number = 0;
    let mut total_size = 0;
    let completed_parts = {
        let chunks = try_stream! {
            yield first_chunk;
            loop {
                let chunk = read_chunk_async(reader)
                    .await
                    .map_err(UploadMultipartResult::ReadContents)?;
                let complete = matches!(chunk, Chunk::Complete(_));
                let bytes = chunk.into_bytes();
                if !bytes.is_empty() {
                    yield bytes.freeze();
                }
                if complete {
                    break;
                }
            }
        };
        let uploads = chunks.map_ok(|chunk| {
            part_number += 1;
            let number = part_number;
            total_size += chunk.len() as u64;
            async move {
                let content_md5 =
                    base64::engine::general_purpose::STANDARD.encode(md5::compute(&chunk).as_ref());
                let output = client
                    .upload_part()
                    .bucket(bucket)
                    .key(key)
                    .upload_id(upload_id)
                    .part_number(number)
                    .content_length(chunk.len() as i64)
                    .content_md5(content_md5)
                    .body(ByteStream::from(chunk))
                    .send()
                    .await
                    .map_err(UploadMultipartResult::UploadError)?;
                Ok(s3::types::CompletedPart::builder()
                    .part_number(number)
                    .set_e_tag(output.e_tag)
                    .build())
            }
        });
        // Poll sends while reading, retain at most this many part payloads,
        // and return completed metadata in part-number order. On any error,
        // dropping the window cancels pending sends; the caller's abort guard
        // releases the multipart upload.
        match uploads
            .try_buffered(MAX_IN_FLIGHT_PARTS)
            .try_collect::<Vec<_>>()
            .await
        {
            Ok(parts) => parts,
            Err(err) => return err,
        }
    };

    let multipart_upload = s3::types::CompletedMultipartUpload::builder()
        .set_parts(Some(completed_parts))
        .build();

    let mut req = client
        .complete_multipart_upload()
        .bucket(bucket)
        .key(key)
        .upload_id(upload_id)
        .multipart_upload(multipart_upload);

    let (if_none_match, if_match) = write_preconditions(options.preconditions.as_ref());
    req = req.set_if_none_match(if_none_match).set_if_match(if_match);

    let resp = req.send().await;
    match resp {
        Ok(output) => UploadMultipartResult::CompleteSuccess { total_size, output },
        Err(err) => UploadMultipartResult::CompleteError(err),
    }
}

fn parse_etag(s: Option<String>) -> String {
    match s {
        Some(s) => {
            if s.starts_with('"') && s.ends_with('"') {
                s[1..s.len() - 1].to_string()
            } else {
                s
            }
        }
        None => "".to_string(),
    }
}

fn map_upload_err<E>(err: s3::error::SdkError<E>) -> objects::Error
where
    E: ProvideErrorMetadata + std::error::Error + Send + Sync + 'static,
{
    match map_sdk_err(err) {
        Error::Other(err) => Error::Other(anyhow::anyhow!("failed to upload: {err:#}")),
        err => err,
    }
}

#[cfg(test)]
mod multipart_tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll};

    use axum::body::Body;
    use axum::extract::State;
    use axum::http::{Request, StatusCode};
    use axum::response::{IntoResponse, Response};
    use futures::StreamExt;
    use tokio::sync::{mpsc, oneshot};

    struct CountingReader {
        remaining: usize,
        read: Arc<AtomicUsize>,
    }

    impl AsyncRead for CountingReader {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            let size = self.remaining.min(buf.remaining());
            buf.initialize_unfilled_to(size).fill(b'x');
            buf.advance(size);
            self.remaining -= size;
            self.read.fetch_add(size, Ordering::SeqCst);
            Poll::Ready(Ok(()))
        }
    }

    enum UploadEvent {
        Part {
            number: usize,
            size: usize,
            respond: oneshot::Sender<bool>,
        },
        Complete {
            body: String,
            if_none_match: Option<String>,
        },
    }

    async fn multipart_request(
        State(events): State<mpsc::UnboundedSender<UploadEvent>>,
        request: Request<Body>,
    ) -> Response {
        let part = request
            .uri()
            .query()
            .and_then(|query| {
                query
                    .split('&')
                    .find_map(|arg| arg.strip_prefix("partNumber="))
            })
            .map(|number| number.parse::<usize>().unwrap());
        if let Some(number) = part {
            let mut body = request.into_body().into_data_stream();
            let mut size = 0;
            while let Some(chunk) = body.next().await {
                size += chunk.unwrap().len();
            }
            let (respond, response) = oneshot::channel();
            events
                .send(UploadEvent::Part {
                    number,
                    size,
                    respond,
                })
                .unwrap();
            if response.await.unwrap() {
                ([("etag", format!("\"part-{number}\""))], "").into_response()
            } else {
                (
                    StatusCode::BAD_REQUEST,
                    "<Error><Code>InvalidPart</Code><Message>bad part</Message></Error>",
                )
                    .into_response()
            }
        } else {
            let if_none_match = request
                .headers()
                .get("if-none-match")
                .map(|value| value.to_str().unwrap().to_string());
            let body = axum::body::to_bytes(request.into_body(), 64 * 1024)
                .await
                .unwrap();
            events
                .send(UploadEvent::Complete {
                    body: String::from_utf8(body.to_vec()).unwrap(),
                    if_none_match,
                })
                .unwrap();
            "<CompleteMultipartUploadResult><ETag>\"done\"</ETag></CompleteMultipartUploadResult>"
                .into_response()
        }
    }

    async fn multipart_server() -> (
        s3::Client,
        mpsc::UnboundedReceiver<UploadEvent>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let config = crate::tls::aws_config(aws_config::BehaviorVersion::v2026_01_12())
            .region(aws_config::Region::new("us-east-1"))
            .endpoint_url(endpoint)
            .credentials_provider(aws_credential_types::Credentials::new(
                "test", "test", None, None, "test",
            ))
            .load()
            .await;
        let config = s3::config::Builder::from(&config)
            .force_path_style(true)
            .build();
        let (events, receiver) = mpsc::unbounded_channel();
        let app = axum::Router::new()
            .fallback(multipart_request)
            .with_state(events);
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (s3::Client::from_conf(config), receiver, server)
    }

    async fn next_event(events: &mut mpsc::UnboundedReceiver<UploadEvent>) -> UploadEvent {
        tokio::time::timeout(std::time::Duration::from_secs(10), events.recv())
            .await
            .expect("multipart request timed out")
            .expect("server stopped")
    }

    #[tokio::test]
    async fn multipart_window_bounds_reads_and_preserves_part_order() {
        let (client, mut events, server) = multipart_server().await;
        let read = Arc::new(AtomicUsize::new(0));
        let mut reader = CountingReader {
            remaining: 8 * CHUNK_SIZE + 17,
            read: read.clone(),
        };
        let task = tokio::spawn(async move {
            upload_multipart_chunks(
                &client,
                &mut reader,
                Bytes::from(vec![b'x'; CHUNK_SIZE]),
                "upload",
                &"bucket".to_string().into(),
                "key",
                &objects::UploadOptions {
                    preconditions: Some(objects::UploadPreconditions {
                        not_exists: Some(true),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .await
        });
        let mut responses = Vec::new();
        for _ in 0..MAX_IN_FLIGHT_PARTS {
            let UploadEvent::Part {
                number,
                size,
                respond,
            } = next_event(&mut events).await
            else {
                panic!("completed before all parts were uploaded");
            };
            assert_eq!(size, CHUNK_SIZE);
            responses.push((number, respond));
        }
        // The first part was supplied separately. Even though the reader could
        // supply eight more immediately, slow provider responses hold it here.
        assert_eq!(
            read.load(Ordering::SeqCst),
            (MAX_IN_FLIGHT_PARTS - 1) * CHUNK_SIZE
        );
        assert!(matches!(
            events.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        // Finish the first window in reverse order, but completion metadata
        // must retain ascending part numbers.
        responses.sort_by_key(|(number, _)| std::cmp::Reverse(*number));
        for (_, response) in responses {
            response.send(true).unwrap();
        }
        loop {
            match next_event(&mut events).await {
                UploadEvent::Part {
                    number,
                    size,
                    respond,
                } => {
                    assert_eq!(size, if number == 10 { 17 } else { CHUNK_SIZE });
                    respond.send(true).unwrap();
                }
                UploadEvent::Complete {
                    body,
                    if_none_match,
                } => {
                    assert_eq!(if_none_match.as_deref(), Some("*"));
                    let positions: Vec<_> = (1..=10)
                        .map(|number| {
                            body.find(&format!("<PartNumber>{number}</PartNumber>"))
                                .unwrap()
                        })
                        .collect();
                    assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
                    break;
                }
            }
        }
        assert!(
            matches!(task.await.unwrap(), UploadMultipartResult::CompleteSuccess { total_size, .. } if total_size == (9 * CHUNK_SIZE + 17) as u64)
        );
        server.abort();
    }

    #[tokio::test]
    async fn multipart_sends_progress_while_source_is_pending() {
        let (client, mut events, server) = multipart_server().await;
        let (writer, mut reader) = tokio::io::duplex(1);
        let task = tokio::spawn(async move {
            upload_multipart_chunks(
                &client,
                &mut reader,
                Bytes::from(vec![b'x'; CHUNK_SIZE]),
                "upload",
                &"bucket".to_string().into(),
                "key",
                &objects::UploadOptions::default(),
            )
            .await
        });
        // The next source read cannot finish until writer is dropped. Part one
        // must be sent before then, even though the four-part window isn't full.
        let UploadEvent::Part {
            number, respond, ..
        } = next_event(&mut events).await
        else {
            panic!("unexpected completion");
        };
        assert_eq!(number, 1);
        respond.send(true).unwrap();
        drop(writer);
        assert!(matches!(
            next_event(&mut events).await,
            UploadEvent::Complete { .. }
        ));
        assert!(
            matches!(task.await.unwrap(), UploadMultipartResult::CompleteSuccess { total_size, .. } if total_size == CHUNK_SIZE as u64)
        );
        server.abort();
    }

    #[tokio::test]
    async fn multipart_part_error_stops_reading_and_does_not_complete() {
        let (client, mut events, server) = multipart_server().await;
        let read = Arc::new(AtomicUsize::new(0));
        let mut reader = CountingReader {
            remaining: 8 * CHUNK_SIZE,
            read: read.clone(),
        };
        let task = tokio::spawn(async move {
            upload_multipart_chunks(
                &client,
                &mut reader,
                Bytes::from(vec![b'x'; CHUNK_SIZE]),
                "upload",
                &"bucket".to_string().into(),
                "key",
                &objects::UploadOptions::default(),
            )
            .await
        });
        let mut responses = Vec::new();
        for _ in 0..MAX_IN_FLIGHT_PARTS {
            let UploadEvent::Part {
                number, respond, ..
            } = next_event(&mut events).await
            else {
                panic!("unexpected completion");
            };
            responses.push((number, respond));
        }
        for (number, response) in responses {
            response.send(number != 1).unwrap();
        }
        assert!(matches!(
            task.await.unwrap(),
            UploadMultipartResult::UploadError(_)
        ));
        assert_eq!(
            read.load(Ordering::SeqCst),
            (MAX_IN_FLIGHT_PARTS - 1) * CHUNK_SIZE
        );
        assert!(matches!(
            events.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        server.abort();
    }

    #[tokio::test]
    async fn multipart_guard_aborts_when_dropped_outside_runtime() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let config = crate::tls::aws_config(aws_config::BehaviorVersion::v2026_01_12())
            .region(aws_config::Region::new("us-east-1"))
            .endpoint_url(endpoint)
            .credentials_provider(aws_credential_types::Credentials::new(
                "test", "test", None, None, "test",
            ))
            .load()
            .await;
        let config = s3::config::Builder::from(&config)
            .force_path_style(true)
            .build();
        let client = s3::Client::from_conf(config);
        let guard = MultipartAbort {
            runtime: tokio::runtime::Handle::current(),
            request: Some(
                client
                    .abort_multipart_upload()
                    .bucket("bucket")
                    .key("key")
                    .upload_id("upload"),
            ),
        };
        // No current Tokio context on this thread: Drop must use its saved handle.
        std::thread::spawn(move || drop(guard)).join().unwrap();
        let request = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            loop {
                let byte = socket.read_u8().await.unwrap();
                request.push(byte);
                if request.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            socket
                .write_all(
                    b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            String::from_utf8(request).unwrap()
        })
        .await
        .unwrap();
        let line = request.lines().next().unwrap();
        assert!(line.starts_with("DELETE /bucket/key?"), "{line}");
        assert!(line.contains("uploadId=upload"), "{line}");
    }
}
