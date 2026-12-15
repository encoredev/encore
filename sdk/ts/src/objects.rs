use encore_sdk_core::objects as core;
use futures::FutureExt as _;
use napi::bindgen_prelude::Buffer;
use napi::{Env, JsObject};
use napi_derive::napi;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::AsyncWriteExt;

use crate::telemetry::parent_context;
use encore_sdk_core::telemetry::opentelemetry::trace::FutureExt as _;

/// The bound on an upload's pipe into the core. The JS side splits chunks
/// to at most this size before they cross.
const UPLOAD_BUFFER_SIZE: usize = 64 * 1024;

#[napi]
pub struct Bucket {
    bkt: core::Bucket,
    /// Where uploads run, apart from the JS calls feeding them.
    tokio: tokio::runtime::Handle,
}

#[napi]
impl Bucket {
    pub(crate) fn new(bkt: core::Bucket, tokio: tokio::runtime::Handle) -> Self {
        Self { bkt, tokio }
    }

    #[napi]
    pub fn object(&self, name: String) -> BucketObject {
        BucketObject::new(self.bkt.object(name), self.tokio.clone())
    }

    #[napi]
    pub async fn list(
        &self,
        options: Option<ListOptions>,
        source: Option<Buffer>,
    ) -> napi::Either<ListIterator, TypedObjectError> {
        let options = options.unwrap_or_default().into();
        match self
            .bkt
            .list(options)
            .with_context(parent_context(source))
            .await
        {
            Ok(iter) => napi::Either::A(ListIterator::new(iter)),
            Err(err) => napi::Either::B(err.into()),
        }
    }

    #[napi]
    pub async fn list_versions(
        &self,
        options: Option<ListOptions>,
        source: Option<Buffer>,
    ) -> napi::Either<VersionIterator, TypedObjectError> {
        let options = options.unwrap_or_default().into();
        match self
            .bkt
            .list_versions(options)
            .with_context(parent_context(source))
            .await
        {
            Ok(iter) => napi::Either::A(VersionIterator::new(iter)),
            Err(err) => napi::Either::B(err.into()),
        }
    }
}

#[napi]
pub struct BucketObject {
    obj: core::Object,
    tokio: tokio::runtime::Handle,
}

#[napi]
impl BucketObject {
    pub(crate) fn new(obj: core::Object, tokio: tokio::runtime::Handle) -> Self {
        Self { obj, tokio }
    }

    #[napi]
    pub async fn attrs(
        &self,
        options: Option<AttrsOptions>,
        source: Option<Buffer>,
    ) -> napi::Either<ObjectAttrs, TypedObjectError> {
        let options = options.unwrap_or_default().into();
        match self
            .obj
            .attrs(options)
            .with_context(parent_context(source))
            .await
        {
            Ok(attrs) => napi::Either::A(attrs.into()),
            Err(err) => napi::Either::B(err.into()),
        }
    }

    #[napi]
    pub async fn exists(
        &self,
        options: Option<ExistsOptions>,
        source: Option<Buffer>,
    ) -> napi::Either<bool, TypedObjectError> {
        let opts = options.unwrap_or_default().into();
        match self
            .obj
            .exists(opts)
            .with_context(parent_context(source))
            .await
        {
            Ok(val) => napi::Either::A(val),
            Err(err) => napi::Either::B(err.into()),
        }
    }

    /// Starts an upload whose bytes are written to the returned stream.
    /// Nothing is stored until it is finished: aborting it, or dropping it
    /// unfinished, stores nothing.
    #[napi]
    pub fn upload_stream(
        &self,
        options: Option<UploadOptions>,
        source: Option<Buffer>,
    ) -> napi::Either<UploadStream, TypedObjectError> {
        let options = match options.unwrap_or_default().try_into() {
            Ok(options) => options,
            Err(err) => return napi::Either::B(TypedObjectError::from(err)),
        };
        let (writer, reader) = core::upload_pipe(UPLOAD_BUFFER_SIZE);
        let fut = {
            let _guard = parent_context(source).attach();
            self.obj.upload(Box::new(reader), options)
        };
        let task = self.tokio.spawn(fut);
        napi::Either::A(UploadStream {
            state: Arc::new(tokio::sync::Mutex::new(UploadState::new(writer, task))),
        })
    }

    /// Replaces the attributes given and leaves the others as they are.
    #[napi]
    pub async fn update_attrs(
        &self,
        attrs: UpdateAttrs,
        options: Option<UpdateAttrsOptions>,
        source: Option<Buffer>,
    ) -> napi::Either<ObjectAttrs, TypedObjectError> {
        let options = options.unwrap_or_default().into();
        match self
            .obj
            .update_attrs(attrs.into(), options)
            .with_context(parent_context(source))
            .await
        {
            Ok(attrs) => napi::Either::A(attrs.into()),
            Err(err) => napi::Either::B(err.into()),
        }
    }

