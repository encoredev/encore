//! Python object-storage bindings.
//! Storage I/O returns asyncio-compatible awaitables.

use bytes::Bytes;
use chrono::{DateTime, Utc};
use encore_sdk_core::objects as core;
use futures::{FutureExt as _, StreamExt};
use pyo3::prelude::*;
use pyo3::types::PyBytes;
use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

use crate::aio::future_into_py;
use crate::error::EncoreError;
use crate::telemetry::parent_context;
use encore_sdk_core::telemetry::opentelemetry::trace::FutureExt as _;

const DEFAULT_URL_TTL_SECONDS: u64 = 3600;
const MAX_URL_TTL_SECONDS: u64 = 604800;

// Storage exceptions.

pyo3::create_exception!(_encore_runtime, ObjectsError, EncoreError);
pyo3::create_exception!(_encore_runtime, ObjectNotFound, ObjectsError);
pyo3::create_exception!(_encore_runtime, PreconditionFailed, ObjectsError);
pyo3::create_exception!(_encore_runtime, InvalidArgument, ObjectsError);
pyo3::create_exception!(_encore_runtime, ObjectRetained, ObjectsError);

// Binding types.

#[pyclass]
pub struct Bucket {
    bucket: Arc<core::Bucket>,
}

#[pyclass]
pub struct BucketObject {
    object: Arc<core::Object>,
}

#[pyclass]
pub struct ListIterator {
    stream: Arc<tokio::sync::Mutex<Option<core::ListIterator>>>,
}

#[pyclass]
pub struct VersionIterator {
    stream: Arc<tokio::sync::Mutex<Option<core::VersionIterator>>>,
}

// Keep each Python-to-Rust write and the pipe independently bounded.
const UPLOAD_BUFFER_SIZE: usize = 64 * 1024;

#[pyclass]
pub struct UploadStream {
    state: Arc<tokio::sync::Mutex<UploadState>>,
}

struct UploadState {
    writer: Option<core::UploadWriter>,
    buffered_writes: usize,
    task: tokio::task::JoinHandle<Result<core::ObjectAttrs, core::Error>>,
    finished: bool,
}

