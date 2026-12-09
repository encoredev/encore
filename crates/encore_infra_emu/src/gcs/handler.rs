//! Request dispatch (port of `GcsEmu.Handler`) plus the simpler per-operation
//! handlers (delete, media download, metadata get/patch, bucket create).

use std::collections::HashMap;
use std::io::Read;
use std::sync::OnceLock;

use bytes::Bytes;
use flate2::read::GzDecoder;
use http::{HeaderMap, Method, StatusCode};
use percent_encoding::percent_decode_str;
use regex::Regex;
use serde_json::Value;

use super::GcsEmu;
use super::compose::handle_compose;
use super::conds::{Conditions, parse_conds, validate_conds};
use super::copy::{Rewrite, handle_copy};
use super::error::{Error, Result};
use super::list::handle_list;
use super::lock::lock_name;
use super::meta::BaseUrl;
use super::policy;
use super::range::parse_range_header;
use super::store::ObjectBody;
use super::types::{Bucket, BucketSettings, Object};
use super::upload::{handle_new_object, handle_resume};
use super::wire::{EmuRequest, EmuResponse, RequestBody, carries_object};

const MAYBE_NOT_IMPLEMENTED: &str =
    "This may be a valid request, but we haven't implemented it in gcsemu yet.";

/// Dispatches a single (live or batch sub-) request (port of `Handler`).
pub(crate) async fn dispatch(emu: &GcsEmu, req: EmuRequest) -> EmuResponse {
    let base = base_url_from(&req.headers);

    let path = percent_decode_str(req.uri.path())
        .decode_utf8_lossy()
        .into_owned();
    let params = parse_query(req.uri.query().unwrap_or(""));

    let Some(p) = super::parse::parse_gcs_url(&path) else {
        return EmuResponse::gapi_error(StatusCode::BAD_REQUEST, "unrecognized request");
    };
    let bucket = p.bucket;
    let object = p.object;

    let conds = match parse_conds(&params) {
        Ok(c) => c,
        Err(e) => return EmuResponse::gapi_error(e.status(), e.message()),
    };
    let generation = match parse_generation(&params, "generation") {
        Ok(g) => g,
        Err(e) => return EmuResponse::gapi_error(e.status(), e.message()),
    };

    // An object's bytes are written as they arrive; any other body is JSON,
    // read whole.
    let (body, upload) = if carries_object(&req.method, req.uri.query().unwrap_or("")) {
        (Bytes::new(), Some(req.body))
    } else {
        match req.body.into_bytes().await {
            Ok(body) => (body, None),
            Err(e) => {
                return EmuResponse::gapi_error(
                    StatusCode::BAD_REQUEST,
                    format!("failed to read request body: {e}"),
                );
            }
        }
    };
    let upload = upload.unwrap_or_else(|| RequestBody::Full(body.clone()));

    if emu.verbose {
        if object.is_empty() {
            tracing::debug!(%bucket, method = %req.method, "gcsemu request for bucket");
        } else {
            tracing::debug!(%bucket, %object, method = %req.method, "gcsemu request");
        }
    }

    match req.method {
        Method::DELETE => handle_delete(emu, &bucket, &object, generation, &conds).await,

        Method::GET => {
            if object.is_empty() {
                if path.ends_with("/o") {
                    handle_list(emu, &base, &bucket, &params).await
                } else {
                    handle_metadata(emu, &base, &bucket, "", None).await
                }
            } else {
                let alt = params.get("alt").map(String::as_str).unwrap_or("");
                if alt == "media" || (p.is_public && alt.is_empty()) {
                    // A signed URL is served only until it expires.
                    if p.is_public
                        && super::signed::is_signed(&params)
                        && let Err(msg) =
                            super::signed::validate_signed_request(&params, chrono::Utc::now())
                    {
                        return EmuResponse::gapi_error(StatusCode::BAD_REQUEST, msg);
                    }
                    let accept = header_str(&req.headers, "Accept-Encoding");
                    let range = header_str(&req.headers, "Range");
                    let target = Target {
                        bucket: &bucket,
                        filename: &object,
                        generation,
                    };
                    handle_media(emu, &base, &accept, &range, target).await
                } else if alt == "json" || (!p.is_public && alt.is_empty()) {
                    handle_metadata(emu, &base, &bucket, &object, generation).await
                } else {
                    EmuResponse::gapi_error(
                        StatusCode::BAD_REQUEST,
                        format!(
                            "unsupported value for alt param to GET: {alt:?}\n{MAYBE_NOT_IMPLEMENTED}"
                        ),
                    )
                }
            }
        }

        Method::PATCH => {
            let alt = params.get("alt").map(String::as_str).unwrap_or("");
            let json =
                alt == "json" || header_str(&req.headers, "Content-Type") == "application/json";
            if json && object.is_empty() {
                handle_update_bucket(emu, &base, &bucket, body).await
            } else if json {
                let target = Target {
                    bucket: &bucket,
                    filename: &object,
                    generation,
                };
                let override_unlocked = params
                    .get("overrideUnlockedRetention")
                    .is_some_and(|v| v == "true");
                handle_update_metadata(emu, &base, target, &conds, override_unlocked, body).await
            } else {
                EmuResponse::gapi_error(
                    StatusCode::BAD_REQUEST,
                    format!(
                        "unsupported value for alt param to PATCH: {alt:?}\n{MAYBE_NOT_IMPLEMENTED}"
                    ),
                )
            }
        }

        Method::POST => {
            if bucket.is_empty() {
                let object_retention = params
                    .get("enableObjectRetention")
                    .is_some_and(|v| v == "true");
                handle_new_bucket(emu, &base, body, object_retention).await
            } else if object.is_empty() {
                handle_new_object(emu, &base, &bucket, &params, &req.headers, upload, &conds).await
            } else if object.contains("/compose") {
                handle_compose(emu, &base, &bucket, &object, &conds, body).await
            } else if object.contains("/rewriteTo/") {
                match parse_generation(&params, "sourceGeneration") {
                    Ok(source_generation) => {
                        let rewrite = Rewrite {
                            source_generation,
                            conds: &conds,
                            body,
                        };
                        handle_copy(emu, &base, &bucket, &object, rewrite).await
                    }
                    Err(e) => EmuResponse::gapi_error(e.status(), e.message()),
                }
            } else if let Some(id) = params.get("upload_id").filter(|s| !s.is_empty()) {
                handle_resume(emu, &base, &req.headers, upload, id).await
            } else {
                EmuResponse::gapi_error(
                    StatusCode::BAD_REQUEST,
                    format!("unsupported POST request\n{MAYBE_NOT_IMPLEMENTED}"),
                )
            }
        }

        Method::PUT => {
            if let Some(id) = params.get("upload_id").filter(|s| !s.is_empty()) {
                handle_resume(emu, &base, &req.headers, upload, id).await
            } else {
                EmuResponse::gapi_error(
                    StatusCode::BAD_REQUEST,
                    format!("unsupported PUT request\n{MAYBE_NOT_IMPLEMENTED}"),
                )
            }
        }

        _ => EmuResponse::gapi_error(StatusCode::METHOD_NOT_ALLOWED, ""),
    }
}