    /// Keeps the object until `until`, in milliseconds since the Unix epoch.
    #[napi]
    pub async fn extend_retention(
        &self,
        until: f64,
        options: Option<ExtendRetentionOptions>,
        source: Option<Buffer>,
    ) -> napi::Either<ObjectAttrs, TypedObjectError> {
        let until = match time_from_millis(until) {
            Ok(until) => until,
            Err(err) => return napi::Either::B(err.into()),
        };
        let options = options.unwrap_or_default().into();
        match self
            .obj
            .extend_retention(until, options)
            .with_context(parent_context(source))
            .await
        {
            Ok(attrs) => napi::Either::A(attrs.into()),
            Err(err) => napi::Either::B(err.into()),
        }
    }

    #[napi]
    pub async fn signed_upload_url(
        &self,
        options: Option<UploadUrlOptions>,
        source: Option<Buffer>,
    ) -> napi::Either<SignedUploadUrl, TypedObjectError> {
        let options = options.unwrap_or_default().into();
        match self
            .obj
            .signed_upload_url(options)
            .with_context(parent_context(source))
            .await
        {
            Ok(url) => napi::Either::A(SignedUploadUrl { url }),
            Err(err) => napi::Either::B(err.into()),
        }
    }

    #[napi]
    pub async fn signed_download_url(
        &self,
        options: Option<DownloadUrlOptions>,
        source: Option<Buffer>,
    ) -> napi::Either<SignedDownloadUrl, TypedObjectError> {
        let options = options.unwrap_or_default().into();
        match self
            .obj
            .signed_download_url(options)
            .with_context(parent_context(source))
            .await
        {
            Ok(url) => napi::Either::A(SignedDownloadUrl { url }),
            Err(err) => napi::Either::B(err.into()),
        }
    }

    /// Begins a download: resolves once the provider has answered, with what
    /// it says of the object and its bytes still to come. A missing object
    /// fails here, before any bytes.
    #[napi]
    pub async fn download(
        &self,
        options: Option<DownloadOptions>,
        source: Option<Buffer>,
    ) -> napi::Either<Download, TypedObjectError> {
        let options = options.unwrap_or_default().into();
        let fut = {
            let _guard = parent_context(source).attach();
            self.obj.download(options)
        };
        match fut.await {
            Ok(download) => napi::Either::A(Download {
                info: download.info,
                length: download.length,
                stream: tokio::sync::Mutex::new(Some(download.stream)),
            }),
            Err(err) => napi::Either::B(err.into()),
        }
    }

    #[napi]
    pub async fn delete(
        &self,
        options: Option<DeleteOptions>,
        source: Option<Buffer>,
    ) -> Option<TypedObjectError> {
        let options = options.unwrap_or_default().into();
        match self
            .obj
            .delete(options)
            .with_context(parent_context(source))
            .await
        {
            Ok(()) => None,
            Err(err) => Some(err.into()),
        }
    }

    #[napi]
    pub fn public_url(&self) -> napi::Result<String> {
        match self.obj.public_url() {
            Ok(url) => Ok(url),
            Err(err) => Err(napi::Error::new(
                napi::Status::GenericFailure,
                err.to_string(),
            )),
        }
    }
}

/// An upload in progress, fed one chunk at a time.
#[napi]
pub struct UploadStream {
    state: Arc<tokio::sync::Mutex<UploadState>>,
}

#[napi]
impl UploadStream {
    /// Writes a chunk, waiting while the upload's buffer is full. Returns the
    /// upload's error if it has failed; the upload is then over.
    #[napi(ts_return_type = "null | Promise<TypedObjectError | null>")]
    pub fn write(&self, env: Env, chunk: Buffer) -> napi::Result<Option<JsObject>> {
        let mut remaining = &chunk[..];
        let mut guard = self.state.clone().try_lock_owned().ok();
        if guard
            .as_mut()
            .is_some_and(|state| state.write_buffered(&mut remaining))
        {
            return Ok(None);
        }

        // Hold the lock across a partial write so another chunk cannot
        // interleave. Keep the original Buffer alive until the suffix is sent.
        let offset = chunk.len() - remaining.len();
        let state = self.state.clone();
        env.spawn_future(async move {
            let mut state = match guard {
                Some(guard) => guard,
                None => state.lock_owned().await,
            };
            Ok(state
                .write(&chunk[offset..])
                .await
                .err()
                .map(TypedObjectError::from))
        })
        .map(Some)
    }

    /// Ends the data and waits for the object to be stored.
    #[napi]
    pub async fn finish(&self) -> napi::Either<ObjectAttrs, TypedObjectError> {
        match self.state.lock().await.finish().await {
            Ok(attrs) => napi::Either::A(attrs.into()),
            Err(err) => napi::Either::B(err.into()),
        }
    }