impl UploadState {
    /// Write what fits immediately. `write_all_buf` advances the slice even
    /// if the pipe fills partway through, leaving only the unwritten suffix.
    fn write_buffered(&mut self, data: &mut &[u8]) -> bool {
        // A producer can yield tiny chunks without suspending. Periodically
        // take the async path so the event loop can run and cancel it.
        if self.buffered_writes >= 64 {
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
}

impl Drop for UploadState {
    fn drop(&mut self) {
        // The writer, dropped unfinished, fails the upload if it is still
        // reading; aborting it too stops it sooner.
        self.task.abort();
    }
}

/// A download under way: what the provider said of the object, and its
/// bytes, read whole (`read`) or as they arrive (`next`).
#[pyclass]
pub struct Download {
    info: core::DownloadInfo,
    /// How many bytes the download yields: what `read` sizes its buffer by.
    length: u64,
    stream: Arc<tokio::sync::Mutex<Option<DownloadStream>>>,
}

#[pyclass(get_all)]
pub struct ObjectAttrs {
    pub name: String,
    pub version: Option<String>,
    pub size: u64,
    pub content_type: Option<String>,
    pub etag: String,
    pub cache_control: Option<String>,
    pub content_disposition: Option<String>,
    pub metadata: BTreeMap<String, String>,
    /// When this version was written, in UTC; `None` if the provider didn't
    /// say.
    pub last_modified: Option<DateTime<Utc>>,
    /// `standard`, `infrequent`, `cold` or `auto`; `None` for a class Encore
    /// doesn't model.
    pub storage_class: Option<&'static str>,
    /// The object's own retain-until time, in UTC, if it has one.
    pub retain_until: Option<DateTime<Utc>>,
}

#[pyclass(get_all)]
pub struct ListEntry {
    pub name: String,
    pub size: u64,
    pub etag: String,
    /// When the object was written, in UTC; `None` for a prefix, or if the
    /// provider didn't say.
    pub last_modified: Option<DateTime<Utc>>,
    pub is_prefix: bool,
}

#[pyclass(get_all)]
pub struct ObjectVersion {
    pub name: String,
    pub version: Option<String>,
    pub size: u64,
    pub etag: String,
    pub latest: bool,
    /// When the version was written, in UTC; `None` if the provider didn't
    /// say.
    pub last_modified: Option<DateTime<Utc>>,
}

#[pyclass(from_py_object)]
#[derive(Debug, Default, Clone)]
pub struct ListOptions {
    pub prefix: Option<String>,
    pub limit: Option<u64>,
    pub delimiter: Option<String>,
}

#[pyclass(from_py_object)]
#[derive(Debug, Default, Clone)]
pub struct AttrsOptions {
    pub version: Option<String>,
}

#[pyclass(from_py_object)]
#[derive(Debug, Default, Clone)]
pub struct ExistsOptions {
    pub version: Option<String>,
}

#[pyclass(from_py_object)]
#[derive(Debug, Default, Clone)]
pub struct UploadOptions {
    pub content_type: Option<String>,
    pub cache_control: Option<String>,
    pub content_disposition: Option<String>,
    pub metadata: BTreeMap<String, String>,
    pub storage_class: Option<core::StorageClass>,
    pub retain_until: Option<DateTime<Utc>>,
    pub preconditions: Option<UploadPreconditions>,
}

#[pyclass(from_py_object)]
#[derive(Debug, Default, Clone)]
pub struct UploadPreconditions {
    pub not_exists: Option<bool>,
    pub if_match: Option<Revision>,
}

/// One revision of an object, for an `if_match` precondition. Two are equal
/// when they name the same revision, as the core has it: by version where
/// both have one, by ETag otherwise. That is no equivalence a hash can
/// follow, so a revision is unhashable.
#[pyclass(from_py_object, eq)]
#[derive(Debug, Clone)]
pub struct Revision {
    pub etag: String,
    pub version: Option<String>,
}

impl PartialEq for Revision {
    fn eq(&self, other: &Self) -> bool {
        core::Revision::from(self.clone()) == core::Revision::from(other.clone())
    }
}

#[pyclass(from_py_object)]
#[derive(Debug, Default, Clone)]
pub struct UpdateAttrs {
    pub content_type: Option<String>,
    pub cache_control: Option<String>,
    pub content_disposition: Option<String>,
    pub metadata: Option<BTreeMap<String, String>>,
}

#[pyclass(from_py_object)]
#[derive(Debug, Default, Clone)]
pub struct UpdateAttrsOptions {
    pub version: Option<String>,
    pub if_match: Option<Revision>,
}

#[pyclass(from_py_object)]
#[derive(Debug, Default, Clone)]
pub struct ExtendRetentionOptions {
    pub version: Option<String>,
}

#[pyclass(from_py_object)]
#[derive(Debug, Default, Clone)]
pub struct DownloadOptions {
    pub version: Option<String>,
    pub range: Option<ByteRange>,
}

/// `length` bytes from `offset` (to the end of the object for `None`), or
/// with `last`, the object's last so many bytes.
#[pyclass(from_py_object)]
#[derive(Debug, Clone)]
pub struct ByteRange {
    pub offset: u64,
    pub length: Option<u64>,
    pub last: Option<u64>,
}

#[pyclass(from_py_object)]
#[derive(Debug, Default, Clone)]
pub struct DeleteOptions {
    pub version: Option<String>,
    pub if_match: Option<Revision>,
}

#[pyclass(from_py_object)]
#[derive(Debug, Default, Clone)]
pub struct UploadUrlOptions {
    pub ttl: Option<u64>,
}

#[pyclass(from_py_object)]
#[derive(Debug, Default, Clone)]
pub struct DownloadUrlOptions {
    pub ttl: Option<u64>,
}

// Constructors and Python methods.

impl Bucket {
    pub(crate) fn new(bucket: core::Bucket) -> Self {
        Self {
            bucket: Arc::new(bucket),
        }
    }
}

#[pymethods]
impl Bucket {
    #[pyo3(signature = (name) -> "BucketObject")]
    fn object(&self, name: String) -> BucketObject {
        BucketObject::new(self.bucket.object(name))
    }

    #[pyo3(signature = (options=None, source=None) -> "typing.Awaitable[ListIterator]")]
    fn list<'py>(
        &self,
        py: Python<'py>,
        options: Option<ListOptions>,
        source: Option<&[u8]>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let parent = parent_context(source);
        let options = options.unwrap_or_default().into();
        let bucket = self.bucket.clone();
        future_into_py(
            py,
            async move {
                let stream = bucket.list(options).await.map_err(to_pyerr)?;
                Ok(ListIterator::new(stream))
            }
            .with_context(parent),
        )
    }

    /// Every stored version of the objects matching `options`, sorted by
    /// name and then newest first. A delimiter is `InvalidArgument`.
    #[pyo3(signature = (options=None, source=None) -> "typing.Awaitable[VersionIterator]")]
    fn list_versions<'py>(
        &self,
        py: Python<'py>,
        options: Option<ListOptions>,
        source: Option<&[u8]>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let parent = parent_context(source);
        let options = options.unwrap_or_default().into();
        let bucket = self.bucket.clone();
        future_into_py(
            py,
            async move {
                let stream = bucket.list_versions(options).await.map_err(to_pyerr)?;
                Ok(VersionIterator {
                    stream: Arc::new(tokio::sync::Mutex::new(Some(stream))),
                })
            }
            .with_context(parent),
        )
    }
}

impl BucketObject {
    pub(crate) fn new(object: core::Object) -> Self {
        Self {
            object: Arc::new(object),
        }
    }
}

#[pymethods]
impl BucketObject {
    #[pyo3(signature = (options=None, source=None) -> "typing.Awaitable[ObjectAttrs]")]
    fn attrs<'py>(
        &self,
        py: Python<'py>,
        options: Option<AttrsOptions>,
        source: Option<&[u8]>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let parent = parent_context(source);
        let options = options.unwrap_or_default().into();
        let object = self.object.clone();

