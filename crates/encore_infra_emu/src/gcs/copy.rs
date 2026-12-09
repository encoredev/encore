//! Object copy via the rewrite API (port of `handleGcsCopy`).

use bytes::Bytes;
use http::StatusCode;

use super::GcsEmu;
use super::conds::{Conditions, validate_conds};
use super::error::{Error, Result};
use super::lock::lock_name;
use super::meta::BaseUrl;
use super::policy;
use super::types::{Object, RewriteResponse};
use super::wire::EmuResponse;

/// What a rewrite is asked to do, besides which object to copy where.
pub(crate) struct Rewrite<'a> {
    /// The source's generation; the live one for `None`.
    pub(crate) source_generation: Option<i64>,
    /// The destination's preconditions.
    pub(crate) conds: &'a Conditions,
    /// The request's body: the destination's metadata, when not empty.
    pub(crate) body: Bytes,
}

/// Handles `POST /storage/v1/b/{srcBucket}/o/{srcObject}/rewriteTo/b/{dstBucket}/o/{dstObject}`.
///
/// As in Cloud Storage, a body is the destination's metadata: its content
/// type, cache control, content disposition, metadata, storage class and
/// retention are the body's, set or not. Without one, the destination has the
/// source's metadata, in the destination bucket's default class. A
/// retention is never copied from the source.
pub(crate) async fn handle_copy(
    emu: &GcsEmu,
    base: &BaseUrl,
    bucket: &str,
    object: &str,
    rewrite: Rewrite<'_>,
) -> EmuResponse {
    // object = "srcFile/rewriteTo/b/dstBucket/o/dstFile"
    let parts: Vec<&str> = object.splitn(2, "/rewriteTo/b/").collect();
    if parts.len() != 2 {
        return EmuResponse::gapi_error(
            StatusCode::BAD_REQUEST,
            format!("Bad rewrite request format: {object}"),
        );
    }
    let f1 = parts[0].to_string();
    let dest_parts: Vec<&str> = parts[1].splitn(2, "/o/").collect();
    if dest_parts.len() != 2 {
        return EmuResponse::gapi_error(
            StatusCode::BAD_REQUEST,
            format!(
                "Bad rewrite request, expected object/file split: {}",
                parts[1]
            ),
        );
    }
    let b2 = dest_parts[0].to_string();
    let f2 = dest_parts[1].to_string();

    let given: Option<Object> = if rewrite.body.iter().all(u8::is_ascii_whitespace) {
        None
    } else {
        match serde_json::from_slice(&rewrite.body) {
            Ok(attrs) => Some(attrs),
            Err(e) => {
                return EmuResponse::gapi_error(
                    StatusCode::BAD_REQUEST,
                    format!("failed to parse request: {e}"),
                );
            }
        }
    };

    let src_desc = format!("{bucket}/{f1}");
    let (b1, f1c, b2c, f2c) = (bucket.to_string(), f1, b2.clone(), f2.clone());
    let (source_generation, conds) = (rewrite.source_generation, rewrite.conds);
    let key = lock_name(&b2, &f2);
    let res: Result<Option<Object>> = emu
        .locks
        .run(&key, move || async move {
            let existing = emu.store.get_meta(base, &b2c, &f2c, None).await?;
            validate_conds(existing.as_ref(), conds)?;
            let (b1, f1c, b2c, f2c) = (&b1, &f1c, &b2c, &f2c);
            let copied = emu
                .with_settings(b2c, |settings| async move {
                    let now = chrono::Utc::now();
                    let replaced = given.is_some();
                    let mut attrs = given.unwrap_or_default();
                    policy::prepare_write(&settings, &mut attrs, now)?;
                    if let Some(existing) = &existing {
                        policy::check_removable(&settings, b2c, existing, now)?;
                    }
                    let meta =
                        Box::new(move |source: Object| destination_meta(source, attrs, replaced));
                    emu.store
                        .copy(b1, f1c, source_generation, b2c, f2c, meta)
                        .await
                })
                .await?;
            if copied {
                let mut obj = emu.store.get_meta(base, b2c, f2c, None).await?;
                emu.describe_objects(b2c, obj.as_mut()).await?;
                Ok(obj)
            } else {
                Ok(None)
            }
        })
        .await;

    match res {
        Ok(Some(obj)) => {
            let size = obj.size as i64;
            EmuResponse::json(&RewriteResponse {
                kind: "storage#rewriteResponse".to_string(),
                total_bytes_rewritten: size,
                object_size: size,
                done: true,
                rewrite_token: "-not-implemented-".to_string(),
                resource: obj,
            })
        }
        Ok(None) => EmuResponse::gapi_error(StatusCode::NOT_FOUND, format!("{src_desc} not found")),
        Err(Error::NotExist) => {
            EmuResponse::gapi_error(StatusCode::NOT_FOUND, format!("{src_desc} not found"))
        }
        Err(e) => EmuResponse::from_error_in("failed to copy", &e),
    }
}

/// The destination's metadata, from the source's: with the attributes of
/// `attrs` in place of the source's when `replaced`, and with its class and
/// retention either way.
fn destination_meta(mut meta: Object, attrs: Object, replaced: bool) -> Object {
    if replaced {
        meta.content_type = attrs.content_type;
        meta.content_encoding = attrs.content_encoding;
        meta.content_language = attrs.content_language;
        meta.cache_control = attrs.cache_control;
        meta.content_disposition = attrs.content_disposition;
        meta.metadata = attrs.metadata;
    }
    meta.storage_class = attrs.storage_class;
    meta.retention = attrs.retention;
    meta
}
