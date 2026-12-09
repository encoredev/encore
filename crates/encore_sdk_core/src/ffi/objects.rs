//! Object storage (buckets): upload, download, list, attributes, and signed URLs.
//!
//! A [`EncoreBucket`] handle is obtained once per configured bucket with
//! [`encore_objects_bucket`] and reused. Object payloads can be transferred
//! either in one shot (buffered) or streamed:
//!
//! * **Upload (streaming):** [`encore_objects_upload_open`] →
//!   [`encore_objects_uploader_write`] (repeat) →
//!   [`encore_objects_uploader_complete`] (or
//!   [`encore_objects_uploader_abort`]). Mirrors the Go `Uploader` interface.
//! * **Download:** [`encore_objects_download_open`], which answers once the
//!   provider has, with what it says of the object
//!   ([`EncoreDownloadInfo`]) → [`encore_objects_downloader_read`] (repeat
//!   until 0 bytes), or [`encore_objects_downloader_next`] for whole chunks
//!   (repeat until an empty one) → [`encore_objects_downloader_free`].
//!   Mirrors an `io.ReadCloser`.
//!
//! The calls that wait take an [`EncoreCompletion`]: they block, or report
//! their result through a callback.
//!
//! Operations that address a specific object return [`ENCORE_OBJECT_NOT_FOUND`]
//! when it is absent, [`ENCORE_OBJECT_PRECONDITION_FAILED`] when a
//! precondition is not met and [`ENCORE_OBJECT_RETAINED`] when retention keeps
//! the object; these are normal outcomes that leave `out_err` untouched.
//! [`ENCORE_OBJECT_INVALID_ARGUMENT`] reports arguments the core refused, with
//! the reason in `out_err`.
//!
//! Options with many fields (uploads, attribute updates) are passed as
//! one JSON object in a C string; see each function for its fields. Times are
//! Unix milliseconds, with -1 for none.
//!
//! A download takes a byte range as three `int64_t` scalars: `range_offset`
//! and `range_length`, where a negative offset means "no range, read the
//! whole object" and a negative length "read to the end of the object"; and
//! `range_last`, which if not negative asks for the object's last so many
//! bytes instead.

use std::collections::BTreeMap;
use std::ffi::{c_char, c_int};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use futures_util::StreamExt;
use tokio::io::AsyncWriteExt;

use super::abi::*;
use super::telemetry::parent_context;
use crate::names::EncoreName;
use crate::objects::{
    self, AttrsOptions, ByteRange, DeleteOptions, DownloadOptions, DownloadUrlOptions,
    ExistsOptions, ExtendRetentionOptions, ListEntry, ListOptions, ObjectAttrs, ObjectVersion,
    Revision, StorageClass, UpdateAttrs, UpdateAttrsOptions, UploadOptions, UploadPreconditions,
    UploadUrlOptions, UploadWriter,
};
use opentelemetry::trace::FutureExt as _;

/// The addressed object does not exist.
pub const ENCORE_OBJECT_NOT_FOUND: c_int = 1;
/// A conditional operation's precondition was not met (e.g. "must not exist").
pub const ENCORE_OBJECT_PRECONDITION_FAILED: c_int = 2;
/// Retention keeps the object from being deleted or overwritten.
pub const ENCORE_OBJECT_RETAINED: c_int = 3;
/// The core refused the arguments; `out_err` says why.
pub const ENCORE_OBJECT_INVALID_ARGUMENT: c_int = 4;

/// A time as Unix milliseconds, -1 for none.
fn unix_ms(t: Option<SystemTime>) -> i64 {
    t.and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(-1)
}

fn from_unix_ms(ms: i64) -> Option<SystemTime> {
    (ms >= 0).then(|| UNIX_EPOCH + Duration::from_millis(ms as u64))
}

fn storage_class_name(class: StorageClass) -> &'static str {
    match class {
        StorageClass::Standard => "standard",
        StorageClass::Infrequent => "infrequent",
        StorageClass::Cold => "cold",
        StorageClass::Auto => "auto",
    }
}

fn parse_storage_class(name: Option<&str>) -> Result<Option<StorageClass>, objects::Error> {
    match name {
        None | Some("") => Ok(None),
        Some("standard") => Ok(Some(StorageClass::Standard)),
        Some("infrequent") => Ok(Some(StorageClass::Infrequent)),
        Some("cold") => Ok(Some(StorageClass::Cold)),
        Some("auto") => Ok(Some(StorageClass::Auto)),
        Some(other) => Err(objects::Error::InvalidArgument(
            format!("unknown storage class {other:?}").into(),
        )),
    }
}

/// An `if_match` revision, as the JSON options carry it.
#[derive(serde::Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct RevisionJson {
    etag: String,
    #[serde(default)]
    version: Option<String>,
}

impl From<RevisionJson> for Revision {
    fn from(r: RevisionJson) -> Self {
        Revision::from_parts(r.etag, r.version)
    }
}

/// The attributes an upload sets.
#[derive(serde::Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct AttrsJson {
    content_type: Option<String>,
    cache_control: Option<String>,
    content_disposition: Option<String>,
    metadata: BTreeMap<String, String>,
}

/// [`encore_objects_upload_open`]'s options.
#[derive(serde::Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct UploadOptionsJson {
    #[serde(flatten)]
    attrs: AttrsJson,
    storage_class: Option<String>,
    retain_until_ms: Option<i64>,
    not_exists: bool,
    if_match: Option<RevisionJson>,
}

/// [`encore_objects_update_attrs`]'s attributes and options. A field left
/// out is unchanged; `""` clears it (a cleared content type is
/// `application/octet-stream`); `metadata` replaces the whole map.
#[derive(serde::Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct UpdateAttrsJson {
    content_type: Option<String>,
    cache_control: Option<String>,
    content_disposition: Option<String>,
    metadata: Option<BTreeMap<String, String>>,
    version: Option<String>,
    if_match: Option<RevisionJson>,
}

fn preconditions(not_exists: bool, if_match: Option<RevisionJson>) -> Option<UploadPreconditions> {
    (not_exists || if_match.is_some()).then(|| UploadPreconditions {
        not_exists: not_exists.then_some(true),
        if_match: if_match.map(Revision::from),
    })
}

/// Parses JSON options; NULL or empty is the defaults.
///
/// # Safety
/// `json` is NULL or a valid C string.
unsafe fn parse_json<T: serde::de::DeserializeOwned + Default>(
    json: *const c_char,
    what: &str,
) -> Result<T, objects::Error> {
    if json.is_null() {
        return Ok(T::default());
    }
    let s = std::ffi::CStr::from_ptr(json)
        .to_str()
        .map_err(|_| objects::Error::InvalidArgument(format!("{what} is not UTF-8").into()))?;
    if s.trim().is_empty() {
        return Ok(T::default());
    }
    serde_json::from_str(s)
        .map_err(|e| objects::Error::InvalidArgument(format!("invalid {what}: {e}").into()))
}

/// Builds a byte range from the C-ABI scalars. A `last` that is not negative
/// asks for the object's last so many bytes. Otherwise a negative `offset`
/// means no range was requested, and a negative `length` "to the end of the
/// object".
fn byte_range(offset: i64, length: i64, last: i64) -> Option<ByteRange> {
    if last >= 0 {
        return Some(ByteRange::last(last as u64));
    }
    if offset < 0 {
        return None;
    }
    Some(ByteRange::from(
        offset as u64,
        (length >= 0).then_some(length as u64),
    ))
}