        future_into_py(
            py,
            async move {
                let attrs = object.attrs(options).await.map_err(to_pyerr)?;
                Ok(ObjectAttrs::from(attrs))
            }
            .with_context(parent),
        )
    }

    #[pyo3(signature = (options=None, source=None) -> "typing.Awaitable[bool]")]
    fn exists<'py>(
        &self,
        py: Python<'py>,
        options: Option<ExistsOptions>,
        source: Option<&[u8]>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let parent = parent_context(source);
        let options = options.unwrap_or_default().into();
        let object = self.object.clone();

        future_into_py(
            py,
            async move { object.exists(options).await.map_err(to_pyerr) }.with_context(parent),
        )
    }

    #[pyo3(signature = (data, options=None, source=None) -> "typing.Awaitable[ObjectAttrs]")]
    fn upload<'py>(
        &self,
        py: Python<'py>,
        data: &Bound<'_, PyBytes>,
        options: Option<UploadOptions>,
        source: Option<&[u8]>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let options = options.unwrap_or_default().into();
        let cursor = std::io::Cursor::new(data.as_bytes().to_vec());

        let fut = {
            let _guard = parent_context(source).attach();
            self.object.upload(Box::new(cursor), options)
        };

        future_into_py(py, async move {
            let attrs = fut.await.map_err(to_pyerr)?;
            Ok(ObjectAttrs::from(attrs))
        })
    }

    #[pyo3(signature = (options=None, source=None) -> "UploadStream")]
    fn upload_stream(&self, options: Option<UploadOptions>, source: Option<&[u8]>) -> UploadStream {
        let (writer, reader) = core::upload_pipe(UPLOAD_BUFFER_SIZE);
        let fut = {
            let _guard = parent_context(source).attach();
            self.object
                .upload(Box::new(reader), options.unwrap_or_default().into())
        };
        UploadStream {
            state: Arc::new(tokio::sync::Mutex::new(UploadState {
                writer: Some(writer),
                buffered_writes: 0,
                task: pyo3_async_runtimes::tokio::get_runtime().spawn(fut),
                finished: false,
            })),
        }
    }

    /// Replaces the attributes given, leaving the others as they are.
    #[pyo3(signature = (attrs, options=None, source=None) -> "typing.Awaitable[ObjectAttrs]")]
    fn update_attrs<'py>(
        &self,
        py: Python<'py>,
        attrs: UpdateAttrs,
        options: Option<UpdateAttrsOptions>,
        source: Option<&[u8]>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let parent = parent_context(source);
        let attrs = attrs.into();
        let options = options.unwrap_or_default().into();
        let object = self.object.clone();
        future_into_py(
            py,
            async move {
                let attrs = object
                    .update_attrs(attrs, options)
                    .await
                    .map_err(to_pyerr)?;
                Ok(ObjectAttrs::from(attrs))
            }
            .with_context(parent),
        )
    }

    /// Keeps the object until `until` at least. An earlier time than the
    /// object's retain-until time is `InvalidArgument`.
    #[pyo3(signature = (until, options=None, source=None) -> "typing.Awaitable[ObjectAttrs]")]
    fn extend_retention<'py>(
        &self,
        py: Python<'py>,
        until: DateTime<Utc>,
        options: Option<ExtendRetentionOptions>,
        source: Option<&[u8]>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let parent = parent_context(source);
        let options = options.unwrap_or_default().into();
        let object = self.object.clone();
        future_into_py(
            py,
            async move {
                let attrs = object
                    .extend_retention(until.into(), options)
                    .await
                    .map_err(to_pyerr)?;
                Ok(ObjectAttrs::from(attrs))
            }
            .with_context(parent),
        )
    }

    /// Begins a download: resolves once the provider has answered, with what
    /// it says of the object and its bytes still to come.
    #[pyo3(signature = (options=None, source=None) -> "typing.Awaitable[Download]")]
    fn download<'py>(
        &self,
        py: Python<'py>,
        options: Option<DownloadOptions>,
        source: Option<&[u8]>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let fut = {
            let _guard = parent_context(source).attach();
            self.object.download(options.unwrap_or_default().into())
        };
        future_into_py(py, async move {
            let download = fut.await.map_err(to_pyerr)?;
            Ok(Download {
                info: download.info,
                length: download.length,
                stream: Arc::new(tokio::sync::Mutex::new(Some(DownloadStream::new(
                    download.stream,
                )))),
            })
        })
    }

    #[pyo3(signature = (options=None, source=None) -> "typing.Awaitable[None]")]
    fn delete<'py>(
        &self,
        py: Python<'py>,
        options: Option<DeleteOptions>,
        source: Option<&[u8]>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let parent = parent_context(source);
        let options = options.unwrap_or_default().into();
        let object = self.object.clone();
        future_into_py(
            py,
            async move {
                object.delete(options).await.map_err(to_pyerr)?;
                Ok(())
            }
            .with_context(parent),
        )
    }

    #[pyo3(signature = (options=None, source=None) -> "typing.Awaitable[str]")]
    fn signed_upload_url<'py>(
        &self,
        py: Python<'py>,
        options: Option<UploadUrlOptions>,
        source: Option<&[u8]>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let parent = parent_context(source);
        let options = options.unwrap_or_default().try_into()?;
        let object = self.object.clone();
        future_into_py(
            py,
            async move { object.signed_upload_url(options).await.map_err(to_pyerr) }
                .with_context(parent),
        )
    }

    #[pyo3(signature = (options=None, source=None) -> "typing.Awaitable[str]")]
    fn signed_download_url<'py>(
        &self,
        py: Python<'py>,
        options: Option<DownloadUrlOptions>,
        source: Option<&[u8]>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let parent = parent_context(source);
        let options = options.unwrap_or_default().try_into()?;
        let object = self.object.clone();
        future_into_py(
            py,
            async move { object.signed_download_url(options).await.map_err(to_pyerr) }
                .with_context(parent),
        )
    }

    #[pyo3(signature = () -> "str")]
    fn public_url(&self) -> PyResult<String> {
        self.object
            .public_url()
            .map_err(|err| ObjectsError::new_err(err.to_string()))
    }
}