/// The object, or one generation of it, a request is for.
#[derive(Clone, Copy)]
pub(super) struct Target<'a> {
    pub(super) bucket: &'a str,
    pub(super) filename: &'a str,
    /// The live generation for `None`.
    pub(super) generation: Option<i64>,
}

async fn handle_delete(
    emu: &GcsEmu,
    bucket: &str,
    filename: &str,
    generation: Option<i64>,
    conds: &Conditions,
) -> EmuResponse {
    if filename.is_empty() {
        return handle_delete_bucket(emu, bucket).await;
    }
    let key = lock_name(bucket, filename);
    let res = emu
        .locks
        .run(&key, move || async move {
            let obj = emu
                .store
                .get_meta(&BaseUrl::none(), bucket, filename, generation)
                .await
                .map_err(|e| {
                    Error::Other(format!(
                        "failed to check existence of {bucket}/{filename}: {e}"
                    ))
                })?;
            validate_conds(obj.as_ref(), conds)?;
            emu.with_settings(bucket, |settings| async move {
                if let Some(obj) = &obj {
                    policy::check_removable(&settings, bucket, obj, chrono::Utc::now())?;
                }
                match emu.store.delete(bucket, filename, generation).await {
                    Ok(()) => Ok(()),
                    Err(Error::NotExist) => {
                        Err(Error::not_found(format!("{bucket}/{filename} not found")))
                    }
                    Err(e) => Err(Error::Other(format!(
                        "failed to delete {bucket}/{filename}: {e}"
                    ))),
                }
            })
            .await
        })
        .await;

    match res {
        Ok(()) => EmuResponse::new(StatusCode::NO_CONTENT),
        Err(e) => EmuResponse::from_error(&e),
    }
}

