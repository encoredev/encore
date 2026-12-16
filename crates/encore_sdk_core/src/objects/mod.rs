use bytes::Bytes;
use futures::{Stream, StreamExt};
use opentelemetry::KeyValue;
use opentelemetry::trace::{FutureExt as _, Span as _, SpanKind, Status, Tracer as _};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use std::{fmt::Debug, pin::Pin};
use thiserror::Error;
use tokio::io::AsyncRead;

pub use download::DownloadReader;
pub use manager::Manager;
pub use pipe::{UploadReader, UploadWriter, upload_pipe};

use crate::EncoreName;
use crate::encore::runtime::v1 as pb;
use crate::resource_lifecycle::Lifecycle;
use crate::telemetry::semconv::attr;
use crate::telemetry::semconv::value::encore_bucket_operation as Op;
use crate::telemetry::{self, Span, Tracer, result_status};

mod download;
#[cfg(feature = "gcs")]
mod gcs;
mod lifecycle;
mod manager;
mod noop;
mod pipe;
mod routed;
#[cfg(feature = "aws")]
mod s3;
mod validate;

trait ClusterImpl: Debug + Send + Sync {
    fn bucket(self: Arc<Self>, cfg: &pb::Bucket) -> Arc<dyn BucketImpl + 'static>;
}

trait BucketImpl: Debug + Send + Sync {
    fn name(&self) -> &EncoreName;

    /// The `encore.bucket.provider` value; `None` for the noop bucket.
    fn provider(&self) -> Option<&'static str> {
        None
    }

    /// The most custom metadata, keys and values together, the provider keeps
    /// on one object, in bytes.
    fn metadata_limit(&self) -> usize {
        validate::DEFAULT_METADATA_LIMIT
    }

    /// The bucket's declared default storage class, from the runtime config.
    fn default_storage_class(&self) -> Option<StorageClass> {
        None
    }

    fn object(self: Arc<Self>, name: String) -> Arc<dyn ObjectImpl + 'static>;

    fn list(
        self: Arc<Self>,
        options: ListOptions,
    ) -> Pin<Box<dyn Future<Output = Result<ListStream, Error>> + Send + 'static>>;

    /// Every stored version under `options.prefix`, by name and then newest
    /// first. `options.delimiter` is always `None` here.
    fn list_versions(
        self: Arc<Self>,
        options: ListOptions,
    ) -> Pin<Box<dyn Future<Output = Result<VersionStream, Error>> + Send + 'static>>;
}

type PageStream<T> = Box<dyn Stream<Item = Result<Vec<T>, Error>> + Send>;
type ListStream = PageStream<ListEntry>;
type VersionStream = PageStream<ObjectVersion>;

trait ObjectImpl: Debug + Send + Sync {
    fn bucket_name(&self) -> &EncoreName;
    fn key(&self) -> &str;

    fn exists(
        self: Arc<Self>,
        options: ExistsOptions,
    ) -> Pin<Box<dyn Future<Output = Result<bool, Error>> + Send>>;

    fn upload(
        self: Arc<Self>,
        data: Box<dyn AsyncRead + Unpin + Send + Sync + 'static>,
        options: UploadOptions,
    ) -> Pin<Box<dyn Future<Output = Result<ObjectAttrs, Error>> + Send>>;

    fn update_attrs(
        self: Arc<Self>,
        attrs: UpdateAttrs,
        options: UpdateAttrsOptions,
    ) -> Pin<Box<dyn Future<Output = Result<ObjectAttrs, Error>> + Send>>;

    /// Keeps the object until `until`, which is later than any retain-until
    /// time it has (the core checks).
    fn extend_retention(
        self: Arc<Self>,
        until: SystemTime,
        options: ExtendRetentionOptions,
    ) -> Pin<Box<dyn Future<Output = Result<ObjectAttrs, Error>> + Send>>;

    fn signed_upload_url(
        self: Arc<Self>,
        options: UploadUrlOptions,
    ) -> Pin<Box<dyn Future<Output = Result<String, Error>> + Send>>;

    fn signed_download_url(
        self: Arc<Self>,
        options: DownloadUrlOptions,
    ) -> Pin<Box<dyn Future<Output = Result<String, Error>> + Send>>;

    /// Begins a download: resolves once the provider has answered with what
    /// it says of the object, before any of its bytes.
    fn download(
        self: Arc<Self>,
        options: DownloadOptions,
    ) -> Pin<Box<dyn Future<Output = Result<Download, Error>> + Send>>;

    fn attrs(
        self: Arc<Self>,
        options: AttrsOptions,
    ) -> Pin<Box<dyn Future<Output = Result<ObjectAttrs, Error>> + Send>>;