#[pymethods]
impl UploadStream {
    #[pyo3(signature = (data) -> "typing.Awaitable[None]")]
    fn write<'py>(
        &self,
        py: Python<'py>,
        data: &Bound<'_, PyBytes>,
    ) -> PyResult<Bound<'py, PyAny>> {
        if data.as_bytes().len() > UPLOAD_BUFFER_SIZE {
            return Err(InvalidArgument::new_err(
                "upload chunks must not exceed 65536 bytes",
            ));
        }
        let mut remaining = data.as_bytes();
        let mut guard = self.state.clone().try_lock_owned().ok();
        if guard
            .as_mut()
            .is_some_and(|state| state.write_buffered(&mut remaining))
        {
            drop(guard);
            let event_loop = pyo3_async_runtimes::tokio::get_current_loop(py)?;
            let future = event_loop.call_method0(pyo3::intern!(py, "create_future"))?;
            future.call_method1(pyo3::intern!(py, "set_result"), (py.None(),))?;
            return Ok(future);
        }

        // Keep the lock across a partial write so no other write can
        // interleave. A closed pipe takes this path for the provider's error.
        let data = remaining.to_vec();
        let state = self.state.clone();
        future_into_py(py, async move {
            let mut state = match guard {
                Some(guard) => guard,
                None => state.lock_owned().await,
            };
            state.buffered_writes = 0;
            let writer = state
                .writer
                .as_mut()
                .ok_or_else(|| ObjectsError::new_err("upload is closed"))?;
            if let Err(err) = writer.write_all(&data).await {
                state.writer.take();
                let result = (&mut state.task).await;
                state.finished = true;
                // Prefer the provider's error (e.g. a failed precondition) over
                // the pipe's incidental broken-pipe error.
                match result {
                    Ok(Err(err)) => return Err(to_pyerr(err)),
                    Err(err) => return Err(ObjectsError::new_err(err.to_string())),
                    Ok(Ok(_)) => return Err(ObjectsError::new_err(err.to_string())),
                }
            }
            Ok(())
        })
    }

    #[pyo3(signature = () -> "typing.Awaitable[ObjectAttrs]")]
    fn finish<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let state = self.state.clone();
        future_into_py(py, async move {
            let mut state = state.lock().await;
            if state.finished {
                return Err(ObjectsError::new_err("upload is closed"));
            }
            // Finishing the writer ends the data; retain the task in the state
            // so cancellation while awaiting it still permits close() to abort
            // it.
            if let Some(writer) = state.writer.take() {
                writer.finish();
            }
            let result = (&mut state.task).await;
            state.finished = true;
            let attrs = result
                .map_err(|err| ObjectsError::new_err(err.to_string()))?
                .map_err(to_pyerr)?;
            Ok(ObjectAttrs::from(attrs))
        })
    }

    #[pyo3(signature = () -> "typing.Awaitable[None]")]
    fn close<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let state = self.state.clone();
        future_into_py(py, async move {
            let mut state = state.lock().await;
            state.task.abort();
            if !state.finished {
                let _ = (&mut state.task).await;
                state.finished = true;
            }
            // Dropped unfinished, the writer fails the upload, should any of
            // its tasks still be reading.
            state.writer.take();
            Ok(())
        })
    }
}

struct DownloadStream {
    chunks: futures::stream::Peekable<core::DownloadStream>,
    started: bool,
}

impl DownloadStream {
    fn new(stream: core::DownloadStream) -> Self {
        Self {
            chunks: stream.peekable(),
            started: false,
        }
    }

    /// Combine small, available chunks in one trip to the Python event loop.
    /// Never split a provider chunk or wait for the next one to arrive.
    async fn next(&mut self) -> Option<Result<Bytes, core::Error>> {
        const MAX_BYTES: usize = 64 * 1024;
        const MAX_CHUNKS: usize = 64;

        // Hand the first chunk straight to the caller. Even a large
        // transfer may start with a short read alongside the headers.
        let chunk = self.chunks.next().await;
        if !self.started {
            self.started = true;
            return chunk;
        }
        let first = match chunk {
            Some(Ok(chunk)) if !chunk.is_empty() && chunk.len() < MAX_BYTES => chunk,
            other => return other,
        };
        let mut data = Vec::new();
        let mut remaining = MAX_BYTES - first.len();
        for _ in 1..MAX_CHUNKS {
            // Hyper can hand off HTTP/1 frames one at a time. Give the
            // connection a turn. Leave any error for the following call
            // so the caller still receives the bytes before it.
            let pinned = Pin::new(&mut self.chunks);
            let available = pinned.next_if(|item| {
                item.as_ref()
                    .is_ok_and(|b| !b.is_empty() && b.len() <= remaining)
            });
            let next = tokio::select! {
                biased;
                next = available => next,
                _ = tokio::task::yield_now() => break,
            };
            let Some(Ok(chunk)) = next else { break };
            if data.is_empty() {
                data.extend_from_slice(&first);
            }
            data.extend_from_slice(&chunk);
            remaining -= chunk.len();
            if remaining == 0 {
                break;
            }
        }
        Some(Ok(if data.is_empty() { first } else { data.into() }))
    }
}