/// Deletes `bucket`, which GCS allows only once it holds no object, of any
/// generation: so nothing retained goes with it.
async fn handle_delete_bucket(emu: &GcsEmu, bucket: &str) -> EmuResponse {
    let res = async {
        match emu.store.walk(bucket, true).await {
            Ok(entries) if !entries.is_empty() => {
                return Err(Error::http(
                    StatusCode::CONFLICT,
                    "The bucket you tried to delete is not empty.",
                ));
            }
            Ok(_) => {}
            Err(Error::NotExist) => return Err(Error::not_found(format!("{bucket} not found"))),
            Err(e) => return Err(e),
        }
        match emu.store.delete(bucket, "", None).await {
            Ok(()) => Ok(()),
            Err(Error::NotExist) => Err(Error::not_found(format!("{bucket} not found"))),
            Err(e) => Err(Error::Other(format!("failed to delete {bucket}: {e}"))),
        }
    }
    .await;
    match res {
        Ok(()) => EmuResponse::new(StatusCode::NO_CONTENT),
        Err(e) => EmuResponse::from_error(&e),
    }
}

pub(super) async fn handle_media(
    emu: &GcsEmu,
    base: &BaseUrl,
    accept_encoding: &str,
    range_header: &str,
    target: Target<'_>,
) -> EmuResponse {
    let Target {
        bucket,
        filename,
        generation,
    } = target;
    let got = match emu.store.get(base, bucket, filename, generation).await {
        Ok(g) => g,
        Err(e) => {
            return EmuResponse::gapi_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to check existence of {bucket}/{filename}: {e}"),
            );
        }
    };
    let Some((obj, contents)) = got else {
        return EmuResponse::gapi_error(
            StatusCode::NOT_FOUND,
            format!("{bucket}/{filename} not found"),
        );
    };

    let mut resp = EmuResponse::new(StatusCode::OK)
        .header("Content-Type", &obj.content_type)
        .header("X-Goog-Generation", obj.generation.to_string())
        .header("X-Goog-Metageneration", obj.metageneration.to_string())
        .header("Accept-Ranges", "bytes")
        .header("Access-Control-Allow-Origin", "*")
        .header(
            "Access-Control-Expose-Headers",
            "Content-Type, Content-Length, Content-Encoding, Content-Range, Accept-Ranges, Date, ETag, Last-Modified, X-Goog-Generation, X-Goog-Metageneration, X-Goog-Stored-Content-Length",
        )
        .header("Content-Disposition", &obj.content_disposition)
        .header("Cache-Control", &obj.cache_control)
        .header("X-Goog-Storage-Class", &obj.storage_class)
        // What GCS says of the object with its data, for a client that reads
        // both in one request: its entity tag, how large it is as stored
        // (whatever range or encoding is served), and when it last changed.
        .header("ETag", &obj.etag)
        // The length of what is stored, not the metadata's `size`: a store
        // may hand the download path its metadata without one (MemStore).
        .header("X-Goog-Stored-Content-Length", contents.len().to_string());
    if let Ok(updated) = chrono::DateTime::parse_from_rfc3339(&obj.updated) {
        let updated = updated.with_timezone(&chrono::Utc);
        resp = resp.header(
            "Last-Modified",
            updated.format("%a, %d %b %Y %H:%M:%S GMT").to_string(),
        );
    }

    // The body we're about to transfer, which is what a Range applies to.
    let mut body = contents;

    if obj.content_encoding == "gzip" {
        if accept_encoding.contains("gzip") {
            resp = resp.header("Content-Encoding", "gzip");
        } else {
            // Uncompress on behalf of the client. In memory: how long it is
            // uncompressed, which a Range is resolved against, is not known
            // until it is.
            let compressed = match body.into_bytes().await {
                Ok(bytes) => bytes,
                Err(e) => {
                    return EmuResponse::gapi_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("failed to read {bucket}/{filename}: {e}"),
                    );
                }
            };
            let mut decoder = GzDecoder::new(&compressed[..]);
            let mut plain = Vec::new();
            if let Err(e) = decoder.read_to_end(&mut plain) {
                return EmuResponse::gapi_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("failed to gunzip from {bucket}/{filename}: {e}"),
                );
            }
            body = ObjectBody::from_bytes(Bytes::from(plain));
        }
    }

    let total = body.len();
    let (mut offset, mut len) = (0, total);
    if let Some(spec) = parse_range_header(range_header) {
        let Some((lo, hi)) = spec.resolve(total) else {
            return EmuResponse::gapi_error(
                StatusCode::RANGE_NOT_SATISFIABLE,
                format!("range {range_header:?} not satisfiable for {bucket}/{filename}"),
            )
            .header("Accept-Ranges", "bytes")
            .header("Content-Range", format!("bytes */{total}"));
        };

        (offset, len) = (lo, hi + 1 - lo);
        resp.status = StatusCode::PARTIAL_CONTENT;
        resp.set_header("Content-Range", format!("bytes {lo}-{hi}/{total}"));
    }

    resp.set_header("Content-Length", len.to_string());
    resp.with_object_body(body, offset, len)
}