    fn delete(
        self: Arc<Self>,
        options: DeleteOptions,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send>>;

    fn public_url(&self) -> Result<String, PublicUrlError>;
}

/// Starts an `encore.bucket.operation` span, a child of the current context.
fn op_span(
    tracer: &Tracer,
    provider: Option<&'static str>,
    op: &'static str,
    bucket: &EncoreName,
    key: Option<&str>,
) -> Span {
    let mut attrs = vec![
        KeyValue::new(attr::ENCORE_BUCKET_NAME, bucket.to_string()),
        KeyValue::new(attr::ENCORE_BUCKET_OPERATION, op),
    ];
    if let Some(key) = key {
        attrs.push(KeyValue::new(
            attr::ENCORE_BUCKET_OBJECT_KEY,
            key.to_string(),
        ));
    }
    if let Some(provider) = provider {
        attrs.push(KeyValue::new(attr::ENCORE_BUCKET_PROVIDER, provider));
    }
    tracer
        .span_builder(format!("{op} {bucket}"))
        .with_kind(SpanKind::Client)
        .with_attributes(attrs)
        .start_with_context(tracer, &crate::test_data::current_context())
}

fn err_status(err: &impl std::fmt::Display) -> Status {
    Status::error(err.to_string())
}

#[derive(Debug)]
pub struct Bucket {
    lifecycle: Lifecycle,
    tracer: Tracer,
    /// The `encore.bucket.provider` value.
    provider: Option<&'static str>,
    imp: Arc<dyn BucketImpl>,
}

impl Bucket {
    fn new(imp: Arc<dyn BucketImpl>, telemetry: telemetry::Pipeline, lifecycle: Lifecycle) -> Self {
        Bucket {
            lifecycle,
            tracer: telemetry.tracer(),
            provider: imp.provider(),
            imp,
        }
    }

    pub fn object(&self, name: String) -> Object {
        Object {
            imp: self.imp.clone().object(name),
            tracer: self.tracer.clone(),
            provider: self.provider,
            bucket: self.imp.clone(),
        }
    }

    pub async fn list(&self, mut options: ListOptions) -> Result<ListIterator, Error> {
        let mut span = op_span(&self.tracer, self.provider, Op::LIST, self.imp.name(), None);

        if options.delimiter.as_deref() == Some("") {
            options.delimiter = None;
        }
        let limit = options.limit;
        let stream = match self.imp.clone().list(options).await {
            Ok(stream) => stream,
            Err(err) => {
                span.set_status(err_status(&err));
                span.end();
                return Err(err);
            }
        };

        Ok(ListIterator::new(
            stream,
            limit,
            span,
            self.lifecycle.clone(),
        ))
    }

    /// Every stored version of the objects under `options.prefix`, sorted by
    /// name and then newest first. An unversioned bucket lists one latest
    /// version per object. `options.delimiter` is not allowed.
    pub async fn list_versions(&self, options: ListOptions) -> Result<VersionIterator, Error> {
        let mut span = op_span(
            &self.tracer,
            self.provider,
            Op::LIST_VERSIONS,
            self.imp.name(),
            None,
        );

        let limit = options.limit;
        let res = if options.delimiter.as_deref().is_some_and(|d| !d.is_empty()) {
            Err(Error::invalid("listing versions takes no delimiter"))
        } else {
            let options = ListOptions {
                delimiter: None,
                ..options
            };
            self.imp.clone().list_versions(options).await
        };
        match res {
            Ok(stream) => Ok(VersionIterator::new(
                stream,
                limit,
                span,
                self.lifecycle.clone(),
            )),
            Err(err) => {
                span.set_status(err_status(&err));
                span.end();
                Err(err)
            }
        }
    }
}

#[derive(Debug)]
pub struct Object {
    tracer: Tracer,
    /// The `encore.bucket.provider` value.
    provider: Option<&'static str>,
    imp: Arc<dyn ObjectImpl>,
    /// The bucket the object is in.
    bucket: Arc<dyn BucketImpl>,
}

#[derive(Debug, Error)]
pub enum PublicUrlError {
    #[error("bucket is not public")]
    PrivateBucket,
    #[error("invalid object name")]
    InvalidObjectName,
    #[error("public url not supported in noop bucket")]
    NoopBucket,
}

impl Object {
    /// Starts a span for `op` on this object.
    fn op_span(&self, op: &'static str) -> Span {
        op_span(
            &self.tracer,
            self.provider,
            op,
            self.imp.bucket_name(),
            Some(self.imp.key()),
        )
    }

    /// The object's key in its bucket.
    pub fn key(&self) -> &str {
        self.imp.key()
    }

    /// The name of the bucket the object is in.
    pub fn bucket_name(&self) -> &EncoreName {
        self.imp.bucket_name()
    }

    pub async fn exists(&self, options: ExistsOptions) -> Result<bool, Error> {
        let mut span = self.op_span(Op::GET_ATTRS);

        let res = self.imp.clone().exists(options).await;

        let status = match &res {
            Ok(true) => Status::Unset,
            Ok(false) => err_status(&Error::NotFound),
            Err(err) => err_status(err),
        };
        span.set_status(status);
        span.end();
        res
    }

    pub fn upload(
        &self,
        data: Box<dyn AsyncRead + Unpin + Send + Sync + 'static>,
        options: UploadOptions,
    ) -> impl Future<Output = Result<ObjectAttrs, Error>> + Send + 'static + use<> {
        let mut span = self.op_span(Op::UPLOAD);
        let imp = self.imp.clone();
        let checked = validate::upload(self.bucket.as_ref(), &options);

        async move {
            let res = match checked {
                Ok(()) => imp.upload(data, options).await,
                Err(err) => Err(err),
            };

            span.set_status(result_status(&res));
            span.end();

            res
        }
        // In the context it was begun in, wherever it is waited for: a host
        // may poll it in no context at all, and a bucket of a test session
        // reads which test the operation is for from its context.
        .with_context(opentelemetry::Context::current())
    }

    /// Replaces the attributes given, leaving the others as they are.
    pub async fn update_attrs(
        &self,
        attrs: UpdateAttrs,
        options: UpdateAttrsOptions,
    ) -> Result<ObjectAttrs, Error> {
        let mut span = self.op_span(Op::UPDATE_ATTRS);
        let mut attrs = attrs;
        // S3 gives an object without a content type one of its own; every
        // provider gets the type they all serve such an object as instead.
        if attrs.content_type.as_deref() == Some("") {
            attrs.content_type = Some(DEFAULT_CONTENT_TYPE.to_string());
        }

        let res = match validate::update_attrs(self.bucket.as_ref(), &attrs, &options) {
            Ok(()) => self.imp.clone().update_attrs(attrs, options).await,
            Err(err) => Err(err),
        };

        span.set_status(result_status(&res));
        span.end();
        res
    }