/// Metadata describing a stored object. All string fields are owned; release
/// the whole struct with [`encore_object_attrs_free`].
#[repr(C)]
pub struct EncoreObjectAttrs {
    /// Object name (key). Never NULL on success.
    pub name: *mut c_char,
    /// Object version, or NULL if the bucket is not versioned.
    pub version: *mut c_char,
    /// Object size in bytes.
    pub size: u64,
    /// MIME content type, or NULL if unknown.
    pub content_type: *mut c_char,
    /// Entity tag.
    pub etag: *mut c_char,
    /// Cache-Control, or NULL if not set.
    pub cache_control: *mut c_char,
    /// Content-Disposition, or NULL if not set.
    pub content_disposition: *mut c_char,
    /// Custom metadata as a JSON object of strings. Never NULL.
    pub metadata_json: *mut c_char,
    /// When this version was written, Unix milliseconds; -1 if unknown.
    pub last_modified_ms: i64,
    /// `standard`, `infrequent`, `cold` or `auto`; NULL for a class Encore
    /// doesn't model.
    pub storage_class: *mut c_char,
    /// The object's own retain-until time, Unix milliseconds; -1 for none.
    pub retain_until_ms: i64,
}

/// One entry returned while listing a bucket. Release with
/// [`encore_list_entry_free`].
#[repr(C)]
pub struct EncoreListEntry {
    /// Object name (key), or for a common prefix, the prefix.
    pub name: *mut c_char,
    /// Object size in bytes; 0 for a prefix.
    pub size: u64,
    /// Entity tag; empty for a prefix.
    pub etag: *mut c_char,
    /// When the object was written, Unix milliseconds; -1 for a prefix, or
    /// if unknown.
    pub last_modified_ms: i64,
    /// Whether the entry is a common prefix of a delimited listing.
    pub is_prefix: bool,
}

/// What a download's response says of the object being read. Release with
/// [`encore_download_info_free`].
#[repr(C)]
pub struct EncoreDownloadInfo {
    /// The entity tag of the revision the bytes are of. With `version`, it is
    /// the revision an if-match precondition takes.
    pub etag: *mut c_char,
    /// That revision's version, or NULL if the provider gave none.
    pub version: *mut c_char,
    /// The size of the whole object in bytes, also when a range is read.
    pub size: u64,
    /// MIME content type, or NULL if unknown.
    pub content_type: *mut c_char,
    /// When this version was written, Unix milliseconds; -1 if unknown.
    pub last_modified_ms: i64,
}

/// One stored version of an object. Release with
/// [`encore_object_version_free`].
#[repr(C)]
pub struct EncoreObjectVersion {
    /// Object name (key).
    pub name: *mut c_char,
    /// Version, or NULL for an object in an unversioned S3 bucket.
    pub version: *mut c_char,
    /// Size in bytes.
    pub size: u64,
    /// Entity tag.
    pub etag: *mut c_char,
    /// Whether this is the live version.
    pub latest: bool,
    /// When the version was written, Unix milliseconds; -1 if unknown.
    pub last_modified_ms: i64,
}

/// Opaque handle to a configured object-storage bucket.
pub struct EncoreBucket {
    pub(super) bucket: Arc<objects::Bucket>,
    pub(super) handle: tokio::runtime::Handle,
}

/// Open a handle to the named bucket.
///
/// The returned handle is reusable and thread-safe; release it with
/// [`encore_objects_bucket_free`]. On failure returns NULL and sets `out_err`.
///
/// # Safety
/// `rt` must be a valid runtime handle. `name` must be a valid C string.
/// `out_err` must be NULL or point to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_objects_bucket(
    rt: *mut EncoreRuntime,
    name: *const c_char,
    out_err: *mut *mut c_char,
) -> *mut EncoreBucket {
    let Some(rt) = runtime_ref(rt, out_err) else {
        return std::ptr::null_mut();
    };
    let Some(name) = cstr(name, out_err, "bucket name") else {
        return std::ptr::null_mut();
    };
    match rt.rt().objects().bucket(EncoreName::from(name)) {
        Some(bucket) => Box::into_raw(Box::new(EncoreBucket {
            bucket: Arc::new(bucket),
            handle: rt.handle().clone(),
        })),
        None => {
            set_err(
                out_err,
                format!("encore: bucket {name:?} is not configured"),
            );
            std::ptr::null_mut()
        }
    }
}

/// Free a bucket handle. Passing NULL is a no-op.
///
/// # Safety
/// `bucket` must be a handle returned by [`encore_objects_bucket`] or
/// `encore_test_bucket`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_objects_bucket_free(bucket: *mut EncoreBucket) {
    if !bucket.is_null() {
        drop(Box::from_raw(bucket));
    }
}

unsafe fn bucket_ref<'a>(
    b: *mut EncoreBucket,
    out_err: *mut *mut c_char,
) -> Option<&'a EncoreBucket> {
    match b.as_ref() {
        Some(b) => Some(b),
        None => {
            set_err(out_err, "encore: bucket handle must not be null");
            None
        }
    }
}

/// Reports `e` through `out_err` unless its own status says what happened.
///
/// # Safety
/// `out_err` must be NULL or point to a writable `char*`.
unsafe fn obj_fail(e: &objects::Error, out_err: *mut *mut c_char) -> c_int {
    match e {
        objects::Error::NotFound => ENCORE_OBJECT_NOT_FOUND,
        objects::Error::PreconditionFailed => ENCORE_OBJECT_PRECONDITION_FAILED,
        objects::Error::Retained => ENCORE_OBJECT_RETAINED,
        objects::Error::InvalidArgument(msg) => {
            set_err(out_err, msg.to_string());
            ENCORE_OBJECT_INVALID_ARGUMENT
        }
        _ => {
            set_err(out_err, format!("encore: object storage error: {e}"));
            ENCORE_ERR
        }
    }
}

fn opt_cstring(s: Option<String>) -> *mut c_char {
    s.map(owned_cstring).unwrap_or(std::ptr::null_mut())
}

fn attrs_to_c(a: ObjectAttrs) -> EncoreObjectAttrs {
    let metadata_json = serde_json::to_string(&a.metadata).unwrap_or_else(|_| "{}".into());
    EncoreObjectAttrs {
        name: owned_cstring(a.name),
        version: opt_cstring(a.version),
        size: a.size,
        content_type: opt_cstring(a.content_type),
        etag: owned_cstring(a.etag),
        cache_control: opt_cstring(a.cache_control),
        content_disposition: opt_cstring(a.content_disposition),
        metadata_json: owned_cstring(metadata_json),
        last_modified_ms: unix_ms(a.last_modified),
        storage_class: opt_cstring(a.storage_class.map(|c| storage_class_name(c).to_string())),
        retain_until_ms: unix_ms(a.retain_until),
    }
}

/// Free the owned strings inside an [`EncoreObjectAttrs`].
///
/// # Safety
/// `attrs` must have been produced by this library and not already freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_object_attrs_free(attrs: EncoreObjectAttrs) {
    encore_string_free(attrs.name);
    encore_string_free(attrs.version);
    encore_string_free(attrs.content_type);
    encore_string_free(attrs.etag);
    encore_string_free(attrs.cache_control);
    encore_string_free(attrs.content_disposition);
    encore_string_free(attrs.metadata_json);
    encore_string_free(attrs.storage_class);
}

/// Free the owned strings inside an [`EncoreObjectVersion`].
///
/// # Safety
/// `version` must have been produced by this library and not already freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_object_version_free(version: EncoreObjectVersion) {
    encore_string_free(version.name);
    encore_string_free(version.version);
    encore_string_free(version.etag);
}

/// Free the owned strings inside an [`EncoreListEntry`].
///
/// # Safety
/// `entry` must have been produced by this library and not already freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_list_entry_free(entry: EncoreListEntry) {
    encore_string_free(entry.name);
    encore_string_free(entry.etag);
}

/// Free the owned strings inside an [`EncoreDownloadInfo`].
///
/// # Safety
/// `info` must have been produced by this library and not already freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_download_info_free(info: EncoreDownloadInfo) {
    encore_string_free(info.etag);
    encore_string_free(info.version);
    encore_string_free(info.content_type);
}

