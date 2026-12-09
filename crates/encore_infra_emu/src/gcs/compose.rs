//! Object composition (port of `handleGcsCompose` / `finishCompose`).

use bytes::Bytes;
use http::StatusCode;

use super::GcsEmu;
use super::conds::{Conditions, validate_conds};
use super::error::{Error, Result};
use super::lock::lock_name;
use super::meta::BaseUrl;
use super::types::{ComposeRequest, Object};
use super::wire::EmuResponse;

const GCS_MAX_COMPOSE_SOURCES: usize = 32;

struct ComposeObj {
    filename: String,
    /// The live generation for `None`.
    generation: Option<i64>,
    conds: Conditions,
}

/// Handles `POST /storage/v1/b/{bucket}/o/{object}/compose`.
pub(crate) async fn handle_compose(
    emu: &GcsEmu,
    base: &BaseUrl,
    bucket: &str,
    object: &str,
    conds: &Conditions,
    body: Bytes,
) -> EmuResponse {
    let req: ComposeRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(_) => return EmuResponse::gapi_error(StatusCode::BAD_REQUEST, "bad compose request"),
    };

    // The destination object name is the path before "/compose".
    let parts: Vec<&str> = object.split("/compose").collect();
    if parts.len() != 2 {
        return EmuResponse::gapi_error(StatusCode::BAD_REQUEST, "bad compose request");
    }
    let dst = ComposeObj {
        filename: parts[0].to_string(),
        generation: None,
        conds: *conds,
    };

    let srcs: Vec<ComposeObj> = req
        .source_objects
        .iter()
        .map(|s| {
            let gen_match = s
                .object_preconditions
                .as_ref()
                .map(|p| p.if_generation_match)
                .unwrap_or(0);
            ComposeObj {
                filename: s.name.clone(),
                generation: (s.generation != 0).then_some(s.generation),
                conds: Conditions {
                    generation_match: gen_match,
                    ..Default::default()
                },
            }
        })
        .collect();

    let destination = req.destination;
    let key = lock_name(bucket, &dst.filename);
    let res = emu
        .locks
        .run(&key, move || async move {
            finish_compose(emu, base, bucket, dst, srcs, destination).await
        })
        .await;

    match res {
        Ok(obj) => EmuResponse::json(&obj),
        Err(e) => EmuResponse::from_error_in("failed to compose objects", &e),
    }
}

async fn finish_compose(
    emu: &GcsEmu,
    base: &BaseUrl,
    bucket: &str,
    dst: ComposeObj,
    srcs: Vec<ComposeObj>,
    mut meta: Object,
) -> Result<Object> {
    if srcs.len() > GCS_MAX_COMPOSE_SOURCES {
        return Err(Error::bad_request("too many sources"));
    }

    // Written as the sources are read, never held whole.
    let mut data = emu.store.stage().await?;
    let mut component_total: i64 = 0;
    for src in &srcs {
        let got = emu
            .store
            .get(base, bucket, &src.filename, src.generation)
            .await
            .map_err(|e| Error::Other(format!("failed to get object {}: {e}", src.filename)))?;
        let Some((m, contents)) = got else {
            return Err(Error::not_found(format!(
                "no such source object {}",
                src.filename
            )));
        };
        validate_conds(Some(&m), &src.conds)?;
        let len = contents.len();
        data.write_all(contents.into_stream(0, len)?).await?;
        component_total += m.component_count;
    }

    meta.component_count += component_total;
    // Composite objects do not have an MD5 hash.
    meta.md5_hash = String::new();

    let dst_meta = emu
        .store
        .get_meta(base, bucket, &dst.filename, dst.generation)
        .await
        .map_err(|e| Error::Other(format!("failed to get object {}: {e}", dst.filename)))?;
    validate_conds(dst_meta.as_ref(), &dst.conds)?;
    let filename = &dst.filename;
    emu.with_settings(bucket, |settings| async move {
        let now = chrono::Utc::now();
        super::policy::prepare_write(&settings, &mut meta, now)?;
        if let Some(existing) = &dst_meta {
            super::policy::check_removable(&settings, bucket, existing, now)?;
        }
        emu.store
            .add(bucket, filename, data, &mut meta)
            .await
            .map_err(|e| Error::Other(format!("failed to add new file: {e}")))
    })
    .await?;

    let mut obj = emu
        .store
        .get_meta(base, bucket, &dst.filename, None)
        .await?
        .ok_or_else(|| Error::Other("composed object missing after add".to_string()))?;
    emu.describe_objects(bucket, [&mut obj]).await?;
    Ok(obj)
}