    /// Keeps the object until `until` at least. A retain-until time can only
    /// be extended: one earlier than the object's is `InvalidArgument`.
    pub async fn extend_retention(
        &self,
        until: SystemTime,
        options: ExtendRetentionOptions,
    ) -> Result<ObjectAttrs, Error> {
        let mut span = self.op_span(Op::EXTEND_RETENTION);

        let res = async {
            let attrs = self
                .imp
                .clone()
                .attrs(AttrsOptions {
                    version: options.version.clone(),
                })
                .await?;
            if let Some(current) = attrs.retain_until {
                if until < current {
                    return Err(Error::invalid(
                        "retention can only be extended: the object is already retained longer",
                    ));
                }
                if until == current {
                    return Ok(attrs);
                }
            }
            self.imp.clone().extend_retention(until, options).await
        }
        .await;

        span.set_status(result_status(&res));
        span.end();
        res
    }

    pub async fn signed_upload_url(&self, options: UploadUrlOptions) -> Result<String, Error> {
        const SEVEN_DAYS: Duration = Duration::new(7 * 86400, 0);
        if options.ttl > SEVEN_DAYS {
            return Err(Error::invalid("a signed URL lasts at most 7 days"));
        }
        self.imp.clone().signed_upload_url(options).await
    }

    pub async fn signed_download_url(&self, options: DownloadUrlOptions) -> Result<String, Error> {
        const SEVEN_DAYS: Duration = Duration::new(7 * 86400, 0);
        if options.ttl > SEVEN_DAYS {
            return Err(Error::invalid("a signed URL lasts at most 7 days"));
        }
        self.imp.clone().signed_download_url(options).await
    }

    /// Begins a download of the object, or of a range or a version of it. It
    /// resolves once the provider has answered: with what it says of the
    /// object ([`Download::info`]), and its bytes still to come, to be read
    /// with [`Download::bytes`] or as [`Download::stream`].
    ///
    /// The download's span lasts until its last byte, an error, or until the
    /// caller drops the [`Download`].
    pub fn download(
        &self,
        options: DownloadOptions,
    ) -> impl Future<Output = Result<Download, Error>> + Send + 'static + use<> {
        let imp = self.imp.clone();
        let mut span = self.op_span(Op::DOWNLOAD);
        async move {
            let result = async {
                options.validate()?;
                imp.download(options).await
            }
            .await;
            match result {
                Err(err) => {
                    span.set_status(err_status(&err));
                    Err(err)
                }
                Ok(download) => Ok(Download {
                    stream: trace_download_stream(download.stream, span),
                    ..download
                }),
            }
        }
        // In the context it was begun in: see `upload`.
        .with_context(opentelemetry::Context::current())
    }

    pub async fn attrs(&self, options: AttrsOptions) -> Result<ObjectAttrs, Error> {
        let mut span = self.op_span(Op::GET_ATTRS);

        let res = self.imp.clone().attrs(options).await;

        span.set_status(result_status(&res));
        span.end();
        res
    }

    pub async fn delete(&self, options: DeleteOptions) -> Result<(), Error> {
        let mut span = self.op_span(Op::DELETE);

        let res = match validate::delete(&options) {
            Ok(()) => self.imp.clone().delete(options).await,
            Err(err) => Err(err),
        };

        span.set_status(result_status(&res));
        span.end();

        res
    }

    /// Returns the public URL of the object, if available.
    /// If the bucket is not public, it reports None.
    pub fn public_url(&self) -> Result<String, PublicUrlError> {
        self.imp.public_url()
    }
}

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("object not found")]
    NotFound,

    #[error("precondition failed")]
    PreconditionFailed,

    /// The object is under retention: a bucket's retention period, or its own
    /// retain-until time, keeps it from being deleted or overwritten.
    #[error("object is retained")]
    Retained,

    #[error("invalid argument: {0}")]
    InvalidArgument(Cow<'static, str>),

    #[error("internal error: {0:?}")]
    Internal(anyhow::Error),

    #[error("{0:?}")]
    Other(anyhow::Error),
}

impl Error {
    /// An [`Error::InvalidArgument`] saying what is wrong.
    pub(crate) fn invalid(message: impl Into<Cow<'static, str>>) -> Self {
        Error::InvalidArgument(message.into())
    }
}

pub type DownloadStream = Pin<Box<dyn Stream<Item = Result<Bytes, Error>> + Send>>;

/// A download under way: what the provider said of the object when it
/// answered, and the object's bytes as they arrive.
pub struct Download {
    pub info: DownloadInfo,
    /// How many bytes the download yields: the object's size, or the size of
    /// the range read of it.
    pub length: u64,
    pub stream: DownloadStream,
}

impl Download {
    /// Separate the metadata from a reader that batches small chunks for
    /// the host language's event loop.
    pub fn into_reader(self) -> (DownloadInfo, DownloadReader) {
        (self.info, DownloadReader::new(self.stream, self.length))
    }

    /// The rest of the download, in one piece.
    pub async fn bytes(self) -> Result<Vec<u8>, Error> {
        DownloadReader::new(self.stream, self.length).read().await
    }
}