// ---------------------------------------------------------------------------
// Single-shot object operations.
// ---------------------------------------------------------------------------

/// Report whether an object exists. Writes the result to `*out`.
///
/// Blocks, or completes through `done`: see [`EncoreCompletion`]; the out
/// pointers must then be writable as it says.
///
/// # Safety
/// `bucket` must be valid. `object` must be a valid C string. `version` is
/// NULL or a valid C string. `out`/`out_err` must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_objects_exists(
    bucket: *mut EncoreBucket,
    parent: *const u8,
    object: *const c_char,
    version: *const c_char,
    out: *mut bool,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    guard(out_err, || {
        let Some(b) = bucket_ref(bucket, out_err) else {
            return ENCORE_ERR;
        };
        let cx = parent_context(parent);
        let Some(object) = cstr(object, out_err, "object name") else {
            return ENCORE_ERR;
        };
        let version = match opt_cstr(version, out_err, "version") {
            Ok(v) => v.map(str::to_owned),
            Err(()) => return ENCORE_ERR,
        };
        let (bk, name) = (b.bucket.clone(), object.to_owned());
        let fut =
            async move { bk.object(name).exists(ExistsOptions { version }).await }.with_context(cx);
        complete(&b.handle, done, out_err, fut, move |res| match res {
            Ok(exists) => {
                *out = exists;
                ENCORE_OK
            }
            Err(e) => obj_fail(&e, out_err),
        })
    })
}

/// Fetch an object's attributes into `*out`. Returns
/// [`ENCORE_OBJECT_NOT_FOUND`] if it does not exist.
///
/// Blocks, or completes through `done`: see [`EncoreCompletion`]; the out
/// pointers must then be writable as it says.
///
/// # Safety
/// See [`encore_objects_exists`]; `out` must point to a writable
/// [`EncoreObjectAttrs`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_objects_attrs(
    bucket: *mut EncoreBucket,
    parent: *const u8,
    object: *const c_char,
    version: *const c_char,
    out: *mut EncoreObjectAttrs,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    guard(out_err, || {
        let Some(b) = bucket_ref(bucket, out_err) else {
            return ENCORE_ERR;
        };
        let cx = parent_context(parent);
        let Some(object) = cstr(object, out_err, "object name") else {
            return ENCORE_ERR;
        };
        let version = match opt_cstr(version, out_err, "version") {
            Ok(v) => v.map(str::to_owned),
            Err(()) => return ENCORE_ERR,
        };
        let (bk, name) = (b.bucket.clone(), object.to_owned());
        let fut =
            async move { bk.object(name).attrs(AttrsOptions { version }).await }.with_context(cx);
        complete(&b.handle, done, out_err, fut, move |res| match res {
            Ok(attrs) => {
                *out = attrs_to_c(attrs);
                ENCORE_OK
            }
            Err(e) => obj_fail(&e, out_err),
        })
    })
}

/// The if-match revision of a delete's arguments: none when both are NULL.
/// Half a revision is refused, not taken as no condition, which would make
/// the delete unconditional.
///
/// # Safety
/// `etag` and `version` are NULL or valid C strings. `out_err` must be
/// writable.
unsafe fn if_match_arg(
    etag: *const c_char,
    version: *const c_char,
    out_err: *mut *mut c_char,
) -> Result<Option<Revision>, c_int> {
    match (
        opt_cstr(etag, out_err, "if-match etag"),
        opt_cstr(version, out_err, "if-match version"),
    ) {
        (Ok(Some(etag)), Ok(v)) => Ok(Some(Revision {
            etag: etag.to_owned(),
            version: v.map(str::to_owned),
        })),
        (Ok(None), Ok(None)) => Ok(None),
        (Ok(None), Ok(Some(_))) => {
            set_err(out_err, "an if-match revision needs its etag");
            Err(ENCORE_OBJECT_INVALID_ARGUMENT)
        }
        _ => Err(ENCORE_ERR),
    }
}

/// Delete an object. Returns [`ENCORE_OBJECT_NOT_FOUND`] if it does not exist.
///
/// `if_match_etag`, with `if_match_version` when there is one, deletes it only
/// if it is still that revision. A version without an etag is
/// [`ENCORE_OBJECT_INVALID_ARGUMENT`].
///
/// Blocks, or completes through `done`: see [`EncoreCompletion`]; the out
/// pointers must then be writable as it says.
///
/// # Safety
/// See [`encore_objects_exists`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_objects_delete(
    bucket: *mut EncoreBucket,
    parent: *const u8,
    object: *const c_char,
    version: *const c_char,
    if_match_etag: *const c_char,
    if_match_version: *const c_char,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    guard(out_err, || {
        let Some(b) = bucket_ref(bucket, out_err) else {
            return ENCORE_ERR;
        };
        let cx = parent_context(parent);
        let Some(object) = cstr(object, out_err, "object name") else {
            return ENCORE_ERR;
        };
        let version = match opt_cstr(version, out_err, "version") {
            Ok(v) => v.map(str::to_owned),
            Err(()) => return ENCORE_ERR,
        };
        let if_match = match if_match_arg(if_match_etag, if_match_version, out_err) {
            Ok(r) => r,
            Err(code) => return code,
        };
        let (bk, name) = (b.bucket.clone(), object.to_owned());
        let fut = async move {
            bk.object(name)
                .delete(DeleteOptions { version, if_match })
                .await
        }
        .with_context(cx);
        complete(&b.handle, done, out_err, fut, move |res| match res {
            Ok(()) => ENCORE_OK,
            Err(e) => obj_fail(&e, out_err),
        })
    })
}

/// Generate a presigned upload URL valid for `ttl_seconds`, written to `*out`
/// as an owned C string (release with [`encore_string_free`]).
///
/// Blocks, or completes through `done`: see [`EncoreCompletion`]; the out
/// pointers must then be writable as it says.
///
/// # Safety
/// See [`encore_objects_exists`]; `out` must point to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_objects_signed_upload_url(
    bucket: *mut EncoreBucket,
    parent: *const u8,
    object: *const c_char,
    ttl_seconds: u64,
    out: *mut *mut c_char,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    guard(out_err, || {
        let Some(b) = bucket_ref(bucket, out_err) else {
            return ENCORE_ERR;
        };
        let cx = parent_context(parent);
        let Some(object) = cstr(object, out_err, "object name") else {
            return ENCORE_ERR;
        };
        let (bk, name) = (b.bucket.clone(), object.to_owned());
        let ttl = Duration::from_secs(ttl_seconds);
        let fut = async move {
            bk.object(name)
                .signed_upload_url(UploadUrlOptions { ttl })
                .await
        }
        .with_context(cx);
        complete(&b.handle, done, out_err, fut, move |res| match res {
            Ok(url) => {
                *out = owned_cstring(url);
                ENCORE_OK
            }
            Err(e) => obj_fail(&e, out_err),
        })
    })
}

/// Generate a presigned download URL valid for `ttl_seconds`, written to
/// `*out` as an owned C string (release with [`encore_string_free`]).
///
/// Blocks, or completes through `done`: see [`EncoreCompletion`]; the out
/// pointers must then be writable as it says.
///
/// # Safety
/// See [`encore_objects_signed_upload_url`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_objects_signed_download_url(
    bucket: *mut EncoreBucket,
    parent: *const u8,
    object: *const c_char,
    ttl_seconds: u64,
    out: *mut *mut c_char,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    guard(out_err, || {
        let Some(b) = bucket_ref(bucket, out_err) else {
            return ENCORE_ERR;
        };
        let cx = parent_context(parent);
        let Some(object) = cstr(object, out_err, "object name") else {
            return ENCORE_ERR;
        };
        let (bk, name) = (b.bucket.clone(), object.to_owned());
        let ttl = Duration::from_secs(ttl_seconds);
        let fut = async move {
            bk.object(name)
                .signed_download_url(DownloadUrlOptions { ttl })
                .await
        }
        .with_context(cx);
        complete(&b.handle, done, out_err, fut, move |res| match res {
            Ok(url) => {
                *out = owned_cstring(url);
                ENCORE_OK
            }
            Err(e) => obj_fail(&e, out_err),
        })
    })
}

