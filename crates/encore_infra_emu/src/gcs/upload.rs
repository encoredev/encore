//! Object upload handling: simple, multipart and resumable (port of the upload
//! paths in `gcsemu.go`), plus the shared `finishUpload`.

use std::collections::HashMap;
use std::sync::atomic::Ordering;

use std::sync::Arc;
use std::time::Instant;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use http::{HeaderMap, StatusCode};
use tokio::sync::Mutex as AsyncMutex;

use super::GcsEmu;
use super::conds::{Conditions, validate_conds};
use super::error::{Error, Result};
use super::lock::lock_name;
use super::meta::{BaseUrl, object_url};
use super::multipart::read_multipart_insert;
use super::policy;
use super::range::parse_byte_range;
use super::store::{RESUMABLE_SESSION_LIFETIME, Staged};
use super::types::Object;
use super::wire::{EmuResponse, RequestBody};

/// In-flight resumable upload state, keyed by upload id.
pub(crate) struct UploadData {
    pub object: Object,
    pub conds: Conditions,
    /// What has arrived so far.
    pub staged: Staged,
    /// When the upload began.
    pub began: Instant,
}

/// Computes the object's md5/etag, validates preconditions, persists it and
/// returns the stored metadata (port of `finishUpload`).
pub(crate) async fn finish_upload(
    emu: &GcsEmu,
    base: &BaseUrl,
    obj: &mut Object,
    mut contents: Staged,
    bucket: &str,
    conds: &Conditions,
) -> Result<Object> {
    let filename = obj.name.clone();

    let content_hash = contents.md5().await?;
    let md5_b64 = STANDARD.encode(content_hash);

    if !obj.md5_hash.is_empty() {
        let provided = STANDARD
            .decode(obj.md5_hash.as_bytes())
            .map_err(|e| Error::bad_request(format!("not a valid md5 hash: {e}")))?;
        if provided.as_slice() != content_hash.as_slice() {
            return Err(Error::bad_request(format!(
                "md5 hash {} != expected {md5_b64}",
                obj.md5_hash
            )));
        }
    }
    obj.md5_hash = md5_b64.clone();
    obj.etag = format!("\"{md5_b64}\""); // overwritten with the generation by store.add

    let key = lock_name(bucket, &filename);
    let fname = filename.clone();
    emu.locks
        .run(&key, move || async move {
            let existing = emu.store.get_meta(base, bucket, &fname, None).await?;
            validate_conds(existing.as_ref(), conds)?;
            emu.with_settings(bucket, |settings| async move {
                let now = chrono::Utc::now();
                policy::prepare_write(&settings, obj, now)?;
                if let Some(existing) = &existing {
                    policy::check_removable(&settings, bucket, existing, now)?;
                }
                emu.store.add(bucket, &fname, contents, obj).await?;
                Ok(())
            })
            .await
        })
        .await?;

    let mut meta = emu
        .store
        .get_meta(base, bucket, &filename, None)
        .await?
        .ok_or_else(|| Error::Other(format!("failed to get meta for {bucket}/{filename}")))?;
    meta.id = format!("{bucket}/{filename}/{}", meta.generation);
    emu.describe_objects(bucket, [&mut meta]).await?;
    Ok(meta)
}

/// The response to an upload there is no place to write to.
fn staging_failed(e: Error) -> EmuResponse {
    EmuResponse::gapi_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("failed to stage upload: {e}"),
    )
}