impl Debug for Download {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Download")
            .field("info", &self.info)
            .field("length", &self.length)
            .finish_non_exhaustive()
    }
}

/// What a download's response says of the object being read: what every
/// provider tells with the bytes, which is less than [`ObjectAttrs`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadInfo {
    /// The revision the bytes are of: what an `if_match` precondition takes
    /// to write or remove the object only if it is still what was read.
    pub revision: Revision,
    /// The size of the whole object as it is stored, which is what its
    /// attributes give, also when a range of it is read. An object stored
    /// compressed that the provider serves uncompressed yields another
    /// number of bytes.
    pub size: u64,
    pub content_type: Option<String>,
    /// When this version of the object was written; `None` if the provider
    /// didn't say.
    pub last_modified: Option<SystemTime>,
}

/// The size of the whole object and of what a download yields of it, from the
/// response's `Content-Range` (`bytes 0-9/100`) and, for a response without
/// one, its `Content-Length`.
#[cfg_attr(not(any(feature = "gcs", feature = "aws")), allow(dead_code))]
pub(crate) fn download_sizes(
    content_range: Option<&str>,
    content_length: Option<u64>,
) -> Option<(u64, u64)> {
    let Some(range) = content_range else {
        return content_length.map(|len| (len, len));
    };
    let (span, total) = range.trim().strip_prefix("bytes ")?.split_once('/')?;
    let (first, last) = span.split_once('-')?;
    let (first, last): (u64, u64) = (first.trim().parse().ok()?, last.trim().parse().ok()?);
    let length = last.checked_sub(first)?.checked_add(1)?;
    Some((total.trim().parse().ok()?, length))
}

// Own the span until EOF, an error, or the caller drops the response.
fn trace_download_stream(mut stream: DownloadStream, mut span: Span) -> DownloadStream {
    Box::pin(async_stream::stream! {
        while let Some(chunk) = stream.next().await {
            if let Err(err) = &chunk {
                span.set_status(err_status(err));
                span.end();
                yield chunk;
                return;
            }
            yield chunk;
        }
        span.end();
    })
}

/// How often an object is expected to be read, which the provider prices its
/// storage by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StorageClass {
    Standard,
    /// Read about once a month or less (GCS Nearline, S3 Standard-IA).
    Infrequent,
    /// Read about once a quarter or less (GCS Coldline, S3 Glacier Instant
    /// Retrieval). On R2, which has no colder class, `Infrequent`.
    Cold,
    /// The provider moves objects between classes by how often they are read
    /// (GCS Autoclass, S3 Intelligent-Tiering). A bucket's class only.
    Auto,
}

impl StorageClass {
    /// The class the runtime config names, `None` for unspecified.
    #[cfg_attr(not(any(feature = "gcs", feature = "aws")), allow(dead_code))]
    pub(crate) fn from_config(class: i32) -> Option<Self> {
        use pb::bucket::StorageClass as Pb;
        match Pb::try_from(class).ok()? {
            Pb::Unspecified => None,
            Pb::Standard => Some(Self::Standard),
            Pb::Infrequent => Some(Self::Infrequent),
            Pb::Cold => Some(Self::Cold),
            Pb::Auto => Some(Self::Auto),
        }
    }
}

/// One revision of an object: what an `if_match` precondition compares. An
/// object's attributes give it ([`ObjectAttrs::revision`]), and so does a
/// download, of the bytes it reads ([`DownloadInfo::revision`]).
///
/// Opaque: what identifies a revision differs by provider (a generation on
/// GCS, an ETag or a version id on S3). Two are equal when they name the same
/// revision, wherever each came from.
#[derive(Debug, Clone)]
pub struct Revision {
    pub(crate) etag: String,
    pub(crate) version: Option<String>,
}

impl Revision {
    /// For the SDKs' bindings, which carry a revision across a language
    /// boundary as its parts. Not for apps: the parts are the provider's.
    #[doc(hidden)]
    pub fn from_parts(etag: String, version: Option<String>) -> Self {
        Revision { etag, version }
    }

    #[doc(hidden)]
    pub fn etag(&self) -> &str {
        &self.etag
    }

    #[doc(hidden)]
    pub fn version(&self) -> Option<&str> {
        self.version.as_deref()
    }
}

impl PartialEq for Revision {
    /// By version where both have one: a provider that versions every write
    /// (GCS's generations, a versioned S3 bucket) may word the ETag of one
    /// revision differently in an object's attributes and in a download's
    /// headers. By ETag otherwise.
    fn eq(&self, other: &Self) -> bool {
        match (&self.version, &other.version) {
            (Some(a), Some(b)) => a == b,
            _ => self.etag == other.etag,
        }
    }
}

impl Eq for Revision {}

#[derive(Debug, Clone)]
pub struct ObjectAttrs {
    pub name: String,
    pub version: Option<String>,
    pub size: u64,
    pub content_type: Option<String>,
    pub etag: String,
    pub cache_control: Option<String>,
    pub content_disposition: Option<String>,
    /// Custom metadata. Empty when the object has none.
    pub metadata: BTreeMap<String, String>,
    /// When this version of the object was written; `None` if the provider
    /// didn't say.
    pub last_modified: Option<SystemTime>,
    /// `None` for a class Encore doesn't model, set outside Encore.
    pub storage_class: Option<StorageClass>,
    /// The object's own retain-until time, if it has one.
    pub retain_until: Option<SystemTime>,
}