async fn handle_metadata(
    emu: &GcsEmu,
    base: &BaseUrl,
    bucket: &str,
    filename: &str,
    generation: Option<i64>,
) -> EmuResponse {
    if filename.is_empty() {
        match emu.store.get_bucket_meta(base, bucket).await {
            Ok(Some(b)) => EmuResponse::json(&b),
            Ok(None) => {
                EmuResponse::gapi_error(StatusCode::NOT_FOUND, format!("{bucket}/ not found"))
            }
            Err(e) => EmuResponse::gapi_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("failed to get meta for {bucket}/: {e}"),
            ),
        }
    } else {
        object_response(emu, base, bucket, filename, generation).await
    }
}

/// The metadata of `generation` of `bucket/filename` (the live one for
/// `None`), as a response.
async fn object_response(
    emu: &GcsEmu,
    base: &BaseUrl,
    bucket: &str,
    filename: &str,
    generation: Option<i64>,
) -> EmuResponse {
    let got = async {
        let Some(mut obj) = emu
            .store
            .get_meta(base, bucket, filename, generation)
            .await?
        else {
            return Ok(None);
        };
        emu.describe_objects(bucket, [&mut obj]).await?;
        Ok::<_, Error>(Some(obj))
    };
    match got.await {
        Ok(Some(o)) => EmuResponse::json(&o),
        Ok(None) => EmuResponse::gapi_error(
            StatusCode::NOT_FOUND,
            format!("{bucket}/{filename} not found"),
        ),
        Err(e) => EmuResponse::gapi_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to get meta for {bucket}/{filename}: {e}"),
        ),
    }
}

async fn handle_update_metadata(
    emu: &GcsEmu,
    base: &BaseUrl,
    target: Target<'_>,
    conds: &Conditions,
    override_unlocked: bool,
    body: Bytes,
) -> EmuResponse {
    let Target {
        bucket,
        filename,
        generation,
    } = target;
    let key = lock_name(bucket, filename);
    let res: Result<bool> = emu
        .locks
        .run(&key, move || async move {
            let existing = emu
                .store
                .get_meta(base, bucket, filename, generation)
                .await
                .map_err(|e| {
                    Error::Other(format!(
                        "failed to check existence of {bucket}/{filename}: {e}"
                    ))
                })?;
            let Some(mut obj) = existing else {
                return Ok(false); // not found
            };
            validate_conds(Some(&obj), conds)?;
            let metagen = obj.metageneration;
            let old_retention = obj.retention.clone();
            let patched_retention = merge_patch_into(&mut obj, &body)
                .map_err(|e| Error::bad_request(format!("failed to parse request: {e}")))?;
            emu.with_settings(bucket, |settings| async move {
                if patched_retention {
                    policy::check_retention_change(
                        &settings,
                        old_retention.as_ref(),
                        obj.retention.as_mut(),
                        override_unlocked,
                        chrono::Utc::now(),
                    )?;
                }
                emu.store
                    .update_meta(bucket, filename, generation, &mut obj, metagen + 1)
                    .await
                    .map_err(|e| {
                        Error::Other(format!(
                            "failed to update attrs of {bucket}/{filename}: {e}"
                        ))
                    })?;
                Ok(true)
            })
            .await
        })
        .await;

    match res {
        Ok(true) => {}
        Ok(false) => {
            return EmuResponse::gapi_error(
                StatusCode::NOT_FOUND,
                format!("{bucket}/{filename} not found"),
            );
        }
        Err(e) => return EmuResponse::from_error(&e),
    }

    // Respond with the updated metadata.
    object_response(emu, base, bucket, filename, generation).await
}