    /// Abandons the upload without storing anything.
    #[napi]
    pub async fn abort(&self) {
        self.state.lock().await.abort().await;
    }
}

struct UploadState {
    writer: Option<core::UploadWriter>,
    buffered_writes: usize,
    task: tokio::task::JoinHandle<Result<core::ObjectAttrs, core::Error>>,
    finished: bool,
}

impl UploadState {
    fn new(
        writer: core::UploadWriter,
        task: tokio::task::JoinHandle<Result<core::ObjectAttrs, core::Error>>,
    ) -> Self {
        Self {
            writer: Some(writer),
            buffered_writes: 0,
            task,
            finished: false,
        }
    }

    /// Advance the slice by what fits now. A full or broken pipe takes
    /// the async path, which waits for space or reports the provider's error.
    fn write_buffered(&mut self, data: &mut &[u8]) -> bool {
        // Awaiting an immediate result only runs microtasks. Periodically
        // yield to the event loop even when the producer never suspends.
        if self.buffered_writes >= 64 || data.len() > UPLOAD_BUFFER_SIZE {
            return false;
        }
        let Some(writer) = self.writer.as_mut() else {
            return false;
        };
        if matches!(writer.write_all_buf(data).now_or_never(), Some(Ok(()))) {
            self.buffered_writes += 1;
            return true;
        }
        false
    }

    async fn write(&mut self, data: &[u8]) -> Result<(), core::Error> {
        self.buffered_writes = 0;
        let Some(writer) = self.writer.as_mut() else {
            return Err(upload_closed());
        };
        if let Err(err) = writer.write_all(data).await {
            // The upload stopped reading: report why, rather than the pipe's
            // broken-pipe error.
            self.writer = None;
            return match self.join().await {
                Err(err) => Err(err),
                Ok(_) => Err(core::Error::Other(err.into())),
            };
        }
        Ok(())
    }

    async fn finish(&mut self) -> Result<core::ObjectAttrs, core::Error> {
        // Finishing the writer is the end of the data.
        if let Some(writer) = self.writer.take() {
            writer.finish();
        }
        self.join().await
    }

    async fn abort(&mut self) {
        // The writer, dropped unfinished, fails the upload, should any of its
        // tasks still be reading: aborting this one does not stop the others
        // (the provider's own, the HTTP connection's) at once.
        self.task.abort();
        if !self.finished {
            let _ = (&mut self.task).await;
            self.finished = true;
        }
        self.writer = None;
    }

    async fn join(&mut self) -> Result<core::ObjectAttrs, core::Error> {
        if self.finished {
            return Err(upload_closed());
        }
        let res = (&mut self.task).await;
        self.finished = true;
        match res {
            Ok(res) => res,
            Err(err) if err.is_cancelled() => Err(upload_closed()),
            Err(err) => Err(core::Error::Internal(anyhow::anyhow!(
                "upload failed: {err}"
            ))),
        }
    }
}

impl Drop for UploadState {
    fn drop(&mut self) {
        // An upload dropped unfinished stores nothing: its writer, dropped
        // unfinished, fails it. Abort it too, as `abort` does.
        self.task.abort();
    }
}

fn upload_closed() -> core::Error {
    core::Error::Other(anyhow::anyhow!("upload is closed"))
}

/// What a download's response says of the object being read.
#[napi(object)]
#[derive(Debug, Clone)]
pub struct DownloadInfo {
    /// With `version`, the revision the bytes are of.
    pub etag: String,
    pub version: Option<String>,
    /// The size of the whole object, also when a range of it is read.
    pub size: i64,
    pub content_type: Option<String>,
    /// Milliseconds since the Unix epoch.
    pub last_modified: Option<f64>,
}

impl From<&core::DownloadInfo> for DownloadInfo {
    fn from(value: &core::DownloadInfo) -> Self {
        Self {
            etag: value.revision.etag().to_owned(),
            version: value.revision.version().map(str::to_owned),
            size: value.size as i64,
            content_type: value.content_type.clone(),
            last_modified: value.last_modified.map(time_to_millis),
        }
    }
}

/// A download under way: what the provider said of the object, and its
/// bytes, read whole or one chunk at a time.
#[napi]
pub struct Download {
    info: core::DownloadInfo,
    length: u64,
    stream: tokio::sync::Mutex<Option<core::DownloadStream>>,
}

#[napi]
impl Download {
    #[napi(getter)]
    pub fn info(&self) -> DownloadInfo {
        (&self.info).into()
    }

    /// The rest of the download, in one piece. It closes the download.
    #[napi]
    pub async fn bytes(&self) -> napi::Either<Buffer, TypedObjectError> {
        let Some(stream) = self.stream.lock().await.take() else {
            return napi::Either::B(
                core::Error::Other(anyhow::anyhow!("download is closed")).into(),
            );
        };
        let download = core::Download {
            info: self.info.clone(),
            length: self.length,
            stream,
        };
        match download.bytes().await {
            Ok(bytes) => napi::Either::A(bytes.into()),
            Err(err) => napi::Either::B(err.into()),
        }
    }