/// Handles `POST /storage/v1/b/{bucket}/o` for the various `uploadType`s.
/// An object's bytes are written as they arrive, never held whole.
pub(crate) async fn handle_new_object(
    emu: &GcsEmu,
    base: &BaseUrl,
    bucket: &str,
    params: &HashMap<String, String>,
    headers: &HeaderMap,
    body: RequestBody,
    conds: &Conditions,
) -> EmuResponse {
    match params.get("uploadType").map(String::as_str) {
        Some("media") => {
            let Some(name) = params.get("name").filter(|n| !n.is_empty()) else {
                return EmuResponse::gapi_error(StatusCode::BAD_REQUEST, "missing object name");
            };
            let mut staged = match emu.store.stage().await {
                Ok(staged) => staged,
                Err(e) => return staging_failed(e),
            };
            if let Err(e) = staged.write_all(body.into_stream()).await {
                return EmuResponse::gapi_error(
                    StatusCode::BAD_REQUEST,
                    format!("failed to read request body: {e}"),
                );
            }
            let content_type = header_str(headers, "Content-Type");
            let mut obj = Object {
                bucket: bucket.to_string(),
                content_type,
                name: name.clone(),
                size: staged.len(),
                ..Default::default()
            };
            match finish_upload(emu, base, &mut obj, staged, bucket, conds).await {
                Ok(meta) => respond_uploaded(meta),
                Err(e) => EmuResponse::from_error(&e),
            }
        }
        Some("resumable") => {
            let parsed = match body.into_bytes().await {
                Ok(body) => serde_json::from_slice::<Object>(&body).ok(),
                Err(_) => None,
            };
            let Some(mut obj) = parsed else {
                return EmuResponse::gapi_error(
                    StatusCode::BAD_REQUEST,
                    "failed to parse body as json",
                );
            };
            obj.bucket = bucket.to_string();
            let staged = match emu.store.stage().await {
                Ok(staged) => staged,
                Err(e) => return staging_failed(e),
            };
            let next_id = emu.id_counter.fetch_add(1, Ordering::SeqCst) + 1;
            let id = next_id.to_string();
            let content_type = obj.content_type.clone();
            let location = format!("{}?upload_id={id}", object_url(base, bucket, &obj.name));
            emu.upload_ids.lock().unwrap().put(
                id,
                Arc::new(AsyncMutex::new(UploadData {
                    object: obj,
                    conds: *conds,
                    staged,
                    began: Instant::now(),
                })),
            );

            EmuResponse::new(StatusCode::CREATED)
                .header("Location", location)
                .header("Content-Type", content_type)
        }
        Some("multipart") => {
            let content_type = header_str(headers, "Content-Type");
            let mut staged = match emu.store.stage().await {
                Ok(staged) => staged,
                Err(e) => return staging_failed(e),
            };
            let mut obj =
                match read_multipart_insert(&content_type, body.into_stream(), &mut staged).await {
                    Ok(obj) => obj,
                    Err(e) => {
                        return EmuResponse::gapi_error(
                            StatusCode::BAD_REQUEST,
                            format!("failed to parse request: {e}"),
                        );
                    }
                };
            match finish_upload(emu, base, &mut obj, staged, bucket, conds).await {
                Ok(meta) => respond_uploaded(meta),
                Err(e) => EmuResponse::from_error(&e),
            }
        }
        _ => EmuResponse::gapi_error(StatusCode::NOT_IMPLEMENTED, "not yet implemented"),
    }
}