/// Return the public (CDN) URL for an object, written to `*out` as an owned C
/// string. Fails if the bucket is not public.
///
/// # Safety
/// See [`encore_objects_signed_upload_url`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_objects_public_url(
    bucket: *mut EncoreBucket,
    object: *const c_char,
    out: *mut *mut c_char,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some(b) = bucket_ref(bucket, out_err) else {
            return ENCORE_ERR;
        };
        let Some(object) = cstr(object, out_err, "object name") else {
            return ENCORE_ERR;
        };
        match b.bucket.object(object.to_owned()).public_url() {
            Ok(url) => {
                *out = owned_cstring(url);
                ENCORE_OK
            }
            Err(err) => {
                set_err(out_err, format!("encore: {err}"));
                ENCORE_ERR
            }
        }
    })
}

// ---------------------------------------------------------------------------
// Streaming upload.
// ---------------------------------------------------------------------------

/// How many bytes an upload holds written and not yet sent.
const UPLOAD_BUFFER_SIZE: usize = 64 * 1024;

/// Opaque streaming-upload handle. See the module docs for the lifecycle.
pub struct EncoreUploader {
    handle: tokio::runtime::Handle,
    /// Dropped unfinished (an aborted or freed upload), it fails the upload
    /// rather than end its data, should any of its tasks still be reading.
    writer: Option<UploadWriter>,
    task: Option<tokio::task::JoinHandle<Result<ObjectAttrs, objects::Error>>>,
    /// The upload's outcome, once a write found that it had ended: what that
    /// write, any later one and complete report.
    ended: Option<UploadOutcome>,
}

/// How an upload's task ended.
type UploadOutcome = Result<Result<ObjectAttrs, objects::Error>, tokio::task::JoinError>;

/// Reports an upload that did not store its object.
///
/// # Safety
/// `out_err` must be NULL or point to a writable `char*`.
unsafe fn upload_fail(outcome: &UploadOutcome, out_err: *mut *mut c_char) -> c_int {
    match outcome {
        Ok(Err(e)) => obj_fail(e, out_err),
        Err(join) => {
            set_err(out_err, format!("encore: upload task failed: {join}"));
            ENCORE_ERR
        }
        // The upload stored an object without reading all that was written.
        Ok(Ok(_)) => {
            set_err(
                out_err,
                "encore: upload ended before all its data was written",
            );
            ENCORE_ERR
        }
    }
}

/// Begin a streaming upload to `object`.
///
/// `options_json` is NULL or a JSON object with any of: `contentType`,
/// `cacheControl`, `contentDisposition`, `metadata` (an object of strings),
/// `storageClass` (`standard`, `infrequent`, `cold`), `retainUntilMs`,
/// `notExists` (bool) and `ifMatch` (`{"etag", "version"}`). A failed
/// precondition is reported at completion, as
/// [`ENCORE_OBJECT_PRECONDITION_FAILED`]. Returns NULL and sets `out_err` on
/// error.
///
/// # Safety
/// `bucket` must be valid. `object` must be a valid C string. `options_json`
/// is NULL or a valid C string. `out_err` must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_objects_upload_open(
    bucket: *mut EncoreBucket,
    parent: *const u8,
    object: *const c_char,
    options_json: *const c_char,
    out_err: *mut *mut c_char,
) -> *mut EncoreUploader {
    let Some(b) = bucket_ref(bucket, out_err) else {
        return std::ptr::null_mut();
    };
    let cx = parent_context(parent);
    let Some(object) = cstr(object, out_err, "object name") else {
        return std::ptr::null_mut();
    };
    let parsed = parse_json::<UploadOptionsJson>(options_json, "upload options").and_then(|o| {
        Ok(UploadOptions {
            content_type: o.attrs.content_type,
            cache_control: o.attrs.cache_control,
            content_disposition: o.attrs.content_disposition,
            metadata: o.attrs.metadata,
            storage_class: parse_storage_class(o.storage_class.as_deref())?,
            retain_until: o.retain_until_ms.and_then(from_unix_ms),
            preconditions: preconditions(o.not_exists, o.if_match),
        })
    });
    let options = match parsed {
        Ok(options) => options,
        Err(e) => {
            set_err(out_err, e.to_string());
            return std::ptr::null_mut();
        }
    };

    let (writer, reader) = objects::upload_pipe(UPLOAD_BUFFER_SIZE);
    let bk = b.bucket.clone();
    let name = object.to_owned();
    let task = b.handle.spawn(
        async move { bk.object(name).upload(Box::new(reader), options).await }.with_context(cx),
    );

    Box::into_raw(Box::new(EncoreUploader {
        handle: b.handle.clone(),
        writer: Some(writer),
        task: Some(task),
        ended: None,
    }))
}

/// Append a chunk to an in-progress upload. Waits while the upload applies
/// backpressure. If the upload has already ended, as one the core refused
/// does, waits for it and reports why, as [`encore_objects_uploader_complete`]
/// would (and then does).
///
/// Blocks, or completes through `done`: see [`EncoreCompletion`]. The
/// uploader's calls run one at a time.
///
/// # Safety
/// `uploader` must be a valid, not-yet-completed handle. `(data, data_len)`
/// must describe a valid byte range.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_objects_uploader_write(
    uploader: *mut EncoreUploader,
    data: *const u8,
    data_len: usize,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    guard(out_err, || {
        let Some(up) = uploader.as_mut() else {
            set_err(out_err, "encore: uploader handle must not be null");
            return ENCORE_ERR;
        };
        if let Some(outcome) = &up.ended {
            return upload_fail(outcome, out_err);
        }
        let (Some(mut writer), Some(task)) = (up.writer.take(), up.task.take()) else {
            set_err(out_err, "encore: uploader is already completed");
            return ENCORE_ERR;
        };
        let chunk = bytes(data, data_len).to_vec();
        let fut = async move {
            if writer.write_all(&chunk).await.is_ok() {
                return (writer, Ok(task));
            }
            // The upload stopped reading: it has ended, or is ending, with
            // the error the caller needs rather than the closed pipe's.
            (writer, Err(task.await))
        };
        let handle = up.handle.clone();
        complete(&handle, done, out_err, fut, move |(writer, res)| {
            // The uploader's calls run one at a time: nothing else has it.
            let up = &mut *uploader;
            up.writer = Some(writer);
            match res {
                Ok(task) => {
                    up.task = Some(task);
                    ENCORE_OK
                }
                Err(outcome) => upload_fail(up.ended.insert(outcome), out_err),
            }
        })
    })
}

/// Finish an upload: close the stream, wait for completion, and write the
/// stored object's attributes to `*out_attrs`. Consumes the upload portion of
/// the handle (you must still call [`encore_objects_uploader_free`]).
///
/// Blocks, or completes through `done`: see [`EncoreCompletion`].
///
/// # Safety
/// `uploader` must be a valid, not-yet-completed handle. `out_attrs` must point
/// to a writable [`EncoreObjectAttrs`]. `out_err` must be writable, both as
/// `done` says.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_objects_uploader_complete(
    uploader: *mut EncoreUploader,
    out_attrs: *mut EncoreObjectAttrs,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    guard(out_err, || {
        let Some(up) = uploader.as_mut() else {
            set_err(out_err, "encore: uploader handle must not be null");
            return ENCORE_ERR;
        };
        if let Some(outcome) = up.ended.take() {
            up.writer.take();
            return upload_fail(&outcome, out_err);
        }
        let Some(task) = up.task.take() else {
            set_err(out_err, "encore: uploader is already completed");
            return ENCORE_ERR;
        };
        // Finishing the writer ends the data, which only completing does.
        if let Some(writer) = up.writer.take() {
            writer.finish();
        }
        complete(
            &up.handle,
            done,
            out_err,
            task,
            move |outcome| match outcome {
                Ok(Ok(attrs)) => {
                    *out_attrs = attrs_to_c(attrs);
                    ENCORE_OK
                }
                outcome => upload_fail(&outcome, out_err),
            },
        )
    })
}