    /// The next chunk, or null at the end. The download closes at the end
    /// and on an error.
    #[napi(ts_return_type = "Promise<Buffer | null | TypedObjectError>")]
    pub async fn next(&self) -> napi::Either<Option<Buffer>, TypedObjectError> {
        use futures::StreamExt;
        let mut guard = self.stream.lock().await;
        let Some(stream) = guard.as_mut() else {
            return napi::Either::A(None);
        };
        match stream.next().await {
            Some(Ok(chunk)) => napi::Either::A(Some(Vec::from(chunk).into())),
            Some(Err(err)) => {
                guard.take();
                napi::Either::B(err.into())
            }
            None => {
                guard.take();
                napi::Either::A(None)
            }
        }
    }

    /// Stops the download, which ends its span.
    #[napi]
    pub async fn close(&self) {
        self.stream.lock().await.take();
    }
}

#[napi(object)]
#[derive(Debug, Clone)]
pub struct ObjectAttrs {
    pub name: String,
    pub version: Option<String>,
    pub size: i64,
    pub content_type: Option<String>,
    pub etag: String,
    pub cache_control: Option<String>,
    pub content_disposition: Option<String>,
    pub metadata: HashMap<String, String>,
    /// Milliseconds since the Unix epoch.
    pub last_modified: Option<f64>,
    #[napi(ts_type = "'standard' | 'infrequent' | 'cold' | 'auto'")]
    pub storage_class: Option<String>,
    /// Milliseconds since the Unix epoch.
    pub retain_until: Option<f64>,
}

impl From<core::ObjectAttrs> for ObjectAttrs {
    fn from(value: core::ObjectAttrs) -> Self {
        Self {
            name: value.name,
            version: value.version,
            size: value.size as i64,
            content_type: value.content_type,
            etag: value.etag,
            cache_control: value.cache_control,
            content_disposition: value.content_disposition,
            metadata: value.metadata.into_iter().collect(),
            last_modified: value.last_modified.map(time_to_millis),
            storage_class: value.storage_class.map(|c| class_name(c).to_owned()),
            retain_until: value.retain_until.map(time_to_millis),
        }
    }
}

#[napi(object)]
#[derive(Debug, Clone)]
pub struct ListEntry {
    pub name: String,
    pub size: i64,
    pub etag: String,
    /// Milliseconds since the Unix epoch. None for a prefix.
    pub last_modified: Option<f64>,
    /// A common prefix of a delimited listing rather than an object.
    pub is_prefix: bool,
}

impl From<core::ListEntry> for ListEntry {
    fn from(value: core::ListEntry) -> Self {
        Self {
            name: value.name,
            size: value.size as i64,
            etag: value.etag,
            last_modified: value.last_modified.map(time_to_millis),
            is_prefix: value.is_prefix,
        }
    }
}

#[napi(object)]
#[derive(Debug, Clone)]
pub struct ObjectVersion {
    pub name: String,
    pub version: Option<String>,
    pub size: i64,
    pub etag: String,
    pub latest: bool,
    /// Milliseconds since the Unix epoch.
    pub last_modified: Option<f64>,
}

impl From<core::ObjectVersion> for ObjectVersion {
    fn from(value: core::ObjectVersion) -> Self {
        Self {
            name: value.name,
            version: value.version,
            size: value.size as i64,
            etag: value.etag,
            latest: value.latest,
            last_modified: value.last_modified.map(time_to_millis),
        }
    }
}

/// One revision of an object, for an `ifMatch` precondition.
#[napi(object)]
#[derive(Debug, Default, Clone)]
pub struct Revision {
    pub etag: String,
    pub version: Option<String>,
}

impl From<Revision> for core::Revision {
    fn from(value: Revision) -> Self {
        core::Revision::from_parts(value.etag, value.version)
    }
}

#[napi(object)]
#[derive(Debug, Default)]
pub struct UploadOptions {
    pub content_type: Option<String>,
    pub cache_control: Option<String>,
    pub content_disposition: Option<String>,
    pub metadata: Option<HashMap<String, String>>,
    pub storage_class: Option<String>,
    /// Milliseconds since the Unix epoch.
    pub retain_until: Option<f64>,
    pub preconditions: Option<UploadPreconditions>,
}

#[napi(object)]
#[derive(Debug, Default)]
pub struct UploadPreconditions {
    pub not_exists: Option<bool>,
    pub if_match: Option<Revision>,
}

impl TryFrom<UploadOptions> for core::UploadOptions {
    type Error = core::Error;