async fn handle_new_bucket(
    emu: &GcsEmu,
    base: &BaseUrl,
    body: Bytes,
    object_retention: bool,
) -> EmuResponse {
    let bucket: Bucket = match serde_json::from_slice(&body) {
        Ok(b) => b,
        Err(_) => {
            return EmuResponse::gapi_error(
                StatusCode::BAD_REQUEST,
                "failed to parse body as json",
            );
        }
    };
    let name = bucket.name.clone();
    let key = lock_name(&name, "");
    let res = emu
        .locks
        .run(&key, || async {
            // Settings that would be refused leave no bucket behind.
            let mut settings = emu.store.bucket_settings(&name).await?.unwrap_or_default();
            apply_bucket_patch(&mut settings, &bucket)?;
            if object_retention {
                settings.object_retention = Some(super::types::ObjectRetentionConfig::enabled());
            }
            emu.store
                .create_bucket(&name)
                .await
                .map_err(|e| Error::Other(format!("could not create bucket {name}: {e}")))?;
            emu.store.set_bucket_settings(&name, settings).await
        })
        .await;

    match res {
        Ok(()) => handle_metadata(emu, base, &name, "", None).await,
        Err(e) => EmuResponse::from_error(&e),
    }
}

/// Handles `PATCH /storage/v1/b/{bucket}`: the settings the body gives
/// replace the bucket's (its versioning, default class, lifecycle rules,
/// retention policy, object retention and Autoclass); the others stay.
async fn handle_update_bucket(
    emu: &GcsEmu,
    base: &BaseUrl,
    bucket: &str,
    body: Bytes,
) -> EmuResponse {
    let patch: Bucket = match serde_json::from_slice(&body) {
        Ok(b) => b,
        Err(_) => {
            return EmuResponse::gapi_error(
                StatusCode::BAD_REQUEST,
                "failed to parse body as json",
            );
        }
    };
    let key = lock_name(bucket, "");
    let res = emu
        .locks
        .run(&key, move || async move {
            if emu.store.get_bucket_meta(base, bucket).await?.is_none() {
                return Err(Error::not_found(format!("{bucket}/ not found")));
            }
            let mut settings = emu.store.bucket_settings(bucket).await?.unwrap_or_default();
            apply_bucket_patch(&mut settings, &patch)?;
            emu.store.set_bucket_settings(bucket, settings).await
        })
        .await;

    match res {
        Ok(()) => handle_metadata(emu, base, bucket, "", None).await,
        Err(e) => EmuResponse::from_error(&e),
    }
}

/// Sets the settings `patch` gives, refusing ones Cloud Storage refuses.
fn apply_bucket_patch(settings: &mut BucketSettings, patch: &Bucket) -> Result<()> {
    let mut next = settings.clone();
    if let Some(versioning) = patch.versioning {
        next.versioning = Some(versioning.enabled);
    }
    if !patch.storage_class.is_empty() {
        policy::check_class(&patch.storage_class)?;
        next.storage_class = patch.storage_class.clone();
    }
    if let Some(lifecycle) = &patch.lifecycle {
        next.lifecycle = Some(lifecycle.clone());
    }
    if let Some(policy) = &patch.retention_policy {
        if policy.retention_period < 0 {
            return Err(Error::bad_request("retentionPeriod must not be negative"));
        }
        let mut policy = policy.clone();
        // A locked policy can be extended but never shortened or unlocked.
        if let Some(locked) = settings.retention_policy.as_ref().filter(|p| p.is_locked) {
            if policy.retention_period < locked.retention_period {
                return Err(Error::bad_request(
                    "a locked retention policy can't be shortened",
                ));
            }
            policy.is_locked = true;
        }
        next.retention_policy = Some(policy);
    }
    if let Some(object_retention) = &patch.object_retention {
        // Object retention can't be turned off once it is on.
        if settings.object_retention_enabled() && !object_retention.is_enabled() {
            return Err(Error::bad_request(
                "object retention can't be disabled once enabled",
            ));
        }
        next.object_retention = Some(object_retention.clone());
    }
    if let Some(autoclass) = &patch.autoclass {
        next.autoclass = Some(autoclass.clone());
    }
    super::lifecycle::check_rules(&next)?;
    *settings = next;
    Ok(())
}

