use async_stream::try_stream;
use futures::TryStreamExt;
use gcloud_storage::sign::SignBy;
use gcloud_storage::sign::SignedURLOptions;
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;
use tokio::io::AsyncRead;

use crate::encore::runtime::v1 as pb;
use crate::objects::{
    AttrsOptions, ByteRange, DeleteOptions, Download, DownloadInfo, DownloadOptions,
    DownloadStream, DownloadUrlOptions, Error, ExistsOptions, ExtendRetentionOptions, ListEntry,
    ListOptions, ObjectAttrs, ObjectVersion, PublicUrlError, Revision, StorageClass, UpdateAttrs,
    UpdateAttrsOptions, UploadPreconditions, UploadUrlOptions,
};
use crate::{CloudName, EncoreName, objects};
use gcloud_storage as gcs;

use super::raw::{self, attrs_body, attrs_from_json};
use super::{Clients, LazyGCSClient};

/// Metadata larger than this is fine on GCS but refused by S3: a local run
/// warns about it, once per bucket.
const PORTABLE_METADATA_LIMIT: usize = 2 * 1024;

/// What an object's name is escaped by in a signed URL: every byte but an
/// unreserved one (`A-Z a-z 0-9 - . _ ~`) and `/`, as a V4 signature's
/// canonical request names the object. gcloud-storage takes the name
/// as a URL path, which leaves a `%` as it is (`100%.txt` makes a URL no
/// strict client parses), and signs a `+` as `%20`, a space, though the URL
/// holds the `+`. Escaped first, the name has neither to read wrong, and the
/// path it signs is the one the URL holds.
const SIGNED_NAME: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~')
    .remove(b'/');

#[derive(Debug)]
pub struct Bucket {
    client: Arc<LazyGCSClient>,
    encore_name: EncoreName,
    cloud_name: CloudName,
    public_base_url: Option<String>,
    key_prefix: Option<String>,
    local_sign: Option<LocalSignOptions>,
    /// `Some(false)` for a bucket declared unversioned.
    versioned: Option<bool>,
    default_storage_class: Option<StorageClass>,
    /// Whether a local run has warned about metadata only GCS accepts.
    warned_metadata: AtomicBool,
}

#[derive(Debug)]
pub struct LocalSignOptions {
    base_url: String,
    access_id: String,
    private_key: String,
}

fn local_sign_config_from_client(client: &LazyGCSClient) -> Option<LocalSignOptions> {
    client.cfg.local_sign.as_ref().map(|cfg| LocalSignOptions {
        base_url: cfg.base_url.clone(),
        access_id: cfg.access_id.clone(),
        private_key: cfg.private_key.clone(),
    })
}

impl Bucket {
    pub(super) fn new(client: Arc<LazyGCSClient>, cfg: &pb::Bucket) -> Self {
        let local_sign = local_sign_config_from_client(&client);
        Self {
            client,
            encore_name: cfg.encore_name.clone().into(),
            cloud_name: cfg.cloud_name.clone().into(),
            public_base_url: cfg.public_base_url.clone(),
            key_prefix: cfg.key_prefix.clone(),
            local_sign,
            versioned: cfg.versioned,
            default_storage_class: StorageClass::from_config(cfg.default_storage_class),
            warned_metadata: AtomicBool::new(false),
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

    async fn clients(&self) -> Result<Arc<Clients>, Error> {
        match self.client.get().await {
            Ok(clients) => Ok(clients.clone()),
            Err(err) => Err(Error::Internal(anyhow::anyhow!(
                "unable to resolve client: {}",
                err
            ))),
        }
    }

    fn is_auto(&self) -> bool {
        self.default_storage_class == Some(StorageClass::Auto)
    }

    /// The class name to give an object written with `class`, or with the
    /// bucket's default class when `None`.
    fn class_for(&self, class: Option<StorageClass>) -> Option<&'static str> {
        if self.is_auto() {
            return None;
        }
        class
            .or(self.default_storage_class)
            .and_then(raw::class_name)
    }

    /// The attributes of an object resource of this bucket.
    fn attrs(&self, obj: &Value) -> ObjectAttrs {
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let name = self.strip_prefix(Cow::Owned(name)).into_owned();
        attrs_from_json(obj, name, self.is_auto())
    }

    /// Warns, in a local run, about metadata S3 would refuse.
    fn warn_unportable_metadata(&self, metadata: &BTreeMap<String, String>) {
        if self.local_sign.is_none() {
            return;
        }
        let size: usize = metadata.iter().map(|(k, v)| k.len() + v.len()).sum();
        if size > PORTABLE_METADATA_LIMIT && !self.warned_metadata.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                "metadata on an object in bucket {} is {size} bytes: allowed on GCP and Encore Cloud, refused on AWS (2 KiB)",
                self.encore_name
            );
        }
    }

    fn list_page_request(
        &self,
        options: &ListOptions,
    ) -> gcs::http::objects::list::ListObjectsRequest {
        let mut prefix = self.key_prefix.clone();
        if let Some(p) = &options.prefix {
            prefix = Some(prefix.unwrap_or_default() + p);
        }
        gcs::http::objects::list::ListObjectsRequest {
            bucket: self.cloud_name.to_string(),
            prefix,
            delimiter: options.delimiter.clone(),
            ..Default::default()
        }
    }
}