    fn try_from(value: UploadOptions) -> Result<Self, core::Error> {
        Ok(Self {
            content_type: value.content_type,
            cache_control: value.cache_control,
            content_disposition: value.content_disposition,
            metadata: metadata(value.metadata),
            storage_class: value
                .storage_class
                .as_deref()
                .map(parse_class)
                .transpose()?,
            retain_until: value.retain_until.map(time_from_millis).transpose()?,
            preconditions: value.preconditions.map(Into::into),
        })
    }
}

impl From<UploadPreconditions> for core::UploadPreconditions {
    fn from(value: UploadPreconditions) -> Self {
        Self {
            not_exists: value.not_exists,
            if_match: value.if_match.map(Into::into),
        }
    }
}

/// Unset fields stay as they are, and `""` clears one (a cleared content type
/// is `application/octet-stream`). `metadata` replaces the whole map.
#[napi(object)]
#[derive(Debug, Default)]
pub struct UpdateAttrs {
    pub content_type: Option<String>,
    pub cache_control: Option<String>,
    pub content_disposition: Option<String>,
    pub metadata: Option<HashMap<String, String>>,
}

impl From<UpdateAttrs> for core::UpdateAttrs {
    fn from(value: UpdateAttrs) -> Self {
        Self {
            content_type: value.content_type,
            cache_control: value.cache_control,
            content_disposition: value.content_disposition,
            metadata: value.metadata.map(|m| m.into_iter().collect()),
        }
    }
}

#[napi(object)]
#[derive(Debug, Default)]
pub struct UpdateAttrsOptions {
    pub version: Option<String>,
    pub if_match: Option<Revision>,
}

impl From<UpdateAttrsOptions> for core::UpdateAttrsOptions {
    fn from(value: UpdateAttrsOptions) -> Self {
        Self {
            version: value.version,
            if_match: value.if_match.map(Into::into),
        }
    }
}

#[napi(object)]
#[derive(Debug, Default)]
pub struct ExtendRetentionOptions {
    pub version: Option<String>,
}

impl From<ExtendRetentionOptions> for core::ExtendRetentionOptions {
    fn from(value: ExtendRetentionOptions) -> Self {
        Self {
            version: value.version,
        }
    }
}

#[napi]
pub enum ObjectErrorKind {
    NotFound,
    PreconditionFailed,
    InvalidArgument,
    Other,
    Internal,
    Retained,
}

#[napi]
pub struct TypedObjectError {
    pub kind: ObjectErrorKind,
    pub message: String,
}

impl From<core::Error> for TypedObjectError {
    fn from(value: core::Error) -> Self {
        let kind = match &value {
            core::Error::NotFound => ObjectErrorKind::NotFound,
            core::Error::PreconditionFailed => ObjectErrorKind::PreconditionFailed,
            core::Error::Retained => ObjectErrorKind::Retained,
            core::Error::InvalidArgument(_) => ObjectErrorKind::InvalidArgument,
            core::Error::Internal(_) => ObjectErrorKind::Internal,
            core::Error::Other(_) => ObjectErrorKind::Other,
        };
        Self {
            kind,
            message: value.to_string(),
        }
    }
}

#[napi]
pub struct ListIterator {
    stream: tokio::sync::Mutex<Option<core::ListIterator>>,
}

#[napi]
impl ListIterator {
    fn new(stream: core::ListIterator) -> Self {
        Self {
            stream: tokio::sync::Mutex::new(Some(stream)),
        }
    }

    #[napi]
    pub fn next_buffered(&self) -> Option<ListEntry> {
        self.stream
            .try_lock()
            .ok()?
            .as_mut()?
            .next_buffered()
            .map(Into::into)
    }

    #[napi(ts_return_type = "Promise<ListEntry | null | TypedObjectError>")]
    pub async fn next(&self) -> napi::Result<napi::Either<Option<ListEntry>, TypedObjectError>> {
        let mut stream = self.stream.lock().await;
        let Some(stream) = stream.as_mut() else {
            return Err(iterator_closed());
        };
        Ok(match stream.next().await {
            Some(Ok(entry)) => napi::Either::A(Some(entry.into())),
            Some(Err(err)) => napi::Either::B(err.into()),
            None => napi::Either::A(None),
        })
    }

    #[napi]
    pub fn mark_done(&mut self) {
        self.stream.get_mut().take();
    }
}

#[napi]
pub struct VersionIterator {
    stream: tokio::sync::Mutex<Option<core::VersionIterator>>,
}

#[napi]
impl VersionIterator {
    fn new(stream: core::VersionIterator) -> Self {
        Self {
            stream: tokio::sync::Mutex::new(Some(stream)),
        }
    }

    #[napi]
    pub fn next_buffered(&self) -> Option<ObjectVersion> {
        self.stream
            .try_lock()
            .ok()?
            .as_mut()?
            .next_buffered()
            .map(Into::into)
    }