impl ObjectAttrs {
    /// This revision of the object, for an `if_match` precondition.
    pub fn revision(&self) -> Revision {
        Revision {
            etag: self.etag.clone(),
            version: self.version.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ListEntry {
    /// The object's name, or for a common prefix, the prefix, ending in the
    /// delimiter.
    pub name: String,
    pub size: u64,
    pub etag: String,
    /// When the object was written; `None` for a prefix, or if the provider
    /// didn't say.
    pub last_modified: Option<SystemTime>,
    /// Whether the entry is a common prefix of a delimited listing rather
    /// than an object. A prefix has no size and an empty etag.
    pub is_prefix: bool,
}

impl ListEntry {
    #[cfg_attr(not(any(feature = "gcs", feature = "aws")), allow(dead_code))]
    pub(crate) fn prefix(name: String) -> Self {
        ListEntry {
            name,
            size: 0,
            etag: String::new(),
            last_modified: None,
            is_prefix: true,
        }
    }
}

/// One stored version of an object, as [`Bucket::list_versions`] lists it.
#[derive(Debug, Clone)]
pub struct ObjectVersion {
    pub name: String,
    /// `None` for an object in an unversioned S3 bucket.
    pub version: Option<String>,
    pub size: u64,
    pub etag: String,
    /// Whether this is the live version. A removed object has no latest
    /// version.
    pub latest: bool,
    pub last_modified: Option<SystemTime>,
}

#[derive(Debug, Default)]
pub struct ExistsOptions {
    pub version: Option<String>,
}

#[derive(Debug, Default)]
pub struct UploadOptions {
    pub content_type: Option<String>,
    pub cache_control: Option<String>,
    pub content_disposition: Option<String>,
    /// Custom metadata. Keys match `[a-z0-9][a-z0-9_-]*`, values are
    /// printable ASCII, and together they fit the provider's limit.
    pub metadata: BTreeMap<String, String>,
    /// `None` for the bucket's default class. Never `Auto`, and not allowed
    /// in a bucket whose class is `Auto`.
    pub storage_class: Option<StorageClass>,
    /// Keep the object until then. Only in buckets that allow object
    /// retention.
    pub retain_until: Option<SystemTime>,
    pub preconditions: Option<UploadPreconditions>,
}

#[derive(Debug, Default, Clone)]
pub struct UploadPreconditions {
    pub not_exists: Option<bool>,
    /// Only if the object is still this revision.
    pub if_match: Option<Revision>,
}

/// The content type of an object whose content type was cleared.
pub const DEFAULT_CONTENT_TYPE: &str = "application/octet-stream";

/// The attributes [`Object::update_attrs`] replaces. `None` leaves one as it
/// is and `Some("")` clears it; `metadata` replaces the whole map. A cleared
/// content type is [`DEFAULT_CONTENT_TYPE`]: S3 keeps no object without one.
#[derive(Debug, Default, Clone)]
pub struct UpdateAttrs {
    pub content_type: Option<String>,
    pub cache_control: Option<String>,
    pub content_disposition: Option<String>,
    pub metadata: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Default)]
pub struct UpdateAttrsOptions {
    pub version: Option<String>,
    pub if_match: Option<Revision>,
}

#[derive(Debug, Default)]
pub struct ExtendRetentionOptions {
    pub version: Option<String>,
}

/// A contiguous byte range within an object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ByteRange {
    /// `length` bytes from the zero-based `offset`, or for `None`, from
    /// there to the end of the object.
    From { offset: u64, length: Option<u64> },
    /// The last `length` bytes of the object; all of it, if it is shorter.
    Last { length: u64 },
}

impl ByteRange {
    /// `length` bytes from `offset`; to the end of the object for `None`.
    pub fn from(offset: u64, length: Option<u64>) -> Self {
        ByteRange::From { offset, length }
    }

    /// The last `length` bytes.
    pub fn last(length: u64) -> Self {
        ByteRange::Last { length }
    }

    /// The inclusive index of the last byte in the range, if it starts at an
    /// offset and is bounded.
    pub fn end_inclusive(&self) -> Option<u64> {
        match *self {
            // Take the -1 off the length rather than the sum, so that
            // saturating at u64::MAX still yields u64::MAX as the last byte
            // index.
            ByteRange::From { offset, length } => {
                length.map(|n| offset.saturating_add(n.saturating_sub(1)))
            }
            ByteRange::Last { .. } => None,
        }
    }

    /// The RFC 9110 `Range` header value describing this range.
    pub fn header_value(&self) -> String {
        match *self {
            ByteRange::From { offset, .. } => match self.end_inclusive() {
                Some(end) => format!("bytes={offset}-{end}"),
                None => format!("bytes={offset}-"),
            },
            ByteRange::Last { length } => format!("bytes=-{length}"),
        }
    }

    /// A zero-length range has no valid `Range` encoding, so reject it up front
    /// rather than letting each provider render something nonsensical.
    fn validate(&self) -> Result<(), Error> {
        match *self {
            ByteRange::From {
                length: Some(0), ..
            }
            | ByteRange::Last { length: 0 } => Err(Error::invalid("a byte range can't be empty")),
            _ => Ok(()),
        }
    }
}

#[derive(Debug, Default)]
pub struct DownloadOptions {
    pub version: Option<String>,