/// Abort an in-progress upload, discarding any buffered data. Safe to call
/// instead of complete. You must still call [`encore_objects_uploader_free`].
///
/// # Safety
/// `uploader` must be a valid handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_objects_uploader_abort(uploader: *mut EncoreUploader) {
    if let Some(up) = uploader.as_mut() {
        up.writer.take();
        if let Some(task) = up.task.take() {
            task.abort();
        }
    }
}

/// Free a streaming-upload handle, aborting it first if still in progress.
/// Passing NULL is a no-op.
///
/// # Safety
/// `uploader` must be a handle returned by [`encore_objects_upload_open`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_objects_uploader_free(uploader: *mut EncoreUploader) {
    if uploader.is_null() {
        return;
    }
    let mut up = Box::from_raw(uploader);
    up.writer.take();
    if let Some(task) = up.task.take() {
        task.abort();
    }
}

// ---------------------------------------------------------------------------
// Streaming download.
// ---------------------------------------------------------------------------

/// Opaque streaming-download handle. See the module docs for the lifecycle.
pub struct EncoreDownloader {
    /// Chunks, or a failure as (status code, message): a read reports the
    /// code, so that a caller can tell what failed as it can for the open.
    /// `None` while an asynchronous [`encore_objects_downloader_next`] has it.
    rx: Option<tokio::sync::mpsc::Receiver<Result<Bytes, (c_int, String)>>>,
    leftover: Bytes,
    done: bool,
    handle: tokio::runtime::Handle,
}

/// Reports a listing's failure: an invalid argument with its status, anything
/// else as a failure of `what`.
///
/// # Safety
/// `out_err` must be NULL or point to a writable `char*`.
unsafe fn list_fail(e: &objects::Error, what: &str, out_err: *mut *mut c_char) -> c_int {
    match e {
        objects::Error::InvalidArgument(msg) => {
            set_err(out_err, msg.to_string());
            ENCORE_OBJECT_INVALID_ARGUMENT
        }
        _ => {
            set_err(out_err, format!("encore: {what} failed: {e}"));
            ENCORE_ERR
        }
    }
}

/// Splits an object-storage error into the status code the C ABI reports and
/// the message that accompanies a genuine failure.
fn download_failure(e: &objects::Error) -> (c_int, String) {
    match e {
        objects::Error::NotFound => (ENCORE_OBJECT_NOT_FOUND, String::new()),
        objects::Error::PreconditionFailed => (ENCORE_OBJECT_PRECONDITION_FAILED, String::new()),
        objects::Error::Retained => (ENCORE_OBJECT_RETAINED, String::new()),
        objects::Error::InvalidArgument(msg) => (ENCORE_OBJECT_INVALID_ARGUMENT, msg.to_string()),
        other => (ENCORE_ERR, format!("encore: download failed: {other}")),
    }
}

/// Begin a download of `object`. Answers once the provider has: `*out_info` is
/// what it says of the object, and `*out` the handle its bytes are read from.
/// Returns [`ENCORE_OBJECT_NOT_FOUND`] if the object does not exist.
///
/// Pass a negative `range_offset` to read the whole object, or an offset plus a
/// `range_length` (negative for "to the end") to read only a byte range. Pass
/// a `range_last` that is not negative to read the object's last so many
/// bytes instead.
///
/// Blocks, or completes through `done`: see [`EncoreCompletion`]; the out
/// pointers must then be writable as it says.
///
/// # Safety
/// `bucket` must be valid. `object` must be a valid C string. `version` is NULL
/// or a valid C string. `out_info` must point to a writable
/// [`EncoreDownloadInfo`], `out` to a writable handle pointer, and `out_err`
/// must be writable. Neither `*out_info` nor `*out` is written on failure.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_objects_download_open(
    bucket: *mut EncoreBucket,
    parent: *const u8,
    object: *const c_char,
    version: *const c_char,
    range_offset: i64,
    range_length: i64,
    range_last: i64,
    out_info: *mut EncoreDownloadInfo,
    out: *mut *mut EncoreDownloader,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    guard(out_err, || {
        let Some(b) = bucket_ref(bucket, out_err) else {
            return ENCORE_ERR;
        };
        let cx = parent_context(parent);
        let Some(object) = cstr(object, out_err, "object name") else {
            return ENCORE_ERR;
        };
        let version = match opt_cstr(version, out_err, "version") {
            Ok(v) => v.map(str::to_owned),
            Err(()) => return ENCORE_ERR,
        };
        let range = byte_range(range_offset, range_length, range_last);

        let (bk, name) = (b.bucket.clone(), object.to_owned());
        let fut = async move {
            bk.object(name)
                .download(DownloadOptions { version, range })
                .await
        }
        .with_context(cx);
        let handle = b.handle.clone();
        complete(&b.handle, done, out_err, fut, move |res| {
            let download = match res {
                Ok(download) => download,
                Err(e) => return obj_fail(&e, out_err),
            };

            // The bytes are pumped by the runtime, for the reads to take as
            // they come: a read waits on them, not on the provider.
            let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, (c_int, String)>>(4);
            let mut stream = download.stream;
            handle.spawn(async move {
                while let Some(item) = stream.next().await {
                    let is_err = item.is_err();
                    let item = item.map_err(|e| download_failure(&e));
                    if tx.send(item).await.is_err() || is_err {
                        break;
                    }
                }
            });

            let info = download.info;
            let (etag, version) = (info.revision.etag(), info.revision.version());
            *out_info = EncoreDownloadInfo {
                etag: owned_cstring(etag.to_string()),
                version: opt_cstring(version.map(str::to_string)),
                size: info.size,
                content_type: opt_cstring(info.content_type),
                last_modified_ms: unix_ms(info.last_modified),
            };
            *out = Box::into_raw(Box::new(EncoreDownloader {
                rx: Some(rx),
                leftover: Bytes::new(),
                done: false,
                handle,
            }));
            ENCORE_OK
        })
    })
}

/// Read up to `cap` bytes of the object into `buf`, writing the number of bytes
/// produced to `*out_n`. `*out_n == 0` with [`ENCORE_OK`] signals end of
/// stream. Blocks until data is available.
///
/// # Safety
/// `downloader` must be a valid handle. `(buf, cap)` must describe a writable
/// byte range. `out_n`/`out_err` must be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_objects_downloader_read(
    downloader: *mut EncoreDownloader,
    buf: *mut u8,
    cap: usize,
    out_n: *mut usize,
    out_err: *mut *mut c_char,
) -> c_int {
    guard(out_err, || {
        let Some(dl) = downloader.as_mut() else {
            set_err(out_err, "encore: downloader handle must not be null");
            return ENCORE_ERR;
        };
        loop {
            if !dl.leftover.is_empty() {
                let n = std::cmp::min(dl.leftover.len(), cap);
                if n > 0 {
                    std::ptr::copy_nonoverlapping(dl.leftover.as_ptr(), buf, n);
                    dl.leftover = dl.leftover.split_off(n);
                }
                *out_n = n;
                return ENCORE_OK;
            }
            if dl.done {
                *out_n = 0;
                return ENCORE_OK;
            }
            let Some(rx) = dl.rx.as_mut() else {
                set_err(out_err, "encore: the downloader is being read");
                return ENCORE_ERR;
            };
            match rx.blocking_recv() {
                Some(Ok(chunk)) => dl.leftover = chunk,
                Some(Err((code, msg))) => {
                    dl.done = true;
                    if code == ENCORE_ERR || code == ENCORE_OBJECT_INVALID_ARGUMENT {
                        set_err(out_err, msg);
                    }
                    return code;
                }
                None => {
                    dl.done = true;
                    *out_n = 0;
                    return ENCORE_OK;
                }
            }
        }
    })
}