/// The `ifGenerationMatch` a precondition sets, if any.
fn generation_precondition(pre: Option<&UploadPreconditions>) -> Result<Option<i64>, Error> {
    let Some(pre) = pre else { return Ok(None) };
    if pre.not_exists == Some(true) {
        return Ok(Some(0));
    }
    match &pre.if_match {
        Some(rev) => Ok(Some(revision_generation(rev)?)),
        None => Ok(None),
    }
}

/// The generation an `if_match` revision names. GCS compares generations,
/// which every GCS object has.
fn revision_generation(rev: &Revision) -> Result<i64, Error> {
    match &rev.version {
        Some(version) => parse_version(version.clone()),
        None => Err(Error::invalid(
            "an if-match precondition on GCS needs the object's version",
        )),
    }
}

impl objects::BucketImpl for Bucket {
    fn name(&self) -> &EncoreName {
        &self.encore_name
    }

    fn provider(&self) -> Option<&'static str> {
        Some(crate::telemetry::semconv::value::encore_bucket_provider::GCS)
    }

    fn metadata_limit(&self) -> usize {
        objects::validate::DEFAULT_METADATA_LIMIT
    }

    fn default_storage_class(&self) -> Option<StorageClass> {
        self.default_storage_class
    }

    fn object(self: Arc<Self>, name: String) -> Arc<dyn objects::ObjectImpl> {
        Arc::new(Object {
            bkt: self,
            key: name,
        })
    }

    fn list(
        self: Arc<Self>,
        options: ListOptions,
    ) -> Pin<Box<dyn Future<Output = Result<objects::ListStream, objects::Error>> + Send + 'static>>
    {
        Box::pin(async move {
            let clients = self.clients().await?;

            const DEFAULT_MAX_RESULTS: u64 = 1000;
            let s: objects::ListStream = Box::new(try_stream! {
                let mut total_seen = 0;
                let mut req = self.list_page_request(&options);
                req.max_results = Some(options.limit.unwrap_or(DEFAULT_MAX_RESULTS).min(DEFAULT_MAX_RESULTS) as i32);

                'PageLoop:
                loop {
                    let resp = clients.storage.list_objects(&req).await.map_err(map_err)?;

                    // Each page's objects and prefixes are sorted, and pages
                    // split in name order, so merging each page keeps the
                    // whole listing sorted.
                    let mut entries: Vec<ListEntry> = resp
                        .items
                        .unwrap_or_default()
                        .into_iter()
                        .map(|obj| ListEntry {
                            name: self.strip_prefix(Cow::Owned(obj.name)).into_owned(),
                            size: obj.size as u64,
                            etag: obj.etag,
                            last_modified: obj.time_created.map(SystemTime::from),
                            is_prefix: false,
                        })
                        .chain(resp.prefixes.unwrap_or_default().into_iter().map(|p| {
                            ListEntry::prefix(self.strip_prefix(Cow::Owned(p)).into_owned())
                        }))
                        .collect();
                    entries.sort_by(|a, b| a.name.cmp(&b.name));

                    for entry in entries {
                        total_seen += 1;
                        if options.limit.is_some_and(|limit| total_seen > limit) {
                            break 'PageLoop;
                        }
                        yield entry;
                    }

                    req.page_token = resp.next_page_token;

                    // Are we close to being done? If so, adjust the max_results
                    // to avoid over-fetching.
                    if let Some(limit) = options.limit {
                        if total_seen >= limit {
                            break 'PageLoop;
                        }
                        let remaining = limit - total_seen;
                        req.max_results = Some(remaining.min(DEFAULT_MAX_RESULTS) as i32);
                    }

                    if req.page_token.is_none() {
                        break;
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
            let clients = self.clients().await?;
            let versioned = self.versioned != Some(false);

            let s: objects::VersionStream = Box::new(try_stream! {
                let mut req = self.list_page_request(&options);
                req.versions = Some(versioned);
                req.max_results = Some(1000);
                let mut total_seen = 0u64;

                // GCS lists one name's versions together; buffer them to
                // put the newest first.
                let mut pending: Vec<ObjectVersion> = Vec::new();

                'PageLoop:
                loop {
                    let resp = clients.storage.list_objects(&req).await.map_err(map_err)?;
                    for obj in resp.items.unwrap_or_default() {
                        let version = ObjectVersion {
                            name: self.strip_prefix(Cow::Owned(obj.name)).into_owned(),
                            version: Some(obj.generation.to_string()),
                            size: obj.size as u64,
                            etag: obj.etag,
                            latest: obj.time_deleted.is_none(),
                            last_modified: obj.time_created.map(SystemTime::from),
                        };
                        if pending.first().is_some_and(|p| p.name != version.name) {
                            for v in take_newest_first(&mut pending) {
                                total_seen += 1;
                                if options.limit.is_some_and(|limit| total_seen > limit) {
                                    break 'PageLoop;
                                }
                                yield v;
                            }
                        }
                        pending.push(version);
                    }

                    req.page_token = resp.next_page_token;
                    if req.page_token.is_none() {
                        for v in take_newest_first(&mut pending) {
                            total_seen += 1;
                            if options.limit.is_some_and(|limit| total_seen > limit) {
                                break 'PageLoop;
                            }
                            yield v;
                        }
                        break;
                    }
                }
            });
            Ok(s)
        })
    }
}

/// One name's versions, newest first.
fn take_newest_first(pending: &mut Vec<ObjectVersion>) -> Vec<ObjectVersion> {
    let mut versions = std::mem::take(pending);
    let generation = |v: &ObjectVersion| {
        v.version
            .as_deref()
            .and_then(|g| g.parse::<i64>().ok())
            .unwrap_or_default()
    };
    versions.sort_by_key(|v| std::cmp::Reverse(generation(v)));
    versions
}

#[derive(Debug)]
struct Object {
    bkt: Arc<Bucket>,
    key: String,
}

impl Object {
    fn cloud_key(&self) -> String {
        self.bkt.obj_name(Cow::Borrowed(&self.key)).into_owned()
    }
}

impl objects::ObjectImpl for Object {
    fn bucket_name(&self) -> &EncoreName {
        &self.bkt.encore_name
    }

    fn key(&self) -> &str {
        &self.key
    }

    fn attrs(
        self: Arc<Self>,
        options: AttrsOptions,
    ) -> Pin<Box<dyn Future<Output = Result<ObjectAttrs, Error>> + Send>> {
        Box::pin(async move {
            let clients = self.bkt.clients().await?;
            let generation = options.version.map(parse_version).transpose()?;
            let obj = clients
                .raw
                .get(&self.bkt.cloud_name, &self.cloud_key(), generation)
                .await?;
            Ok(self.bkt.attrs(&obj))
        })
    }

    fn signed_upload_url(
        self: Arc<Self>,
        options: UploadUrlOptions,
    ) -> Pin<Box<dyn Future<Output = Result<String, Error>> + Send>> {
        let gcs_opts = SignedURLOptions {
            method: gcs::sign::SignedURLMethod::PUT,
            expires: options.ttl,
            start_time: Some(SystemTime::now()),
            ..Default::default()
        };
        self.signed_url(gcs_opts)
    }

    fn signed_download_url(
        self: Arc<Self>,
        options: DownloadUrlOptions,
    ) -> Pin<Box<dyn Future<Output = Result<String, Error>> + Send>> {
        let gcs_opts = SignedURLOptions {
            method: gcs::sign::SignedURLMethod::GET,
            expires: options.ttl,
            start_time: Some(SystemTime::now()),
            ..Default::default()
        };
        self.signed_url(gcs_opts)
    }

    fn exists(
        self: Arc<Self>,
        options: ExistsOptions,
    ) -> Pin<Box<dyn Future<Output = Result<bool, Error>> + Send>> {
        Box::pin(async move {
            let clients = self.bkt.clients().await?;
            let mut req = gcs::http::objects::get::GetObjectRequest {
                bucket: self.bkt.cloud_name.to_string(),
                object: self.cloud_key(),
                ..Default::default()
            };

            if let Some(version) = options.version {
                req.generation = Some(parse_version(version)?);
            }

            match clients.storage.get_object(&req).await.map_err(map_err) {
                Ok(_obj) => Ok(true),
                Err(Error::NotFound) => Ok(false),
                Err(err) => Err(err),
            }
        })
    }

    fn upload(
        self: Arc<Self>,
        data: Box<dyn AsyncRead + Unpin + Send + Sync + 'static>,
        opts: objects::UploadOptions,
    ) -> Pin<Box<dyn Future<Output = Result<ObjectAttrs, Error>> + Send>> {
        Box::pin(async move {
            let clients = self.bkt.clients().await?;
            self.bkt.warn_unportable_metadata(&opts.metadata);

            let mut query = vec![];
            if let Some(generation) = generation_precondition(opts.preconditions.as_ref())? {
                query.push(("ifGenerationMatch", generation.to_string()));
            }

            let mut body = attrs_body(
                opts.content_type.as_deref(),
                opts.cache_control.as_deref(),
                opts.content_disposition.as_deref(),
                &opts.metadata,
            );
            body.insert("name".into(), json!(self.cloud_key()));
            if let Some(class) = self.bkt.class_for(opts.storage_class) {
                body.insert("storageClass".into(), json!(class));
            }
            if let Some(until) = opts.retain_until {
                body.insert(
                    "retention".into(),
                    json!({"mode": "Unlocked", "retainUntilTime": raw::rfc3339(until)}),
                );
            }

            let obj = clients
                .raw
                .upload(&self.bkt.cloud_name, &query, Value::Object(body), data)
                .await?;
            Ok(self.bkt.attrs(&obj))
        })
    }

    fn update_attrs(
        self: Arc<Self>,
        attrs: UpdateAttrs,
        options: UpdateAttrsOptions,
    ) -> Pin<Box<dyn Future<Output = Result<ObjectAttrs, Error>> + Send>> {
        Box::pin(async move {
            let clients = self.bkt.clients().await?;
            let generation = options.version.clone().map(parse_version).transpose()?;
            let key = self.cloud_key();
            let current = clients
                .raw
                .get(&self.bkt.cloud_name, &key, generation)
                .await?;

            // `""` clears a field; GCS clears one set to null.
            let field = |v: &Option<String>| {
                v.as_ref()
                    .map(|v| if v.is_empty() { Value::Null } else { json!(v) })
            };
            let mut body = serde_json::Map::new();
            if let Some(v) = field(&attrs.content_type) {
                body.insert("contentType".into(), v);
            }
            if let Some(v) = field(&attrs.cache_control) {
                body.insert("cacheControl".into(), v);
            }
            if let Some(v) = field(&attrs.content_disposition) {
                body.insert("contentDisposition".into(), v);
            }
            if let Some(metadata) = &attrs.metadata {
                self.bkt.warn_unportable_metadata(metadata);
                // A patch merges metadata; null removes a key. Replace the map
                // by removing the keys the new one doesn't have.
                let mut patch = serde_json::Map::new();
                if let Some(old) = current.get("metadata").and_then(Value::as_object) {
                    for k in old.keys() {
                        if !metadata.contains_key(k) {
                            patch.insert(k.clone(), Value::Null);
                        }
                    }
                }
                for (k, v) in metadata {
                    patch.insert(k.clone(), json!(v));
                }
                body.insert("metadata".into(), Value::Object(patch));
            }

            let mut query = vec![];
            if let Some(generation) = generation {
                query.push(("generation", generation.to_string()));
            }
            if let Some(metageneration) = raw::metageneration(&current) {
                query.push(("ifMetagenerationMatch", metageneration.to_string()));
            }
            if let Some(rev) = &options.if_match {
                query.push(("ifGenerationMatch", revision_generation(rev)?.to_string()));
            }

            let obj = clients
                .raw
                .patch(&self.bkt.cloud_name, &key, &query, Value::Object(body))
                .await?;
            Ok(self.bkt.attrs(&obj))
        })
    }

    fn extend_retention(
        self: Arc<Self>,
        until: SystemTime,
        options: ExtendRetentionOptions,
    ) -> Pin<Box<dyn Future<Output = Result<ObjectAttrs, Error>> + Send>> {
        Box::pin(async move {
            let clients = self.bkt.clients().await?;
            let mut query = vec![];
            if let Some(version) = options.version {
                query.push(("generation", parse_version(version)?.to_string()));
            }
            let body =
                json!({"retention": {"mode": "Unlocked", "retainUntilTime": raw::rfc3339(until)}});
            let obj = clients
                .raw
                .patch(&self.bkt.cloud_name, &self.cloud_key(), &query, body)
                .await?;
            Ok(self.bkt.attrs(&obj))
        })
    }

    fn download(
        self: Arc<Self>,
        options: DownloadOptions,
    ) -> Pin<Box<dyn Future<Output = Result<Download, Error>> + Send>> {
        Box::pin(async move {
            let clients = self.bkt.clients().await?;
            let generation = options.version.map(parse_version).transpose()?;
            let range = options.range.as_ref().map(ByteRange::header_value);

            // The JSON API itself, not the storage client's download: the
            // response's headers say which generation the bytes are of, which
            // the client keeps to itself.
            let resp = clients
                .raw
                .download(&self.bkt.cloud_name, &self.cloud_key(), generation, range)
                .await?;
            let (info, length) = download_info(resp.headers(), resp.content_length())?;
            let stream: DownloadStream =
                Box::pin(resp.bytes_stream().map_err(|e| Error::Other(e.into())));
            Ok(Download {
                info,
                length,
                stream,
            })
        })
    }

    fn delete(
        self: Arc<Self>,
        options: DeleteOptions,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send>> {
        Box::pin(async move {
            let clients = self.bkt.clients().await?;
            let mut req = gcs::http::objects::delete::DeleteObjectRequest {
                bucket: self.bkt.cloud_name.to_string(),
                object: self.cloud_key(),
                ..Default::default()
            };

            if let Some(version) = options.version {
                req.generation = Some(parse_version(version)?);
            }
            if let Some(rev) = &options.if_match {
                req.if_generation_match = Some(revision_generation(rev)?);
            }

            clients.storage.delete_object(&req).await.map_err(map_err)
        })
    }

    fn public_url(&self) -> Result<String, PublicUrlError> {
        let Some(base_url) = self.bkt.public_base_url.clone() else {
            return Err(PublicUrlError::PrivateBucket);
        };

        // The base URL already addresses the objects under the key prefix
        // (Encore Cloud's points at the bucket's partition), so only the key
        // is appended, as by v1 and the S3 provider.
        let url = objects::public_url(base_url, &self.key);
        Ok(url)
    }
}

impl Object {
    fn signed_url(
        self: Arc<Self>,
        gcs_opts: SignedURLOptions,
    ) -> Pin<Box<dyn Future<Output = Result<String, Error>> + Send>> {
        Box::pin(async move {
            let clients = self.bkt.clients().await?;
            // We use a fake GCS service for local development. Ideally, the runtime
            // code would be oblivious to this once the GCS client is set up. But that
            // turns out to be difficult for URL signing, so we add a special case
            // here.
            let local_sign = &self.bkt.local_sign;
            let (access_id, sign_by) = match local_sign {
                Some(opt) => (
                    Some(opt.access_id.clone()),
                    Some(SignBy::PrivateKey(opt.private_key.as_bytes().to_vec())),
                ),
                None => (None, None),
            };

            let name =
                percent_encoding::utf8_percent_encode(&self.cloud_key(), SIGNED_NAME).to_string();
            let mut url = clients
                .storage
                .signed_url(&self.bkt.cloud_name, &name, access_id, sign_by, gcs_opts)
                .await
                .map_err(|e| Error::Internal(e.into()))?;

            // More special handling for the local dev case.
            if let Some(cfg) = local_sign {
                url = replace_url_prefix(&url, &cfg.base_url)
                    .into_owned()
                    .to_string();
            }

            Ok(url)
        })
    }
}

fn replace_url_prefix<'a>(orig_url: &'a str, base: &str) -> Cow<'a, str> {
    match url::Url::parse(orig_url) {
        Ok(url) => {
            let mut out = match url.path().is_empty() {
                true => base.to_string(),
                false => {
                    format!(
                        "{}/{}",
                        base.trim_end_matches('/'),
                        url.path().trim_start_matches("/")
                    )
                }
            };
            if let Some(query) = url.query() {
                out.push('?');
                out.push_str(query);
            }
            Cow::Owned(out)
        }
        Err(_) => {
            // If the input URL fails parsing, just don't do the replace
            Cow::Borrowed(orig_url)
        }
    }
}

/// What a download's response headers say of the object, and how many bytes
/// the response carries.
fn download_info(
    headers: &reqwest::header::HeaderMap,
    content_length: Option<u64>,
) -> Result<(DownloadInfo, u64), Error> {
    let header = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
    let incomplete =
        |what: &str| Error::Internal(anyhow::anyhow!("download response is missing {what}"));

    // The generation is the revision: it is what an if-match precondition on
    // GCS compares (`revision_generation`).
    let generation = header("x-goog-generation").ok_or_else(|| incomplete("x-goog-generation"))?;
    // The object's size is the stored length, where the response says it,
    // as the object's attributes have it: whether all of it is read or a
    // range. The response's own lengths are of what is served, which for an
    // object stored compressed and served uncompressed is something else,
    // and for a whole one may not be said at all.
    let stored = header("x-goog-stored-content-length").and_then(|v| v.parse().ok());
    let served = objects::download_sizes(header("content-range"), content_length);
    let (size, length) = match (stored, served) {
        (Some(stored), Some((_, length))) => (stored, length),
        (Some(stored), None) => (stored, stored),
        (None, Some(served)) => served,
        (None, None) => return Err(incomplete("object size")),
    };

    Ok((
        DownloadInfo {
            revision: Revision::from_parts(
                header("etag")
                    .map(|etag| etag.trim_matches('"').to_string())
                    .unwrap_or_default(),
                Some(generation.to_string()),
            ),
            size,
            content_type: header("content-type").map(str::to_string),
            last_modified: header("last-modified")
                .and_then(|v| chrono::DateTime::parse_from_rfc2822(v).ok())
                .map(SystemTime::from),
        },
        length,
    ))
}

fn parse_version(version: String) -> Result<i64, Error> {
    version
        .parse()
        .map_err(|err| Error::invalid(format!("invalid version number {version}: {err}")))
}

fn map_err(err: gcs::http::Error) -> Error {
    use gcs::http::error::ErrorResponse;
    match err {
        gcs::http::Error::Response(ErrorResponse {
            code,
            ref errors,
            ref message,
        }) => {
            let reasons: Vec<&str> = errors.iter().map(|e| e.reason.as_str()).collect();
            match raw::classify(code, &reasons, message) {
                Error::Other(_) => Error::Other(err.into()),
                classified => classified,
            }
        }
        gcs::http::Error::HttpClient(err) => {
            let status = err.status().map(|s| s.as_u16());
            match status {
                Some(404) => Error::NotFound,
                Some(412) => Error::PreconditionFailed,
                _ => Error::Other(err.into()),
            }
        }
        err => Error::Other(err.into()),
    }
}

#[cfg(test)]
mod download_info_tests {
    use super::*;

    fn info(headers: &[(&'static str, &str)], content_length: Option<u64>) -> (u64, u64) {
        let mut map = reqwest::header::HeaderMap::new();
        map.insert("x-goog-generation", "7".parse().unwrap());
        for (name, value) in headers {
            map.insert(*name, value.parse().unwrap());
        }
        let (info, length) = download_info(&map, content_length).unwrap();
        (info.size, length)
    }

    #[test]
    fn the_size_is_the_stored_one_and_the_length_what_is_served() {
        // As stored: the two agree.
        let stored = ("x-goog-stored-content-length", "100");
        assert_eq!(info(&[stored], Some(100)), (100, 100));
        assert_eq!(
            info(&[stored, ("content-range", "bytes 10-19/100")], Some(10)),
            (100, 10)
        );
        // Stored compressed, served uncompressed: 33 bytes stored, 200
        // served, of which a range is counted. The size is the 33 either way.
        let stored = ("x-goog-stored-content-length", "33");
        assert_eq!(info(&[stored], Some(200)), (33, 200));
        assert_eq!(info(&[stored], None), (33, 33));
        assert_eq!(
            info(&[stored, ("content-range", "bytes 10-14/200")], Some(5)),
            (33, 5)
        );
        // A response that does not say what is stored: what it serves.
        assert_eq!(info(&[], Some(100)), (100, 100));
        assert_eq!(
            info(&[("content-range", "bytes 96-99/100")], None),
            (100, 4)
        );
    }

    #[test]
    fn a_response_that_says_no_size_or_generation_is_refused() {
        let mut map = reqwest::header::HeaderMap::new();
        assert!(download_info(&map, Some(10)).is_err());
        map.insert("x-goog-generation", "7".parse().unwrap());
        assert!(download_info(&map, None).is_err());
        assert!(download_info(&map, Some(10)).is_ok());
    }
}
