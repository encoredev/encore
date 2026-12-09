//! Metadata initialization/scrubbing and URL helpers (port of `meta.go`).

use super::types::{Bucket, Object};

/// The emulator base URL, including trailing slash; e.g.
/// `https://www.googleapis.com/`. An empty value means the caller does not care
/// about the computed object/bucket URLs (`dontNeedUrls` in Go).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BaseUrl(pub String);

impl BaseUrl {
    /// The base URL the caller doesn't care about object meta URLs for.
    pub fn none() -> Self {
        BaseUrl(String::new())
    }

    pub fn is_none(&self) -> bool {
        self.0.is_empty()
    }
}

/// Normalize the base URL, mapping `storage.googleapis.com` to
/// `www.googleapis.com` (port of `normalizeBaseUrl`).
fn normalize_base_url(base: &BaseUrl) -> &str {
    match base.0.as_str() {
        "" | "https://storage.googleapis.com/" => "https://www.googleapis.com/",
        "http://storage.googleapis.com/" => "http://www.googleapis.com/",
        other => other,
    }
}

/// Returns the URL for a bucket.
pub fn bucket_url(base: &BaseUrl, bucket: &str) -> String {
    format!("{}storage/v1/b/{}", normalize_base_url(base), bucket)
}

/// Returns the URL for an object.
pub fn object_url(base: &BaseUrl, bucket: &str, filename: &str) -> String {
    format!(
        "{}storage/v1/b/{}/o/{}",
        normalize_base_url(base),
        bucket,
        filename
    )
}

/// Default bucket metadata for the given name and base url (port of `BucketMeta`).
pub fn bucket_meta(base: &BaseUrl, bucket: &str) -> Bucket {
    Bucket {
        kind: "storage#bucket".to_string(),
        name: bucket.to_string(),
        self_link: bucket_url(base, bucket),
        storage_class: "STANDARD".to_string(),
        updated: String::new(),
        ..Default::default()
    }
}

/// Content type inferred from the filename extension, mirroring Go's
/// `mime.TypeByExtension`. Returns an empty string when unknown.
fn content_type_by_ext(filename: &str) -> String {
    match filename.rsplit('.').next() {
        Some(ext) if ext != filename => mime_guess::from_ext(ext)
            .first_raw()
            .map(|s| s.to_string())
            .unwrap_or_default(),
        _ => String::new(),
    }
}

/// "Bakes" metadata with intrinsic values and removes fields that are intrinsic
/// / computed (port of `InitScrubbedMeta`).
pub fn init_scrubbed_meta(meta: &mut Object, filename: &str) {
    if meta.content_type.is_empty() {
        meta.content_type = content_type_by_ext(filename);
    }
    meta.name = filename.to_string();
    scrub_meta(meta);
}

/// "Bakes" metadata with intrinsic values, including computed links (port of
/// `InitMetaWithUrls`).
pub fn init_meta_with_urls(
    base: &BaseUrl,
    meta: &mut Object,
    bucket: &str,
    filename: &str,
    size: u64,
) {
    meta.bucket = bucket.to_string();
    if meta.content_type.is_empty() {
        meta.content_type = content_type_by_ext(filename);
    }
    meta.kind = "storage#object".to_string();
    meta.media_link = format!("{}?alt=media", object_url(base, bucket, filename));
    meta.name = filename.to_string();
    meta.self_link = object_url(base, bucket, filename);
    meta.size = size;
    // Stored with each generation; one written before classes were kept is
    // in the standard class.
    if meta.storage_class.is_empty() {
        meta.storage_class = "STANDARD".to_string();
    }
}

/// Removes fields that are intrinsic / computed for minimal storage (port of
/// `ScrubMeta`). The storage class is kept: it is the generation's own.
pub fn scrub_meta(meta: &mut Object) {
    meta.bucket = String::new();
    meta.kind = String::new();
    meta.media_link = String::new();
    meta.self_link = String::new();
    meta.size = 0;
    meta.retention_expiration_time = String::new();
}