    /// Download only this byte range, instead of the whole object.
    pub range: Option<ByteRange>,
}

impl DownloadOptions {
    fn validate(&self) -> Result<(), Error> {
        match &self.range {
            Some(range) => range.validate(),
            None => Ok(()),
        }
    }
}

#[derive(Debug, Default)]
pub struct AttrsOptions {
    pub version: Option<String>,
}

#[derive(Debug, Default)]
pub struct UploadUrlOptions {
    pub ttl: Duration,
}

#[derive(Debug, Default)]
pub struct DownloadUrlOptions {
    pub ttl: Duration,
}

#[derive(Debug, Default)]
pub struct DeleteOptions {
    pub version: Option<String>,
    /// Only if the object is still this revision. Not with `version`.
    pub if_match: Option<Revision>,
}

#[derive(Debug, Default, Clone)]
pub struct ListOptions {
    pub prefix: Option<String>,
    /// The most entries to list, common prefixes included.
    pub limit: Option<u64>,
    /// Groups names by the part after `prefix` up to the first delimiter, as
    /// a directory listing does: each group is one entry with `is_prefix`.
    pub delimiter: Option<String>,
}

pub type ListIterator = Listing<ListEntry>;
pub type VersionIterator = Listing<ObjectVersion>;

/// A provider returns pages. Keep the current page here so language bindings
/// can consume it without scheduling a task for every entry.
pub struct Listing<T> {
    stream: Pin<PageStream<T>>,
    lifecycle: Lifecycle,
    buffered: std::vec::IntoIter<T>,
    remaining: u64,
    span: Span,
    err: Option<String>,
}

impl<T: Unpin> Listing<T> {
    fn new(stream: PageStream<T>, limit: Option<u64>, span: Span, lifecycle: Lifecycle) -> Self {
        Self {
            stream: stream.into(),
            lifecycle,
            buffered: Default::default(),
            remaining: limit.unwrap_or(u64::MAX),
            span,
            err: None,
        }
    }

    /// Take an entry without starting I/O. If empty, call next to fetch
    /// another page or determine that the listing is exhausted.
    pub fn next_buffered(&mut self) -> Option<T> {
        // The managed stream reports shutdown on its next poll. Don't let
        // a partially consumed page bypass that check.
        if self.lifecycle.is_closed() {
            self.buffered = Default::default();
            return None;
        }
        self.buffered.next()
    }

    pub async fn next(&mut self) -> Option<Result<T, Error>> {
        std::future::poll_fn(|cx| Pin::new(&mut *self).poll_next(cx)).await
    }
}

impl<T: Unpin> Stream for Listing<T> {
    type Item = Result<T, Error>;

    fn poll_next(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        use std::task::Poll;
        let this = self.get_mut();
        loop {
            if let Some(item) = this.next_buffered() {
                return Poll::Ready(Some(Ok(item)));
            }
            if this.remaining == 0 && !this.lifecycle.is_closed() {
                return Poll::Ready(None);
            }
            match std::task::ready!(this.stream.as_mut().poll_next(cx)) {
                Some(Ok(mut page)) => {
                    let count = this.remaining.min(page.len() as u64);
                    this.remaining -= count;
                    page.truncate(count as usize);
                    this.buffered = page.into_iter();
                }
                Some(Err(err)) => {
                    this.err.get_or_insert_with(|| err.to_string());
                    return Poll::Ready(Some(Err(err)));
                }
                None => return Poll::Ready(None),
            }
        }
    }
}

/// Sets the listing span's error status; the span ends when dropped.
impl<T> Drop for Listing<T> {
    fn drop(&mut self) {
        if let Some(err) = self.err.take() {
            self.span.set_status(Status::error(err));
        }
    }
}

#[cfg(any(feature = "aws", feature = "gcs"))]
use percent_encoding::{AsciiSet, CONTROLS};

// From https://url.spec.whatwg.org/#c0-control-percent-encode-set

#[cfg(any(feature = "aws", feature = "gcs"))]
const QUERY: &AsciiSet = &CONTROLS.add(b' ').add(b'"').add(b'#').add(b'<').add(b'>');
#[cfg(any(feature = "aws", feature = "gcs"))]
const PATH: &AsciiSet = &QUERY.add(b'?').add(b'`').add(b'{').add(b'}');

/// An object's name as a URL path: the path set, and `%`, which in a name is
/// data, not the start of an escape (`100%.txt` is `100%25.txt`).
#[cfg(any(feature = "aws", feature = "gcs"))]
const NAME: &AsciiSet = &PATH.add(b'%');

#[cfg(any(feature = "aws", feature = "gcs"))]
fn escape_path(s: &str) -> std::borrow::Cow<'_, str> {
    percent_encoding::percent_encode(s.as_bytes(), NAME).into()
}