/// Read the next chunk of the object into `*out_chunk`, an owned buffer of
/// whatever size the transfer produced: what [`encore_objects_downloader_read`]
/// has buffered first, if anything. An empty chunk with [`ENCORE_OK`] signals
/// end of stream. It fails as `read` does. For a host that would rather not
/// have the library copy into its memory, which an asynchronous call cannot
/// write once it has returned.
///
/// Blocks, or completes through `done`: see [`EncoreCompletion`]. The
/// downloader's calls run one at a time.
///
/// # Safety
/// `downloader` must be a valid handle. `out_chunk` and `out_err` must be
/// writable, as `done` says.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_objects_downloader_next(
    downloader: *mut EncoreDownloader,
    out_chunk: *mut EncoreBuf,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    guard(out_err, || {
        let Some(dl) = downloader.as_mut() else {
            set_err(out_err, "encore: downloader handle must not be null");
            return ENCORE_ERR;
        };
        if out_chunk.is_null() {
            set_err(out_err, "encore: out_chunk must not be null");
            return ENCORE_ERR;
        }
        *out_chunk = EncoreBuf::empty();
        if !dl.leftover.is_empty() {
            *out_chunk = buf_from_vec(Vec::from(std::mem::take(&mut dl.leftover)));
            return ENCORE_OK;
        }
        if dl.done {
            return ENCORE_OK;
        }
        let Some(mut rx) = dl.rx.take() else {
            set_err(out_err, "encore: the downloader is being read");
            return ENCORE_ERR;
        };
        let fut = async move {
            let next = rx.recv().await;
            (rx, next)
        };
        let handle = dl.handle.clone();
        complete(&handle, done, out_err, fut, move |(rx, next)| {
            // The downloader's calls run one at a time: nothing else has it.
            let dl = &mut *downloader;
            dl.rx = Some(rx);
            match next {
                Some(Ok(chunk)) => {
                    *out_chunk = buf_from_vec(Vec::from(chunk));
                    ENCORE_OK
                }
                Some(Err((code, msg))) => {
                    dl.done = true;
                    if code == ENCORE_ERR || code == ENCORE_OBJECT_INVALID_ARGUMENT {
                        set_err(out_err, msg);
                    }
                    code
                }
                None => {
                    dl.done = true;
                    ENCORE_OK
                }
            }
        })
    })
}

/// Free a streaming-download handle. Passing NULL is a no-op. Dropping it
/// before the stream is exhausted cancels the remaining transfer.
///
/// # Safety
/// `downloader` must be a handle returned by [`encore_objects_download_open`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_objects_downloader_free(downloader: *mut EncoreDownloader) {
    if !downloader.is_null() {
        drop(Box::from_raw(downloader));
    }
}

// ---------------------------------------------------------------------------
// Listing.
// ---------------------------------------------------------------------------

/// Opaque bucket-listing iterator handle.
pub struct EncoreObjectLister {
    /// `None` while an asynchronous [`encore_objects_lister_next`] has it.
    rx: Option<tokio::sync::mpsc::Receiver<Result<ListEntry, objects::Error>>>,
    /// The task listing from the provider, stopped when the handle is freed.
    task: tokio::task::JoinHandle<()>,
    handle: tokio::runtime::Handle,
}

impl Drop for EncoreObjectLister {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Begin listing the bucket's objects, optionally filtered by `prefix` and
/// capped at `limit` (0 means unlimited).
///
/// # Safety
/// `bucket` must be valid. `prefix` is NULL or a valid C string. `out_err` must
/// be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_objects_list_open(
    bucket: *mut EncoreBucket,
    parent: *const u8,
    prefix: *const c_char,
    delimiter: *const c_char,
    limit: u64,
    out_err: *mut *mut c_char,
) -> *mut EncoreObjectLister {
    let Some(b) = bucket_ref(bucket, out_err) else {
        return std::ptr::null_mut();
    };
    let cx = parent_context(parent);
    let prefix = match opt_cstr(prefix, out_err, "prefix") {
        Ok(v) => v.map(str::to_owned),
        Err(()) => return std::ptr::null_mut(),
    };

    let delimiter = match opt_cstr(delimiter, out_err, "delimiter") {
        Ok(v) => v.map(str::to_owned),
        Err(()) => return std::ptr::null_mut(),
    };

    let options = ListOptions {
        prefix,
        limit: if limit == 0 { None } else { Some(limit) },
        delimiter,
    };

    let (tx, rx) = tokio::sync::mpsc::channel::<Result<ListEntry, objects::Error>>(8);
    let bk = b.bucket.clone();
    let task = b.handle.spawn(
        async move {
            match bk.list(options).await {
                Ok(mut it) => {
                    while let Some(item) = it.next().await {
                        let is_err = item.is_err();
                        if tx.send(item).await.is_err() || is_err {
                            break;
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e)).await;
                }
            }
        }
        .with_context(cx),
    );

    Box::into_raw(Box::new(EncoreObjectLister {
        rx: Some(rx),
        task,
        handle: b.handle.clone(),
    }))
}

/// Fetch the next list entry into `*out_entry`. Writes `true` to `*out_has` if
/// an entry was produced, or `false` at end of listing (in which case
/// `*out_entry` is left untouched). Waits until the next entry is available.
///
/// Blocks, or completes through `done`: see [`EncoreCompletion`]. The
/// lister's calls run one at a time.
///
/// # Safety
/// `lister` must be a valid handle. `out_entry` must point to a writable
/// [`EncoreListEntry`]. `out_has`/`out_err` must be writable, as `done` says.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_objects_lister_next(
    lister: *mut EncoreObjectLister,
    out_entry: *mut EncoreListEntry,
    out_has: *mut bool,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    guard(out_err, || {
        let Some(it) = lister.as_mut() else {
            set_err(out_err, "encore: lister handle must not be null");
            return ENCORE_ERR;
        };
        let Some(mut rx) = it.rx.take() else {
            set_err(out_err, "encore: the lister is being read");
            return ENCORE_ERR;
        };
        let fut = async move {
            let next = rx.recv().await;
            (rx, next)
        };
        let handle = it.handle.clone();
        complete(&handle, done, out_err, fut, move |(rx, next)| {
            // The lister's calls run one at a time: nothing else has it.
            (*lister).rx = Some(rx);
            match next {
                Some(Ok(entry)) => {
                    *out_entry = EncoreListEntry {
                        name: owned_cstring(entry.name),
                        size: entry.size,
                        etag: owned_cstring(entry.etag),
                        last_modified_ms: unix_ms(entry.last_modified),
                        is_prefix: entry.is_prefix,
                    };
                    *out_has = true;
                    ENCORE_OK
                }
                Some(Err(e)) => list_fail(&e, "list", out_err),
                None => {
                    *out_has = false;
                    ENCORE_OK
                }
            }
        })
    })
}

/// Free a bucket-listing handle. Passing NULL is a no-op.
///
/// # Safety
/// `lister` must be a handle returned by [`encore_objects_list_open`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_objects_lister_free(lister: *mut EncoreObjectLister) {
    if !lister.is_null() {
        drop(Box::from_raw(lister));
    }
}

// ---------------------------------------------------------------------------
// Attribute updates and retention.
// ---------------------------------------------------------------------------