/// Handles a resumable upload chunk (`PUT`/`POST` with `upload_id`); port of
/// `handleGcsNewObjectResume`.
pub(crate) async fn handle_resume(
    emu: &GcsEmu,
    base: &BaseUrl,
    headers: &HeaderMap,
    body: RequestBody,
    id: &str,
) -> EmuResponse {
    let upload = {
        let mut cache = emu.upload_ids.lock().unwrap();
        match cache.get(id) {
            Some(u) => u.clone(),
            None => return EmuResponse::gapi_error(StatusCode::NOT_FOUND, "no such id"),
        }
    };
    // A chunk at a time.
    let mut u = upload.lock().await;
    // Gone a week after it began, as in Cloud Storage; the staging
    // directory's cleanup counts on it.
    if u.began.elapsed() >= RESUMABLE_SESSION_LIFETIME {
        emu.upload_ids.lock().unwrap().pop(id);
        return EmuResponse::gapi_error(StatusCode::NOT_FOUND, "the upload session has expired");
    }

    let content_range = header_str(headers, "Content-Range");
    if content_range.is_empty() {
        return EmuResponse::gapi_error(StatusCode::BAD_REQUEST, "expected Content-Range");
    }
    let Some(range) = parse_byte_range(&content_range) else {
        return EmuResponse::gapi_error(StatusCode::BAD_REQUEST, "malformed Content-Range header");
    };
    let received = u.staged.len();
    if (received as i64) < range.lo {
        return EmuResponse::gapi_error(StatusCode::BAD_REQUEST, "missing content");
    }

    // Apply the content to our stored data, as it arrives. A chunk that
    // fails, or is not as long as its range says, leaves what had arrived
    // before it as it was.
    let expected = if range.lo == -1 {
        0
    } else {
        range.hi + 1 - range.lo
    };
    let failed = |e: std::io::Error| {
        EmuResponse::gapi_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to store upload: {e}"),
        )
    };
    let unread = |e: std::io::Error| {
        EmuResponse::gapi_error(
            StatusCode::BAD_REQUEST,
            format!("failed to read request body: {e}"),
        )
    };
    let wrong_size = |written: i64| {
        EmuResponse::gapi_error(
            StatusCode::BAD_REQUEST,
            format!(
                "Content-Range does not match content size: range={content_range}, len={written}"
            ),
        )
    };
    if range.lo != -1 && (range.lo as u64) < received {
        // Sent again over what had arrived: staged on its own, and put in
        // place of what it covers only once all of it has arrived.
        let mut chunk = match emu.store.stage().await {
            Ok(chunk) => chunk,
            Err(e) => return staging_failed(e),
        };
        let written = match chunk.write_all(body.into_stream()).await {
            Ok(written) => written as i64,
            Err(e) => return unread(e),
        };
        if written != expected {
            return wrong_size(written);
        }
        let applied = async {
            u.staged.truncate(range.lo as u64).await?;
            u.staged.append(chunk).await
        };
        if let Err(e) = applied.await {
            return failed(e);
        }
    } else {
        let written = match u.staged.write_all(body.into_stream()).await {
            Ok(written) => written as i64,
            Err(e) => {
                let _ = u.staged.truncate(received).await;
                return unread(e);
            }
        };
        if written != expected {
            if let Err(e) = u.staged.truncate(received).await {
                return failed(e);
            }
            return wrong_size(written);
        }
    }

    // Are we done?
    let received = u.staged.len() as i64;
    if range.sz < 0 || received < range.sz {
        // Not finished; tell the client to resume.
        let content_type = u.object.content_type.clone();
        let range_hdr = format!("bytes=0-{}", received - 1);
        let resp = if header_str(headers, "X-Guploader-No-308") == "yes" {
            EmuResponse::new(StatusCode::OK).header("X-Http-Status-Code-Override", "308")
        } else {
            EmuResponse::new(StatusCode::PERMANENT_REDIRECT)
        };
        return resp
            .header("Range", range_hdr)
            .header("Content-Type", content_type);
    }

    // Done. The session ends here whether the object is added or not: what
    // stopped it (a precondition, a hash that does not match) would stop it
    // again, and a client that is told the session is gone starts over.
    emu.upload_ids.lock().unwrap().pop(id);
    let staged = std::mem::replace(&mut u.staged, Staged::in_memory());
    let bucket = u.object.bucket.clone();
    let conds = u.conds;
    match finish_upload(emu, base, &mut u.object, staged, &bucket, &conds).await {
        Ok(meta) => respond_uploaded(meta),
        Err(e) => EmuResponse::from_error(&e),
    }
}

fn respond_uploaded(meta: Object) -> EmuResponse {
    let mut resp = EmuResponse::json(&meta);
    resp.set_header("x-goog-generation", meta.generation.to_string());
    resp.set_header("X-Goog-Metageneration", meta.metageneration.to_string());
    resp
}

fn header_str(headers: &HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string()
}