#[pymethods]
impl Download {
    /// The revision the bytes are of: what an `if_match` precondition takes.
    #[getter]
    fn revision(&self) -> Revision {
        Revision {
            etag: self.info.revision.etag().to_string(),
            version: self.info.revision.version().map(str::to_string),
        }
    }

    /// The size of the whole object in bytes, also when a range is read.
    #[getter]
    fn size(&self) -> u64 {
        self.info.size
    }

    #[getter]
    fn content_type(&self) -> Option<String> {
        self.info.content_type.clone()
    }

    /// When this version of the object was written, in UTC; `None` if the
    /// provider didn't say.
    #[getter]
    fn last_modified(&self) -> Option<DateTime<Utc>> {
        self.info.last_modified.map(Into::into)
    }

    /// The next chunk, or `None` once the download has all arrived.
    #[pyo3(signature = () -> "typing.Awaitable[typing.Optional[bytes]]")]
    fn next<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let stream = self.stream.clone();
        future_into_py(py, async move {
            let mut guard = stream.lock().await;
            let Some(stream) = guard.as_mut() else {
                return Ok(None);
            };
            let result = stream.next().await.transpose().map_err(to_pyerr);
            if !matches!(&result, Ok(Some(_))) {
                guard.take();
            }
            result.and_then(|chunk| {
                chunk
                    .map(|chunk| {
                        crate::aio::attach_or_err(|py| Ok(PyBytes::new(py, &chunk).unbind()))
                    })
                    .transpose()
            })
        })
    }

    /// The rest of the download, in one piece: all of it, if nothing was read
    /// yet, and nothing once it has all been read.
    #[pyo3(signature = () -> "typing.Awaitable[bytes]")]
    fn read<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        // Sized up front, but never by more than this on the provider's word.
        const MAX_PREALLOC: u64 = 8 << 20;
        let stream = self.stream.clone();
        let capacity = self.length.min(MAX_PREALLOC) as usize;
        future_into_py(py, async move {
            let mut guard = stream.lock().await;
            let mut data = Vec::new();
            if let Some(stream) = guard.as_mut() {
                data.reserve(capacity);
                while let Some(chunk) = stream.chunks.next().await {
                    match chunk {
                        Ok(chunk) => data.extend_from_slice(&chunk),
                        Err(err) => {
                            guard.take();
                            return Err(to_pyerr(err));
                        }
                    }
                }
                guard.take();
            }
            crate::aio::attach_or_err(|py| Ok(PyBytes::new(py, &data).unbind()))
        })
    }

    /// Drops what of the download has not been read, which cancels it.
    #[pyo3(signature = () -> "typing.Awaitable[None]")]
    fn close<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let stream = self.stream.clone();
        future_into_py(py, async move {
            stream.lock().await.take();
            Ok(())
        })
    }
}

fn next_listing<'py, T, U>(
    py: Python<'py>,
    stream: &Arc<tokio::sync::Mutex<Option<core::Listing<T>>>>,
    convert: fn(T) -> U,
) -> PyResult<Bound<'py, PyAny>>
where
    T: Send + Unpin + 'static,
    U: for<'a> IntoPyObject<'a> + Send + 'static,
{
    // Release the lock before calling back into Python.
    let buffered = stream
        .try_lock()
        .ok()
        .and_then(|mut guard| guard.as_mut()?.next_buffered());
    if let Some(entry) = buffered {
        let event_loop = pyo3_async_runtimes::tokio::get_current_loop(py)?;
        let future = event_loop.call_method0(pyo3::intern!(py, "create_future"))?;
        future.call_method1(pyo3::intern!(py, "set_result"), (convert(entry),))?;
        return Ok(future);
    }
    let stream = stream.clone();
    future_into_py(py, async move {
        let mut guard = stream.lock().await;
        let stream = guard
            .as_mut()
            .ok_or_else(|| ObjectsError::new_err("iterator is closed"))?;
        let result = stream.next().await.transpose().map_err(to_pyerr);
        // Release the stream on exhaustion or error, even for native callers.
        if !matches!(&result, Ok(Some(_))) {
            guard.take();
        }
        result.map(|entry| entry.map(convert))
    })
}

impl ListIterator {
    fn new(stream: core::ListIterator) -> Self {
        Self {
            stream: Arc::new(tokio::sync::Mutex::new(Some(stream))),
        }
    }
}

#[pymethods]
impl ListIterator {
    #[pyo3(signature = () -> "typing.Awaitable[typing.Optional[ListEntry]]")]
    fn next<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        next_listing(py, &self.stream, ListEntry::from)
    }

    #[pyo3(signature = () -> "typing.Awaitable[None]")]
    fn mark_done<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let stream = self.stream.clone();
        future_into_py(py, async move {
            stream.lock().await.take();
            Ok(())
        })
    }
}