/// Replace some of an object's attributes, and write the result to `*out`.
///
/// `attrs_json` is a JSON object with any of `contentType`, `cacheControl`,
/// `contentDisposition` (a field left out is unchanged, `""` clears it, and
/// a cleared content type is `application/octet-stream`),
/// `metadata` (replaces the whole map), `version` and `ifMatch`.
///
/// Blocks, or completes through `done`: see [`EncoreCompletion`]; the out
/// pointers must then be writable as it says.
///
/// # Safety
/// See [`encore_objects_attrs`]; `attrs_json` is NULL or a valid C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_objects_update_attrs(
    bucket: *mut EncoreBucket,
    parent: *const u8,
    object: *const c_char,
    attrs_json: *const c_char,
    out: *mut EncoreObjectAttrs,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    guard(out_err, || {
        let Some(b) = bucket_ref(bucket, out_err) else {
            return ENCORE_ERR;
        };
        let cx = parent_context(parent);
        let Some(object) = cstr(object, out_err, "object name") else {
            return ENCORE_ERR;
        };
        let u = match parse_json::<UpdateAttrsJson>(attrs_json, "attributes") {
            Ok(u) => u,
            Err(e) => return obj_fail(&e, out_err),
        };
        let attrs = UpdateAttrs {
            content_type: u.content_type,
            cache_control: u.cache_control,
            content_disposition: u.content_disposition,
            metadata: u.metadata,
        };
        let options = UpdateAttrsOptions {
            version: u.version,
            if_match: u.if_match.map(Revision::from),
        };
        let (bk, name) = (b.bucket.clone(), object.to_owned());
        let fut =
            async move { bk.object(name).update_attrs(attrs, options).await }.with_context(cx);
        complete(&b.handle, done, out_err, fut, move |res| match res {
            Ok(attrs) => {
                *out = attrs_to_c(attrs);
                ENCORE_OK
            }
            Err(e) => obj_fail(&e, out_err),
        })
    })
}

/// Keep an object until `until_ms` (Unix milliseconds) at least, and write
/// its attributes to `*out`. A time earlier than the object's retain-until
/// time is [`ENCORE_OBJECT_INVALID_ARGUMENT`].
///
/// Blocks, or completes through `done`: see [`EncoreCompletion`]; the out
/// pointers must then be writable as it says.
///
/// # Safety
/// See [`encore_objects_attrs`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_objects_extend_retention(
    bucket: *mut EncoreBucket,
    parent: *const u8,
    object: *const c_char,
    version: *const c_char,
    until_ms: i64,
    out: *mut EncoreObjectAttrs,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    guard(out_err, || {
        let Some(b) = bucket_ref(bucket, out_err) else {
            return ENCORE_ERR;
        };
        let cx = parent_context(parent);
        let Some(object) = cstr(object, out_err, "object name") else {
            return ENCORE_ERR;
        };
        let version = match opt_cstr(version, out_err, "version") {
            Ok(v) => v.map(str::to_owned),
            Err(()) => return ENCORE_ERR,
        };
        let Some(until) = from_unix_ms(until_ms) else {
            return obj_fail(
                &objects::Error::InvalidArgument("a retain-until time is required".into()),
                out_err,
            );
        };
        let (bk, name) = (b.bucket.clone(), object.to_owned());
        let fut = async move {
            bk.object(name)
                .extend_retention(until, ExtendRetentionOptions { version })
                .await
        }
        .with_context(cx);
        complete(&b.handle, done, out_err, fut, move |res| match res {
            Ok(attrs) => {
                *out = attrs_to_c(attrs);
                ENCORE_OK
            }
            Err(e) => obj_fail(&e, out_err),
        })
    })
}

// ---------------------------------------------------------------------------
// Version listing.
// ---------------------------------------------------------------------------

/// Opaque version-listing iterator handle.
pub struct EncoreVersionLister {
    /// `None` while an asynchronous [`encore_objects_version_lister_next`]
    /// has it.
    rx: Option<tokio::sync::mpsc::Receiver<Result<ObjectVersion, objects::Error>>>,
    /// The task listing from the provider, stopped when the handle is freed.
    task: tokio::task::JoinHandle<()>,
    handle: tokio::runtime::Handle,
}

impl Drop for EncoreVersionLister {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Begin listing every stored version of the bucket's objects, optionally
/// filtered by `prefix` and capped at `limit` (0 means unlimited). Versions
/// come by name, then newest first.
///
/// # Safety
/// `bucket` must be valid. `prefix` is NULL or a valid C string. `out_err` must
/// be writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_objects_list_versions_open(
    bucket: *mut EncoreBucket,
    parent: *const u8,
    prefix: *const c_char,
    limit: u64,
    out_err: *mut *mut c_char,
) -> *mut EncoreVersionLister {
    let Some(b) = bucket_ref(bucket, out_err) else {
        return std::ptr::null_mut();
    };
    let cx = parent_context(parent);
    let prefix = match opt_cstr(prefix, out_err, "prefix") {
        Ok(v) => v.map(str::to_owned),
        Err(()) => return std::ptr::null_mut(),
    };
    let options = ListOptions {
        prefix,
        limit: if limit == 0 { None } else { Some(limit) },
        delimiter: None,
    };

    let (tx, rx) = tokio::sync::mpsc::channel::<Result<ObjectVersion, objects::Error>>(8);
    let bk = b.bucket.clone();
    let task = b.handle.spawn(
        async move {
            match bk.list_versions(options).await {
                Ok(mut it) => {
                    while let Some(item) = it.next().await {
                        let is_err = item.is_err();
                        if tx.send(item).await.is_err() || is_err {
                            break;
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e)).await;
                }
            }
        }
        .with_context(cx),
    );

    Box::into_raw(Box::new(EncoreVersionLister {
        rx: Some(rx),
        task,
        handle: b.handle.clone(),
    }))
}

/// Fetch the next version into `*out_version`. Writes `true` to `*out_has` if
/// one was produced, or `false` at the end. Waits until the next is ready.
///
/// Blocks, or completes through `done`: see [`EncoreCompletion`]. The
/// lister's calls run one at a time.
///
/// # Safety
/// `lister` must be a valid handle. `out_version` must point to a writable
/// [`EncoreObjectVersion`]. `out_has`/`out_err` must be writable, as `done`
/// says.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_objects_version_lister_next(
    lister: *mut EncoreVersionLister,
    out_version: *mut EncoreObjectVersion,
    out_has: *mut bool,
    out_err: *mut *mut c_char,
    done: EncoreCompletion,
) -> c_int {
    guard(out_err, || {
        let Some(it) = lister.as_mut() else {
            set_err(out_err, "encore: lister handle must not be null");
            return ENCORE_ERR;
        };
        let Some(mut rx) = it.rx.take() else {
            set_err(out_err, "encore: the lister is being read");
            return ENCORE_ERR;
        };
        let fut = async move {
            let next = rx.recv().await;
            (rx, next)
        };
        let handle = it.handle.clone();
        complete(&handle, done, out_err, fut, move |(rx, next)| {
            // The lister's calls run one at a time: nothing else has it.
            (*lister).rx = Some(rx);
            match next {
                Some(Ok(v)) => {
                    *out_version = EncoreObjectVersion {
                        name: owned_cstring(v.name),
                        version: opt_cstring(v.version),
                        size: v.size,
                        etag: owned_cstring(v.etag),
                        latest: v.latest,
                        last_modified_ms: unix_ms(v.last_modified),
                    };
                    *out_has = true;
                    ENCORE_OK
                }
                Some(Err(e)) => list_fail(&e, "listing versions", out_err),
                None => {
                    *out_has = false;
                    ENCORE_OK
                }
            }
        })
    })
}