#[cfg(any(feature = "aws", feature = "gcs"))]
/// Computes the public url given a base url and object name.
fn public_url(base_url: String, name: &str) -> String {
    let mut url = base_url;

    if !url.ends_with('/') {
        url.push('/');
    }
    url.push_str(&escape_path(name));
    url
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn listing_drains_each_page_before_polling_for_more() {
        let (pipeline, _) = telemetry::Pipeline::for_test();
        let listing = |limit| {
            let pages = futures::stream::iter([
                Ok(vec![1, 2]),
                Ok(vec![]),
                Ok(vec![3, 4]),
                Err(Error::NotFound),
            ]);
            Listing::new(
                Box::new(pages),
                limit,
                pipeline.tracer().start("list"),
                Lifecycle::new(),
            )
        };

        let mut list = listing(None);
        assert_eq!(list.next_buffered(), None);
        assert_eq!(list.next().await.unwrap().unwrap(), 1);
        assert_eq!(list.next_buffered(), Some(2));
        assert_eq!(list.next_buffered(), None);
        assert_eq!(list.next().await.unwrap().unwrap(), 3);
        assert_eq!(list.next_buffered(), Some(4));
        assert!(matches!(list.next().await, Some(Err(Error::NotFound))));

        // A limit can end on a page boundary or partway through a page.
        // In either case it must suppress the later provider error.
        for limit in 0..=4 {
            let mut list = listing(Some(limit));
            for expected in 1..=limit {
                assert_eq!(list.next().await.unwrap().unwrap(), expected);
            }
            assert_eq!(list.next_buffered(), None);
            assert!(list.next().await.is_none());
        }
    }

    mod spans {
        use super::*;
        use crate::telemetry::encode::kind_to_otlp;
        use crate::telemetry::testing::{find_span, parent_id, str_attr};
        use crate::telemetry::{CollectingExporter, SpanContext};
        use encore_telemetry::otlp::trace::v1::status::StatusCode;
        use opentelemetry::Context;
        use opentelemetry::trace::TraceContextExt as _;

        /// A bucket whose list yields nothing; objects are noop.
        #[derive(Debug)]
        struct FakeBucket(EncoreName);

        impl BucketImpl for FakeBucket {
            fn name(&self) -> &EncoreName {
                &self.0
            }

            fn provider(&self) -> Option<&'static str> {
                Some("s3")
            }

            fn object(self: Arc<Self>, name: String) -> Arc<dyn ObjectImpl> {
                Arc::new(noop::Bucket::new(self.0.clone())).object(name)
            }

            fn list(
                self: Arc<Self>,
                _options: ListOptions,
            ) -> Pin<Box<dyn Future<Output = Result<ListStream, Error>> + Send + 'static>>
            {
                Box::pin(async { Ok(Box::new(futures::stream::empty()) as ListStream) })
            }

            fn list_versions(
                self: Arc<Self>,
                _options: ListOptions,
            ) -> Pin<Box<dyn Future<Output = Result<VersionStream, Error>> + Send + 'static>>
            {
                Box::pin(async { Ok(Box::new(futures::stream::empty()) as VersionStream) })
            }
        }

        fn setup() -> (Bucket, SpanContext, Arc<CollectingExporter>) {
            let (p, exp) = telemetry::Pipeline::for_test();
            let req = p
                .tracer()
                .start_with_context("req", &Context::new())
                .into_start()
                .ctx;
            let bucket = Bucket::new(Arc::new(FakeBucket("avatars".into())), p, Lifecycle::new());
            (bucket, req, exp)
        }

        fn parent(req: &SpanContext) -> Context {
            Context::new().with_remote_span_context(req.clone())
        }

        #[tokio::test]
        async fn download_stream_span_ends_on_exhaustion_error_or_early_drop() {
            for outcome in ["complete", "error", "drop", "unpolled"] {
                let (pipeline, exporter) = telemetry::Pipeline::for_test();
                let span = pipeline.tracer().start("download");
                let second = if outcome == "error" {
                    Err(Error::NotFound)
                } else {
                    Ok(Bytes::from_static(b"second"))
                };
                let input = futures::stream::iter([Ok(Bytes::from_static(b"first")), second]);
                let mut stream = trace_download_stream(Box::pin(input), span);
                if outcome != "unpolled" {
                    assert_eq!(stream.next().await.unwrap().unwrap(), b"first"[..]);
                }
                assert!(exporter.spans().is_empty());
                if outcome == "complete" || outcome == "error" {
                    assert_eq!(stream.next().await.unwrap().is_err(), outcome == "error");
                    assert!(stream.next().await.is_none());
                    assert_eq!(exporter.spans().len(), 1);
                }
                drop(stream);
                let spans = exporter.spans();
                assert_eq!(spans.len(), 1);
                let status = spans[0].status.as_ref().map(|s| s.code).unwrap_or_default();
                assert_eq!(status == StatusCode::Error as i32, outcome == "error");
            }
        }

        #[tokio::test]
        async fn download_error_preserves_calling_parent() {
            let (bucket, req, exporter) = setup();
            let future = {
                let _guard = parent(&req).attach();
                bucket
                    .object("key".into())
                    .download(DownloadOptions::default())
            };
            assert!(future.await.is_err());
            let spans = exporter.spans();
            let span = find_span(&spans, "download avatars");
            assert_eq!(parent_id(span), Some(req.span_id()));
            assert_eq!(span.status.as_ref().unwrap().code, StatusCode::Error as i32);
        }

        #[tokio::test]
        async fn list_span_ends_on_drop() {
            let (bucket, req, exp) = setup();
            let mut iter = bucket
                .list(ListOptions::default())
                .with_context(parent(&req))
                .await
                .expect("list");
            assert!(iter.next().await.is_none());
            assert!(exp.spans().is_empty());
            drop(iter);

            let spans = exp.spans();
            let s = find_span(&spans, "list avatars");
            assert_eq!(parent_id(s), Some(req.span_id()));
            assert_eq!(s.kind, kind_to_otlp(Some(&SpanKind::Client)));
            assert_eq!(str_attr(s, attr::ENCORE_BUCKET_NAME), Some("avatars"));
            assert_eq!(str_attr(s, attr::ENCORE_BUCKET_OPERATION), Some("list"));
            assert_eq!(str_attr(s, attr::ENCORE_BUCKET_PROVIDER), Some("s3"));
            assert_eq!(str_attr(s, attr::ENCORE_BUCKET_OBJECT_KEY), None);
        }

        #[tokio::test]
        async fn op_without_current_context_starts_a_new_trace() {
            let (bucket, _, exp) = setup();
            let _ = bucket
                .object("users/42.png".into())
                .attrs(AttrsOptions::default())
                .await;

            let spans = exp.spans();
            let s = find_span(&spans, "get_attrs avatars");
            assert_eq!(parent_id(s), None);
        }

        #[tokio::test]
        async fn failed_object_op_span() {
            let (bucket, req, exp) = setup();
            let res = bucket
                .object("users/42.png".into())
                .attrs(AttrsOptions::default())
                .with_context(parent(&req))
                .await;
            assert!(res.is_err());

            let spans = exp.spans();
            let s = find_span(&spans, "get_attrs avatars");
            assert_eq!(
                str_attr(s, attr::ENCORE_BUCKET_OBJECT_KEY),
                Some("users/42.png")
            );
            assert_eq!(s.status.as_ref().unwrap().code, StatusCode::Error as i32);
        }

        #[tokio::test]
        async fn upload_span_parents_on_context_at_call() {
            let (bucket, req, exp) = setup();
            let fut = {
                let _guard = parent(&req).attach();
                bucket
                    .object("users/42.png".into())
                    .upload(Box::new(&b""[..]), UploadOptions::default())
            };
            let _ = fut.await;

            let spans = exp.spans();
            let s = find_span(&spans, "upload avatars");
            assert_eq!(parent_id(s), Some(req.span_id()));
        }
    }

    fn range(offset: u64, length: Option<u64>) -> ByteRange {
        ByteRange::from(offset, length)
    }

    #[test]
    fn end_inclusive_converts_length_to_last_byte() {
        assert_eq!(range(0, Some(1)).end_inclusive(), Some(0));
        assert_eq!(range(0, Some(100)).end_inclusive(), Some(99));
        assert_eq!(range(1024, Some(256)).end_inclusive(), Some(1279));
        assert_eq!(range(1024, None).end_inclusive(), None);
    }

    #[test]
    fn end_inclusive_saturates_instead_of_overflowing() {
        assert_eq!(
            range(u64::MAX, Some(u64::MAX)).end_inclusive(),
            Some(u64::MAX)
        );
    }

    #[test]
    fn header_value_renders_rfc9110_ranges() {
        assert_eq!(range(0, Some(100)).header_value(), "bytes=0-99");
        assert_eq!(range(1024, Some(256)).header_value(), "bytes=1024-1279");
        assert_eq!(range(1024, None).header_value(), "bytes=1024-");
        assert_eq!(ByteRange::last(4096).header_value(), "bytes=-4096");
        assert_eq!(ByteRange::last(4096).end_inclusive(), None);
    }

    #[test]
    fn a_downloads_sizes_come_from_its_content_range_or_length() {
        // The whole object: both are its length.
        assert_eq!(download_sizes(None, Some(100)), Some((100, 100)));
        // A range: the object's size after the slash, and the range's own.
        assert_eq!(
            download_sizes(Some("bytes 10-19/100"), Some(10)),
            Some((100, 10))
        );
        assert_eq!(
            download_sizes(Some("bytes 96-99/100"), None),
            Some((100, 4))
        );
        // Neither says, or what one says is no range.
        assert_eq!(download_sizes(None, None), None);
        assert_eq!(download_sizes(Some("bytes */100"), Some(0)), None);
        assert_eq!(download_sizes(Some("bytes 10-19/*"), Some(10)), None);
        assert_eq!(download_sizes(Some("bytes 19-10/100"), None), None);
    }

    #[test]
    fn revisions_are_equal_by_version_where_both_have_one() {
        let rev = |etag: &str, version: Option<&str>| {
            Revision::from_parts(etag.into(), version.map(str::to_string))
        };
        // The same generation, its ETag worded two ways.
        assert_eq!(rev("CJ", Some("7")), rev("\"abc\"", Some("7")));
        assert_ne!(rev("CJ", Some("7")), rev("CJ", Some("8")));
        // No version on either side, or on one: the ETag decides.
        assert_eq!(rev("abc", None), rev("abc", None));
        assert_ne!(rev("abc", None), rev("abd", None));
        assert_eq!(rev("abc", Some("7")), rev("abc", None));
    }

    #[test]
    fn zero_length_range_is_rejected() {
        assert!(matches!(
            range(0, Some(0)).validate(),
            Err(Error::InvalidArgument(_))
        ));
        assert!(matches!(
            ByteRange::last(0).validate(),
            Err(Error::InvalidArgument(_))
        ));

        let opts = DownloadOptions {
            version: None,
            range: Some(range(10, Some(0))),
        };
        assert!(matches!(opts.validate(), Err(Error::InvalidArgument(_))));
    }

    #[test]
    fn valid_and_absent_ranges_pass_validation() {
        assert!(DownloadOptions::default().validate().is_ok());
        assert!(range(0, None).validate().is_ok());
        assert!(range(5, Some(1)).validate().is_ok());
        assert!(ByteRange::last(1).validate().is_ok());
    }

    #[cfg(any(feature = "aws", feature = "gcs"))]
    #[test]
    fn a_public_url_escapes_what_a_name_holds_that_a_path_cannot() {
        let url = |name| public_url("https://cdn.example/files".into(), name);
        assert_eq!(url("a/b c.txt"), "https://cdn.example/files/a/b%20c.txt");
        assert_eq!(url("100%.txt"), "https://cdn.example/files/100%25.txt");
        assert_eq!(url("100%25.txt"), "https://cdn.example/files/100%2525.txt");
        assert_eq!(url("a+b?#.txt"), "https://cdn.example/files/a+b%3F%23.txt");
        assert_eq!(
            url("åäö.txt"),
            "https://cdn.example/files/%C3%A5%C3%A4%C3%B6.txt"
        );
    }
}