#[pymethods]
impl VersionIterator {
    #[pyo3(signature = () -> "typing.Awaitable[typing.Optional[ObjectVersion]]")]
    fn next<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        next_listing(py, &self.stream, ObjectVersion::from)
    }

    #[pyo3(signature = () -> "typing.Awaitable[None]")]
    fn mark_done<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let stream = self.stream.clone();
        future_into_py(py, async move {
            stream.lock().await.take();
            Ok(())
        })
    }
}

#[pymethods]
impl ListOptions {
    #[new]
    #[pyo3(signature = (*, prefix=None, limit=None, delimiter=None) -> "ListOptions")]
    fn new(prefix: Option<String>, limit: Option<u64>, delimiter: Option<String>) -> Self {
        Self {
            prefix,
            limit,
            delimiter,
        }
    }
}

#[pymethods]
impl AttrsOptions {
    #[new]
    #[pyo3(signature = (*, version=None) -> "AttrsOptions")]
    fn new(version: Option<String>) -> Self {
        Self { version }
    }
}

#[pymethods]
impl ExistsOptions {
    #[new]
    #[pyo3(signature = (*, version=None) -> "ExistsOptions")]
    fn new(version: Option<String>) -> Self {
        Self { version }
    }
}

#[pymethods]
impl UploadOptions {
    /// `storage_class`: `standard`, `infrequent` or `cold`.
    #[new]
    #[pyo3(signature = (
        *,
        content_type=None,
        cache_control=None,
        content_disposition=None,
        metadata=None,
        storage_class=None,
        retain_until=None,
        preconditions=None,
    ) -> "UploadOptions")]
    #[allow(clippy::too_many_arguments)]
    fn new(
        content_type: Option<String>,
        cache_control: Option<String>,
        content_disposition: Option<String>,
        metadata: Option<BTreeMap<String, String>>,
        storage_class: Option<&str>,
        retain_until: Option<DateTime<Utc>>,
        preconditions: Option<UploadPreconditions>,
    ) -> PyResult<Self> {
        Ok(Self {
            content_type,
            cache_control,
            content_disposition,
            metadata: metadata.unwrap_or_default(),
            storage_class: parse_storage_class(storage_class)?,
            retain_until,
            preconditions,
        })
    }
}

#[pymethods]
impl UploadPreconditions {
    #[new]
    #[pyo3(signature = (*, not_exists=None, if_match=None) -> "UploadPreconditions")]
    fn new(not_exists: Option<bool>, if_match: Option<Revision>) -> Self {
        Self {
            not_exists,
            if_match,
        }
    }
}

#[pymethods]
impl Revision {
    #[new]
    #[pyo3(signature = (*, etag, version=None) -> "Revision")]
    fn new(etag: String, version: Option<String>) -> Self {
        Self { etag, version }
    }
}

#[pymethods]
impl UpdateAttrs {
    /// `None` leaves an attribute as it is and `""` clears it (a cleared
    /// content type is `application/octet-stream`); `metadata` replaces the
    /// whole map.
    #[new]
    #[pyo3(signature = (
        *,
        content_type=None,
        cache_control=None,
        content_disposition=None,
        metadata=None,
    ) -> "UpdateAttrs")]
    fn new(
        content_type: Option<String>,
        cache_control: Option<String>,
        content_disposition: Option<String>,
        metadata: Option<BTreeMap<String, String>>,
    ) -> Self {
        Self {
            content_type,
            cache_control,
            content_disposition,
            metadata,
        }
    }
}

#[pymethods]
impl UpdateAttrsOptions {
    #[new]
    #[pyo3(signature = (*, version=None, if_match=None) -> "UpdateAttrsOptions")]
    fn new(version: Option<String>, if_match: Option<Revision>) -> Self {
        Self { version, if_match }
    }
}

#[pymethods]
impl ExtendRetentionOptions {
    #[new]
    #[pyo3(signature = (*, version=None) -> "ExtendRetentionOptions")]
    fn new(version: Option<String>) -> Self {
        Self { version }
    }
}

#[pymethods]
impl DownloadOptions {
    #[new]
    #[pyo3(signature = (*, version=None, range=None) -> "DownloadOptions")]
    fn new(version: Option<String>, range: Option<ByteRange>) -> Self {
        Self { version, range }
    }
}

#[pymethods]
impl ByteRange {
    #[new]
    #[pyo3(signature = (*, offset=0, length=None, last=None) -> "ByteRange")]
    fn new(offset: u64, length: Option<u64>, last: Option<u64>) -> Self {
        Self {
            offset,
            length,
            last,
        }
    }
}

#[pymethods]
impl DeleteOptions {
    #[new]
    #[pyo3(signature = (*, version=None, if_match=None) -> "DeleteOptions")]
    fn new(version: Option<String>, if_match: Option<Revision>) -> Self {
        Self { version, if_match }
    }
}

#[pymethods]
impl UploadUrlOptions {
    #[new]
    #[pyo3(signature = (*, ttl=None) -> "UploadUrlOptions")]
    fn new(ttl: Option<u64>) -> Self {
        Self { ttl }
    }
}

#[pymethods]
impl DownloadUrlOptions {
    #[new]
    #[pyo3(signature = (*, ttl=None) -> "DownloadUrlOptions")]
    fn new(ttl: Option<u64>) -> Self {
        Self { ttl }
    }
}

// Core type conversions.