/// Free a version-listing handle. Passing NULL is a no-op.
///
/// # Safety
/// `lister` must be a handle returned by [`encore_objects_list_versions_open`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_objects_version_lister_free(lister: *mut EncoreVersionLister) {
    if !lister.is_null() {
        drop(Box::from_raw(lister));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;

    #[test]
    fn a_delete_revision_needs_its_etag() {
        let etag = CString::new("e").unwrap();
        let version = CString::new("7").unwrap();
        let mut err: *mut c_char = std::ptr::null_mut();
        let null = std::ptr::null();
        unsafe {
            assert!(matches!(if_match_arg(null, null, &mut err), Ok(None)));
            let rev = if_match_arg(etag.as_ptr(), version.as_ptr(), &mut err)
                .ok()
                .flatten()
                .unwrap();
            assert_eq!(
                (rev.etag.as_str(), rev.version.as_deref()),
                ("e", Some("7"))
            );
            assert!(matches!(
                if_match_arg(etag.as_ptr(), null, &mut err),
                Ok(Some(Revision { version: None, .. }))
            ));
            assert!(matches!(
                if_match_arg(null, version.as_ptr(), &mut err),
                Err(ENCORE_OBJECT_INVALID_ARGUMENT)
            ));
            assert!(!err.is_null());
            encore_string_free(err);
        }
    }

    /// The bucket "files" on the GCS endpoint at `endpoint`.
    fn gcs_bucket(rt: &tokio::runtime::Runtime, endpoint: String) -> EncoreBucket {
        use crate::encore::runtime::v1 as pb;

        let cluster = pb::BucketCluster {
            rid: "bucket-cluster:local".into(),
            buckets: vec![pb::Bucket {
                rid: "bucket:files".into(),
                encore_name: "files".into(),
                cloud_name: "files".into(),
                ..Default::default()
            }],
            provider: Some(pb::bucket_cluster::Provider::Gcs(pb::bucket_cluster::Gcs {
                endpoint: Some(endpoint),
                anonymous: true,
                local_sign: None,
            })),
        };
        let manager = rt.block_on(async {
            objects::Manager::new(
                &crate::secrets::Manager::new(vec![], &[]),
                crate::telemetry::Pipeline::noop(),
                vec![cluster],
                None,
                crate::resolver::InstanceStrategy::SharedDefault,
            )
        });
        EncoreBucket {
            bucket: Arc::new(manager.bucket("files".into()).unwrap()),
            handle: rt.handle().clone(),
        }
    }

    /// An upload the core refuses ends before it reads its data. A write that
    /// finds it ended reports why, as complete then does, rather than that it
    /// stopped reading: the caller tests the error it gets first.
    #[test]
    fn a_refused_upload_reports_why_from_write_and_complete() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        // Never contacted: the core refuses the upload first.
        let mut bucket = gcs_bucket(&rt, "http://127.0.0.1:1".into());
        let name = CString::new("refused").unwrap();
        let options = CString::new(r#"{"storageClass":"auto"}"#).unwrap();
        let chunk = b"data";
        let mut err: *mut c_char = std::ptr::null_mut();
        let take_err = |err: &mut *mut c_char| unsafe {
            assert!(!err.is_null());
            let msg = std::ffi::CStr::from_ptr(*err)
                .to_string_lossy()
                .into_owned();
            encore_string_free(*err);
            *err = std::ptr::null_mut();
            msg
        };
        unsafe {
            let up = encore_objects_upload_open(
                &mut bucket,
                std::ptr::null(),
                name.as_ptr(),
                options.as_ptr(),
                &mut err,
            );
            assert!(!up.is_null());
            // Time for the upload to end, as it may before any write lands.
            std::thread::sleep(Duration::from_millis(100));
            for _ in 0..2 {
                assert_eq!(
                    encore_objects_uploader_write(
                        up,
                        chunk.as_ptr(),
                        chunk.len(),
                        &mut err,
                        EncoreCompletion::BLOCK,
                    ),
                    ENCORE_OBJECT_INVALID_ARGUMENT
                );
                let msg = take_err(&mut err);
                assert!(msg.contains("auto"), "write reported {msg:?}");
            }
            let mut attrs: EncoreObjectAttrs = std::mem::zeroed();
            assert_eq!(
                encore_objects_uploader_complete(up, &mut attrs, &mut err, EncoreCompletion::BLOCK),
                ENCORE_OBJECT_INVALID_ARGUMENT
            );
            let msg = take_err(&mut err);
            assert!(msg.contains("auto"), "complete reported {msg:?}");
            assert_eq!(
                encore_objects_uploader_complete(up, &mut attrs, &mut err, EncoreCompletion::BLOCK),
                ENCORE_ERR
            );
            take_err(&mut err);
            encore_objects_uploader_free(up);
        }
    }

    /// Whether `body` holds a multipart body's closing delimiter, which GCS
    /// takes as the end of the data: "--encore_<32 hex digits>--".
    fn has_closing_delimiter(body: &[u8]) -> bool {
        body.windows(43)
            .any(|w| w.starts_with(b"--encore_") && w.ends_with(b"--"))
    }

    /// An upload aborted and freed, as Go's `Writer.Abort` does, must not go on
    /// to send the rest of its body: GCS would store what had been written over
    /// the object.
    #[test]
    fn an_aborted_upload_never_sends_a_complete_body() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncReadExt;

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        // A GCS endpoint that counts the bodies that arrive complete, and
        // answers those as GCS does a stored object.
        let completed = Arc::new(AtomicUsize::new(0));
        let endpoint = rt.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let completed = completed.clone();
            tokio::spawn(async move {
                loop {
                    let (mut sock, _) = listener.accept().await.unwrap();
                    let completed = completed.clone();
                    tokio::spawn(async move {
                        let mut body = Vec::new();
                        let mut buf = [0u8; 8192];
                        while let Ok(n @ 1..) = sock.read(&mut buf).await {
                            body.extend_from_slice(&buf[..n]);
                            if has_closing_delimiter(&body) {
                                completed.fetch_add(1, Ordering::SeqCst);
                                let json = r#"{"name":"kept","bucket":"files","generation":"1","size":"700","etag":"x","updated":"2026-01-01T00:00:00Z"}"#;
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
                                    json.len()
                                );
                                let _ = sock.write_all(resp.as_bytes()).await;
                                return;
                            }
                        }
                    });
                }
            });
            format!("http://{addr}")
        });
        let mut bucket = gcs_bucket(&rt, endpoint);
        let name = CString::new("kept").unwrap();
        let chunk = b"partial".repeat(100);
        let mut err: *mut c_char = std::ptr::null_mut();
        let open_and_write = |bucket: &mut EncoreBucket, err: &mut *mut c_char| unsafe {
            let up = encore_objects_upload_open(
                bucket,
                std::ptr::null(),
                name.as_ptr(),
                std::ptr::null(),
                err,
            );
            assert!(!up.is_null());
            assert_eq!(
                encore_objects_uploader_write(
                    up,
                    chunk.as_ptr(),
                    chunk.len(),
                    err,
                    EncoreCompletion::BLOCK,
                ),
                ENCORE_OK
            );
            up
        };

        // Completed, an upload sends its whole body.
        unsafe {
            let up = open_and_write(&mut bucket, &mut err);
            let mut attrs: EncoreObjectAttrs = std::mem::zeroed();
            assert_eq!(
                encore_objects_uploader_complete(up, &mut attrs, &mut err, EncoreCompletion::BLOCK),
                ENCORE_OK
            );
            encore_object_attrs_free(attrs);
            encore_objects_uploader_free(up);
        }
        assert_eq!(completed.load(Ordering::SeqCst), 1);

        let n = 50;
        for _ in 0..n {
            unsafe {
                let up = open_and_write(&mut bucket, &mut err);
                // Let the request start streaming, as a slow producer would.
                std::thread::sleep(Duration::from_millis(20));
                encore_objects_uploader_abort(up);
                encore_objects_uploader_free(up);
            }
        }
        // Time for whatever still reads the aborted uploads to send the rest.
        std::thread::sleep(Duration::from_secs(2));
        let sent = completed.load(Ordering::SeqCst) - 1;
        assert_eq!(
            sent, 0,
            "{sent} of {n} aborted uploads sent a complete body"
        );
    }
}