/// The fields of an object's metadata a PATCH may change. The others (its
/// class among them, which takes a rewrite) are left as they are.
const PATCHABLE: [&str; 7] = [
    "contentType",
    "contentEncoding",
    "contentLanguage",
    "cacheControl",
    "contentDisposition",
    "metadata",
    "retention",
];

/// Merges a PATCH body onto the existing object, as a JSON merge patch: only
/// the fields in the body change, a null removes a field (or a metadata
/// key), and fields a PATCH may not change are ignored. Returns whether it
/// changes the retention.
fn merge_patch_into(obj: &mut Object, body: &[u8]) -> Result<bool> {
    let Value::Object(patch) = serde_json::from_slice(body)? else {
        return Err(Error::bad_request("the body is not a JSON object"));
    };
    let mut base = serde_json::to_value(&*obj)?;
    let mut retention = false;
    for (k, v) in patch {
        if !PATCHABLE.contains(&k.as_str()) {
            continue;
        }
        retention |= k == "retention";
        if let Value::Object(fields) = &mut base {
            match v {
                Value::Null => {
                    fields.remove(&k);
                }
                v => json_merge(fields.entry(k).or_insert(Value::Null), v),
            }
        }
    }
    *obj = serde_json::from_value(base)?;
    Ok(retention)
}

fn json_merge(base: &mut Value, patch: Value) {
    if patch.is_object() && !base.is_object() {
        *base = Value::Object(Default::default());
    }
    match (base, patch) {
        (Value::Object(b), Value::Object(p)) => {
            for (k, v) in p {
                match v {
                    Value::Null => {
                        b.remove(&k);
                    }
                    v => json_merge(b.entry(k).or_insert(Value::Null), v),
                }
            }
        }
        (b, p) => *b = p,
    }
}

/// Computes the emulator base URL from the request host (port of the top of
/// `Handler` + `requestHost`). The emulator is HTTP-only unless an upstream
/// proxy advertises `X-Forwarded-Proto: https`.
pub(super) fn base_url_from(headers: &HeaderMap) -> BaseUrl {
    let host = request_host(headers);
    if host.is_empty() {
        return BaseUrl::none();
    }
    let scheme = if header_str(headers, "X-Forwarded-Proto") == "https" {
        "https"
    } else {
        "http"
    };
    BaseUrl(format!("{scheme}://{host}/"))
}

fn request_host(headers: &HeaderMap) -> String {
    // X-Forwarded-Host: take the first (client-most) entry.
    let xfh = header_str(headers, "X-Forwarded-Host");
    if !xfh.is_empty() {
        return xfh.split(',').next().unwrap_or("").trim().to_string();
    }
    // Forwarded: parse the `host=` directive.
    let fwd = header_str(headers, "Forwarded");
    if !fwd.is_empty() {
        static RX: OnceLock<Regex> = OnceLock::new();
        let rx = RX.get_or_init(|| Regex::new(r#"(?i)host=(.*?)(?:[,;\s]|$)"#).unwrap());
        if let Some(c) = rx.captures(&fwd)
            && let Some(m) = c.get(1)
        {
            let h = m.as_str().trim_matches('"');
            if !h.is_empty() {
                return h.to_string();
            }
        }
    }
    // HTTP/2 :authority, then the Host line.
    let authority = header_str(headers, "Authority");
    if !authority.is_empty() {
        return authority;
    }
    header_str(headers, "Host")
}

/// The generation the query parameter `name` asks for; `None` if it is not
/// given.
fn parse_generation(params: &HashMap<String, String>, name: &str) -> Result<Option<i64>> {
    match params.get(name).map(String::as_str) {
        None | Some("") => Ok(None),
        Some(value) => value
            .parse()
            .map(Some)
            .map_err(|_| Error::bad_request(format!("invalid {name} parameter: {value}"))),
    }
}

fn parse_query(query: &str) -> HashMap<String, String> {
    let mut m = HashMap::new();
    for (k, v) in form_urlencoded::parse(query.as_bytes()) {
        // url.Values.Get returns the first value for a key.
        m.entry(k.into_owned()).or_insert_with(|| v.into_owned());
    }
    m
}

pub(super) fn header_str(headers: &HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string()
}