impl From<core::ObjectAttrs> for ObjectAttrs {
    fn from(value: core::ObjectAttrs) -> Self {
        Self {
            name: value.name,
            version: value.version,
            size: value.size,
            content_type: value.content_type,
            etag: value.etag,
            cache_control: value.cache_control,
            content_disposition: value.content_disposition,
            metadata: value.metadata,
            last_modified: value.last_modified.map(Into::into),
            storage_class: value.storage_class.map(storage_class_name),
            retain_until: value.retain_until.map(Into::into),
        }
    }
}

impl From<core::ListEntry> for ListEntry {
    fn from(value: core::ListEntry) -> Self {
        Self {
            name: value.name,
            size: value.size,
            etag: value.etag,
            last_modified: value.last_modified.map(Into::into),
            is_prefix: value.is_prefix,
        }
    }
}

impl From<core::ObjectVersion> for ObjectVersion {
    fn from(value: core::ObjectVersion) -> Self {
        Self {
            name: value.name,
            version: value.version,
            size: value.size,
            etag: value.etag,
            latest: value.latest,
            last_modified: value.last_modified.map(Into::into),
        }
    }
}

impl From<ListOptions> for core::ListOptions {
    fn from(value: ListOptions) -> Self {
        Self {
            prefix: value.prefix,
            limit: value.limit,
            delimiter: value.delimiter,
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

impl From<ExistsOptions> for core::ExistsOptions {
    fn from(value: ExistsOptions) -> Self {
        Self {
            version: value.version,
        }
    }
}

impl From<UploadOptions> for core::UploadOptions {
    fn from(value: UploadOptions) -> Self {
        Self {
            content_type: value.content_type,
            cache_control: value.cache_control,
            content_disposition: value.content_disposition,
            metadata: value.metadata,
            storage_class: value.storage_class,
            retain_until: value.retain_until.map(Into::into),
            preconditions: value.preconditions.map(Into::into),
        }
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

impl From<Revision> for core::Revision {
    fn from(value: Revision) -> Self {
        core::Revision::from_parts(value.etag, value.version)
    }
}

impl From<UpdateAttrs> for core::UpdateAttrs {
    fn from(value: UpdateAttrs) -> Self {
        Self {
            content_type: value.content_type,
            cache_control: value.cache_control,
            content_disposition: value.content_disposition,
            metadata: value.metadata,
        }
    }
}

impl From<UpdateAttrsOptions> for core::UpdateAttrsOptions {
    fn from(value: UpdateAttrsOptions) -> Self {
        Self {
            version: value.version,
            if_match: value.if_match.map(Into::into),
        }
    }
}

impl From<ExtendRetentionOptions> for core::ExtendRetentionOptions {
    fn from(value: ExtendRetentionOptions) -> Self {
        Self {
            version: value.version,
        }
    }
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
        match value.last {
            Some(last) => core::ByteRange::last(last),
            None => core::ByteRange::from(value.offset, value.length),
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

impl TryFrom<UploadUrlOptions> for core::UploadUrlOptions {
    type Error = PyErr;

    fn try_from(value: UploadUrlOptions) -> Result<Self, Self::Error> {
        Ok(Self {
            ttl: url_ttl(value.ttl)?,
        })
    }
}

impl TryFrom<DownloadUrlOptions> for core::DownloadUrlOptions {
    type Error = PyErr;

    fn try_from(value: DownloadUrlOptions) -> Result<Self, Self::Error> {
        Ok(Self {
            ttl: url_ttl(value.ttl)?,
        })
    }
}

// Binding helpers.

fn to_pyerr(error: core::Error) -> PyErr {
    match error {
        core::Error::NotFound => ObjectNotFound::new_err(error.to_string()),
        core::Error::PreconditionFailed => PreconditionFailed::new_err(error.to_string()),
        core::Error::Retained => ObjectRetained::new_err(error.to_string()),
        // The exception's type says it is an invalid argument; its message
        // says what is wrong.
        core::Error::InvalidArgument(message) => InvalidArgument::new_err(message.into_owned()),
        _ => ObjectsError::new_err(error.to_string()),
    }
}

/// An object's storage class by name. `auto` is accepted for the core to
/// refuse with its own message.
fn parse_storage_class(name: Option<&str>) -> PyResult<Option<core::StorageClass>> {
    let Some(name) = name else {
        return Ok(None);
    };
    match name {
        "standard" => Ok(Some(core::StorageClass::Standard)),
        "infrequent" => Ok(Some(core::StorageClass::Infrequent)),
        "cold" => Ok(Some(core::StorageClass::Cold)),
        "auto" => Ok(Some(core::StorageClass::Auto)),
        _ => Err(InvalidArgument::new_err(format!(
            "unknown storage class {name:?}: use standard, infrequent or cold"
        ))),
    }
}

fn storage_class_name(class: core::StorageClass) -> &'static str {
    match class {
        core::StorageClass::Standard => "standard",
        core::StorageClass::Infrequent => "infrequent",
        core::StorageClass::Cold => "cold",
        core::StorageClass::Auto => "auto",
    }
}

fn url_ttl(ttl: Option<u64>) -> PyResult<Duration> {
    let seconds = ttl.unwrap_or(DEFAULT_URL_TTL_SECONDS);
    if !(1..=MAX_URL_TTL_SECONDS).contains(&seconds) {
        return Err(InvalidArgument::new_err(format!(
            "ttl must be between 1 and {MAX_URL_TTL_SECONDS} seconds"
        )));
    }
    Ok(Duration::from_secs(seconds))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    fn upload(capacity: usize) -> (UploadState, core::UploadReader) {
        let (writer, reader) = core::upload_pipe(capacity);
        let state = UploadState {
            writer: Some(writer),
            buffered_writes: 0,
            task: tokio::spawn(std::future::pending()),
            finished: false,
        };
        (state, reader)
    }

    #[tokio::test]
    async fn a_partial_write_leaves_just_the_unwritten_bytes() {
        let (mut state, mut reader) = upload(4);
        assert!(state.write_buffered(&mut &b"ab"[..]));
        let mut data = &b"cdef"[..];
        assert!(!state.write_buffered(&mut data));
        assert_eq!(data, b"ef");
        // A full pipe accepts nothing more until the upload reads.
        assert!(!state.write_buffered(&mut data));
        assert_eq!(data, b"ef");

        let mut writer = state.writer.take().unwrap();
        let mut got = Vec::new();
        let (_, read) = tokio::join!(
            async {
                writer.write_all(data).await.unwrap();
                writer.finish();
            },
            reader.read_to_end(&mut got)
        );
        read.unwrap();
        assert_eq!(got, b"abcdef");
    }

    #[tokio::test]
    async fn tiny_writes_eventually_yield_even_with_space_in_the_pipe() {
        let (mut state, _reader) = upload(UPLOAD_BUFFER_SIZE);
        for _ in 0..64 {
            assert!(state.write_buffered(&mut &b"x"[..]));
        }
        let mut next = &b"y"[..];
        assert!(!state.write_buffered(&mut next));
        assert_eq!(next, b"y");
    }

    #[tokio::test]
    async fn a_closed_pipe_leaves_the_write_for_error_handling() {
        let (mut state, reader) = upload(4);
        drop(reader);
        let mut data = &b"abc"[..];
        assert!(!state.write_buffered(&mut data));
        assert_eq!(data, b"abc");
    }

    fn download(items: Vec<Result<Bytes, core::Error>>) -> DownloadStream {
        let stream: core::DownloadStream = Box::pin(futures::stream::iter(items));
        DownloadStream::new(stream)
    }

    #[tokio::test]
    async fn a_download_returns_data_before_a_later_error() {
        let mut stream = download(vec![
            Ok(Bytes::from_static(b"first")),
            Ok(Bytes::from_static(b"ab")),
            Ok(Bytes::from_static(b"cd")),
            Err(core::Error::NotFound),
        ]);
        assert_eq!(stream.next().await.unwrap().unwrap(), "first");
        assert_eq!(stream.next().await.unwrap().unwrap(), "abcd");
        // read() can take over from iteration at any point.
        assert!(matches!(
            stream.chunks.next().await,
            Some(Err(core::Error::NotFound))
        ));
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn a_download_does_not_wait_to_fill_a_chunk() {
        let stream: core::DownloadStream = Box::pin(
            futures::stream::iter([
                Ok(Bytes::from_static(b"first")),
                Ok(Bytes::from_static(b"available")),
            ])
            .chain(futures::stream::pending()),
        );
        let mut stream = DownloadStream::new(stream);
        assert_eq!(stream.next().await.unwrap().unwrap(), "first");
        let data = tokio::time::timeout(Duration::from_secs(1), stream.next())
            .await
            .expect("waited for a second chunk");
        assert_eq!(data.unwrap().unwrap(), "available");
    }

    #[tokio::test]
    async fn read_keeps_the_chunk_that_did_not_fit() {
        let almost_full = Bytes::from(vec![1; 64 * 1024 - 1]);
        let rest = Bytes::from_static(b"yz");
        let mut stream = download(vec![
            Ok(Bytes::from_static(b"first")),
            Ok(almost_full.clone()),
            Ok(rest.clone()),
        ]);
        assert_eq!(stream.next().await.unwrap().unwrap(), "first");
        assert_eq!(stream.next().await.unwrap().unwrap(), almost_full);
        assert_eq!(stream.chunks.next().await.unwrap().unwrap(), rest);
        assert!(stream.chunks.next().await.is_none());
    }

    #[tokio::test]
    async fn download_batches_are_bounded_and_keep_chunk_order() {
        let mut items: Vec<_> = (0..66).map(|_| Ok(Bytes::from_static(b"x"))).collect();
        let large = Bytes::from(vec![42; 64 * 1024 + 1]);
        items.extend([
            Ok(large.clone()),
            Ok(Bytes::new()),
            Ok(Bytes::from_static(b"tail")),
        ]);
        let mut stream = download(items);
        assert_eq!(stream.next().await.unwrap().unwrap(), "x");
        assert_eq!(stream.next().await.unwrap().unwrap(), vec![b'x'; 64]);
        assert_eq!(stream.next().await.unwrap().unwrap(), "x");
        assert_eq!(stream.next().await.unwrap().unwrap(), large);
        assert!(stream.next().await.unwrap().unwrap().is_empty());
        assert_eq!(stream.next().await.unwrap().unwrap(), "tail");
        assert!(stream.next().await.is_none());
    }
}