    #[napi(ts_return_type = "Promise<ObjectVersion | null | TypedObjectError>")]
    pub async fn next(
        &self,
    ) -> napi::Result<napi::Either<Option<ObjectVersion>, TypedObjectError>> {
        let mut stream = self.stream.lock().await;
        let Some(stream) = stream.as_mut() else {
            return Err(iterator_closed());
        };
        Ok(match stream.next().await {
            Some(Ok(version)) => napi::Either::A(Some(version.into())),
            Some(Err(err)) => napi::Either::B(err.into()),
            None => napi::Either::A(None),
        })
    }

    #[napi]
    pub fn mark_done(&mut self) {
        self.stream.get_mut().take();
    }
}

fn iterator_closed() -> napi::Error {
    napi::Error::new(napi::Status::GenericFailure, "iterator is closed")
}

#[napi(object)]
#[derive(Debug, Default)]
pub struct ExistsOptions {
    pub version: Option<String>,
}

#[napi(object)]
#[derive(Debug, Default)]
pub struct AttrsOptions {
    pub version: Option<String>,
}

#[napi(object)]
#[derive(Debug, Default)]
pub struct UploadUrlOptions {
    pub ttl: Option<i64>,
}

#[napi(object)]
#[derive(Debug, Default)]
pub struct SignedUploadUrl {
    pub url: String,
}

#[napi(object)]
#[derive(Debug, Default)]
pub struct DownloadUrlOptions {
    pub ttl: Option<i64>,
}

#[napi(object)]
#[derive(Debug, Default)]
pub struct SignedDownloadUrl {
    pub url: String,
}

#[napi(object)]
#[derive(Debug, Default)]
pub struct DeleteOptions {
    pub version: Option<String>,
    pub if_match: Option<Revision>,
}

/// `length` bytes from `offset` (to the end of the object without a
/// length), or the object's last `last` bytes.
#[napi(object)]
#[derive(Debug, Default)]
pub struct ByteRange {
    pub offset: Option<i64>,
    pub length: Option<i64>,
    pub last: Option<i64>,
}

#[napi(object)]
#[derive(Debug, Default)]
pub struct DownloadOptions {
    pub version: Option<String>,
    pub range: Option<ByteRange>,
}

#[napi(object)]
#[derive(Debug, Default)]
pub struct ListOptions {
    pub prefix: Option<String>,
    pub limit: Option<i64>,
    pub delimiter: Option<String>,
}

impl From<DownloadOptions> for core::DownloadOptions {
    fn from(value: DownloadOptions) -> Self {
        Self {
            version: value.version,
            range: value.range.map(Into::into),
        }
    }
}

impl From<ByteRange> for core::ByteRange {
    fn from(value: ByteRange) -> Self {
        // JS numbers are unchecked; clamp rather than wrap on the cast. A zero
        // length is left intact so the core rejects it with InvalidArgument.
        match value.last {
            Some(last) => core::ByteRange::last(last.max(0) as u64),
            None => core::ByteRange::from(
                value.offset.unwrap_or(0).max(0) as u64,
                value.length.map(|n| n.max(0) as u64),
            ),
        }
    }
}

impl From<DeleteOptions> for core::DeleteOptions {
    fn from(value: DeleteOptions) -> Self {
        Self {
            version: value.version,
            if_match: value.if_match.map(Into::into),
        }
    }
}

impl From<ExistsOptions> for core::ExistsOptions {
    fn from(value: ExistsOptions) -> Self {
        Self {
            version: value.version,
        }
    }
}

impl From<AttrsOptions> for core::AttrsOptions {
    fn from(value: AttrsOptions) -> Self {
        Self {
            version: value.version,
        }
    }
}

impl From<UploadUrlOptions> for core::UploadUrlOptions {
    fn from(value: UploadUrlOptions) -> Self {
        Self {
            ttl: Duration::from_secs(value.ttl.map(|v| v as u64).unwrap_or(3600)),
        }
    }
}

impl From<DownloadUrlOptions> for core::DownloadUrlOptions {
    fn from(value: DownloadUrlOptions) -> Self {
        Self {
            ttl: Duration::from_secs(value.ttl.map(|v| v as u64).unwrap_or(3600)),
        }
    }
}

impl From<ListOptions> for core::ListOptions {
    fn from(value: ListOptions) -> Self {
        Self {
            prefix: value.prefix,
            limit: value.limit.map(|v| v.max(0) as u64),
            delimiter: value.delimiter,
        }
    }
}

fn metadata(value: Option<HashMap<String, String>>) -> BTreeMap<String, String> {
    value.unwrap_or_default().into_iter().collect()
}

fn invalid(message: impl Into<Cow<'static, str>>) -> core::Error {
    core::Error::InvalidArgument(message.into())
}

/// The class a JS string names. `auto` goes on to the core, which refuses
/// it for an object, so every SDK says the same.
fn parse_class(name: &str) -> Result<core::StorageClass, core::Error> {
    match name {
        "standard" => Ok(core::StorageClass::Standard),
        "infrequent" => Ok(core::StorageClass::Infrequent),
        "cold" => Ok(core::StorageClass::Cold),
        "auto" => Ok(core::StorageClass::Auto),
        other => Err(invalid(format!(
            "unknown storage class {other:?}; expected \"standard\", \"infrequent\", or \"cold\""
        ))),
    }
}

fn class_name(class: core::StorageClass) -> &'static str {
    match class {
        core::StorageClass::Standard => "standard",
        core::StorageClass::Infrequent => "infrequent",
        core::StorageClass::Cold => "cold",
        core::StorageClass::Auto => "auto",
    }
}

/// Milliseconds since the Unix epoch, as a JS `Date` holds them.
fn time_to_millis(time: SystemTime) -> f64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(after) => after.as_millis() as f64,
        Err(before) => -(before.duration().as_millis() as f64),
    }
}

fn time_from_millis(millis: f64) -> Result<SystemTime, core::Error> {
    // A JS Date holds at most 8.64e15 milliseconds either way.
    if !millis.is_finite() || millis.abs() > 8.64e15 {
        return Err(invalid("not a valid date"));
    }
    let offset = Duration::from_millis(millis.abs() as u64);
    let time = if millis >= 0.0 {
        UNIX_EPOCH.checked_add(offset)
    } else {
        UNIX_EPOCH.checked_sub(offset)
    };
    time.ok_or_else(|| invalid("not a valid date"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[test]
    fn upload_options_map_every_field() {
        let opts = core::UploadOptions::try_from(UploadOptions {
            content_type: Some("text/plain".into()),
            cache_control: Some("no-store".into()),
            content_disposition: Some("inline".into()),
            metadata: Some(HashMap::from([("owner".into(), "42".into())])),
            storage_class: Some("cold".into()),
            retain_until: Some(1_000.0),
            preconditions: Some(UploadPreconditions {
                not_exists: None,
                if_match: Some(Revision {
                    etag: "e".into(),
                    version: Some("7".into()),
                }),
            }),
        })
        .unwrap();
        assert_eq!(opts.content_type.as_deref(), Some("text/plain"));
        assert_eq!(opts.cache_control.as_deref(), Some("no-store"));
        assert_eq!(opts.content_disposition.as_deref(), Some("inline"));
        assert_eq!(opts.metadata.get("owner").map(String::as_str), Some("42"));
        assert_eq!(opts.storage_class, Some(core::StorageClass::Cold));
        assert_eq!(opts.retain_until, Some(UNIX_EPOCH + Duration::from_secs(1)));
        assert_eq!(
            opts.preconditions.unwrap().if_match,
            Some(core::Revision::from_parts("e".into(), Some("7".into())))
        );
    }

    #[test]
    fn an_unknown_storage_class_is_an_invalid_argument() {
        let err = core::UploadOptions::try_from(UploadOptions {
            storage_class: Some("glacier".into()),
            ..Default::default()
        })
        .unwrap_err();
        assert!(matches!(err, core::Error::InvalidArgument(ref m) if m.contains("glacier")));
        // `auto` reaches the core, which says why an object can't have it.
        let opts = core::UploadOptions::try_from(UploadOptions {
            storage_class: Some("auto".into()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(opts.storage_class, Some(core::StorageClass::Auto));
    }

    #[test]
    fn update_attrs_leave_unset_fields_unset() {
        let attrs = core::UpdateAttrs::from(UpdateAttrs {
            cache_control: Some(String::new()),
            ..Default::default()
        });
        assert_eq!(attrs.cache_control.as_deref(), Some(""));
        assert_eq!(attrs.content_type, None);
        assert_eq!(attrs.metadata, None);
        let cleared = core::UpdateAttrs::from(UpdateAttrs {
            metadata: Some(HashMap::new()),
            ..Default::default()
        });
        assert_eq!(cleared.metadata, Some(BTreeMap::new()));
    }

    #[test]
    fn dates_cross_as_milliseconds() {
        for millis in [0.0, 1_730_000_000_123.0, -86_400_000.0] {
            assert_eq!(time_to_millis(time_from_millis(millis).unwrap()), millis);
        }
        for bad in [f64::NAN, f64::INFINITY, 9e15] {
            assert!(matches!(
                time_from_millis(bad),
                Err(core::Error::InvalidArgument(_))
            ));
        }
    }

    #[test]
    fn retained_has_its_own_kind_and_invalid_argument_its_message() {
        let retained = TypedObjectError::from(core::Error::Retained);
        assert!(matches!(retained.kind, ObjectErrorKind::Retained));
        let invalid = TypedObjectError::from(invalid("metadata is 3.1 KiB"));
        assert!(matches!(invalid.kind, ObjectErrorKind::InvalidArgument));
        assert!(invalid.message.contains("metadata is 3.1 KiB"));
    }

    #[tokio::test]
    async fn a_partial_write_resumes_after_the_buffered_bytes() {
        let (writer, mut reader) = core::upload_pipe(4);
        let mut state = UploadState::new(writer, tokio::spawn(std::future::pending()));
        assert!(state.write_buffered(&mut &b"ab"[..]));
        let mut chunk = &b"cdef"[..];
        assert!(!state.write_buffered(&mut chunk));
        assert_eq!(chunk, b"ef");
        // The pipe is now full. A retry must leave the entire suffix.
        assert!(!state.write_buffered(&mut chunk));
        assert_eq!(chunk, b"ef");

        let mut received = [0; 6];
        let (write, read) = tokio::join!(state.write(chunk), reader.read_exact(&mut received));
        write.unwrap();
        read.unwrap();
        assert_eq!(&received, b"abcdef");
    }

    #[tokio::test]
    async fn tiny_writes_periodically_take_the_async_path() {
        let (writer, _reader) = core::upload_pipe(UPLOAD_BUFFER_SIZE);
        let mut state = UploadState::new(writer, tokio::spawn(std::future::pending()));
        for _ in 0..64 {
            assert!(state.write_buffered(&mut &b"x"[..]));
        }
        let mut next = &b"y"[..];
        assert!(!state.write_buffered(&mut next));
        assert_eq!(next, b"y");
        state.write(next).await.unwrap();
        assert!(state.write_buffered(&mut &b"z"[..]));
    }

    #[tokio::test]
    async fn a_closed_pipe_preserves_the_provider_error() {
        let (writer, reader) = core::upload_pipe(4);
        drop(reader);
        let task = tokio::spawn(async { Err(core::Error::PreconditionFailed) });
        let mut state = UploadState::new(writer, task);
        let mut chunk = &b"abc"[..];
        assert!(!state.write_buffered(&mut chunk));
        assert_eq!(chunk, b"abc");
        assert!(matches!(
            state.write(chunk).await,
            Err(core::Error::PreconditionFailed)
        ));
    }

    #[tokio::test]
    async fn a_write_after_the_upload_failed_reports_its_error() {
        let (writer, mut reader) = core::upload_pipe(16);
        // An upload the provider refuses after a few bytes.
        let task = tokio::spawn(async move {
            let mut buf = [0; 4];
            reader.read_exact(&mut buf).await.ok();
            Err(core::Error::PreconditionFailed)
        });
        let mut state = UploadState::new(writer, task);
        // More than the pipe holds, so the write waits until the upload fails.
        let err = state.write(&[1; 64]).await.unwrap_err();
        assert!(matches!(err, core::Error::PreconditionFailed));
        assert!(state.write(&[1]).await.is_err());
        assert!(state.finish().await.is_err());
    }

    #[tokio::test]
    async fn abort_does_not_end_the_data() {
        let (writer, mut reader) = core::upload_pipe(16);
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let mut all = Vec::new();
            // The end of the data is what would store the object.
            reader.read_to_end(&mut all).await.ok();
            let _ = tx.send(all);
            Err(core::Error::NotFound)
        });
        let mut state = UploadState::new(writer, task);
        state.write(b"abc").await.unwrap();
        state.abort().await;
        assert!(rx.try_recv().is_err(), "the upload saw the end of the data");
        assert!(state.finish().await.is_err());
    }

    #[tokio::test]
    async fn abort_fails_the_data_for_a_reader_it_does_not_stop() {
        let (writer, mut reader) = core::upload_pipe(16);
        // Read in a task of its own, as an HTTP connection reads a request's
        // body: aborting the upload's task does not stop it.
        let reading = tokio::spawn(async move { reader.read_to_end(&mut Vec::new()).await });
        let task = tokio::spawn(std::future::pending());
        let mut state = UploadState::new(writer, task);
        state.write(b"abc").await.unwrap();
        state.abort().await;
        assert!(
            reading.await.unwrap().is_err(),
            "the reader took the abort for the end of the data"
        );
    }

    #[tokio::test]
    async fn finish_ends_the_data_and_returns_the_upload() {
        let (writer, mut reader) = core::upload_pipe(16);
        let task = tokio::spawn(async move {
            let mut all = Vec::new();
            reader.read_to_end(&mut all).await.unwrap();
            Ok(core::ObjectAttrs {
                name: "o".into(),
                version: None,
                size: all.len() as u64,
                content_type: None,
                etag: String::new(),
                cache_control: None,
                content_disposition: None,
                metadata: BTreeMap::new(),
                last_modified: None,
                storage_class: None,
                retain_until: None,
            })
        });
        let mut state = UploadState::new(writer, task);
        for _ in 0..10 {
            state.write(&[7; 10]).await.unwrap();
        }
        assert_eq!(state.finish().await.unwrap().size, 100);
    }
}
