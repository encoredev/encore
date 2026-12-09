//! Public and signed object access, separate from the GCS JSON API.
//! Like v1, signed requests enforce expiry but not cryptographic authenticity.

use super::handler::{Target, base_url_from, handle_media, header_str};
use super::wire::{EmuBody, EmuResponse, RequestBody};
use super::{GcsEmu, Object};
use axum::{
    extract::{Path, Request, State},
    response::Response,
};
use chrono::Utc;
use http::{Method, StatusCode};
use std::{collections::HashMap, sync::Arc};

pub(super) async fn route(
    State(emu): State<Arc<GcsEmu>>,
    Path((bucket, key)): Path<(String, String)>,
    req: Request,
) -> Response {
    // Axum decodes each path parameter once, retaining slashes in object keys.
    let response = dispatch(&emu, &bucket, &key, req).await;
    response
        .header("Access-Control-Allow-Origin", "*")
        .header("Access-Control-Allow-Methods", "PUT, GET, HEAD, OPTIONS")
        .header("Access-Control-Allow-Headers", "Content-Type, Content-Length, Content-Encoding, Content-Disposition, Content-Language, Cache-Control, Content-MD5, Range, Date, X-Goog-Generation, X-Goog-Metageneration")
        .header("Access-Control-Expose-Headers", "ETag, Content-Type, Content-Length, Content-Encoding, Content-Range, Accept-Ranges, X-Goog-Generation, X-Goog-Metageneration")
        .into_axum()
}

async fn dispatch(emu: &GcsEmu, bucket: &str, key: &str, req: Request) -> EmuResponse {
    let (parts, body) = req.into_parts();
    if parts.method == Method::OPTIONS {
        return EmuResponse::new(StatusCode::NO_CONTENT);
    }
    if !matches!(parts.method, Method::GET | Method::HEAD | Method::PUT) {
        return EmuResponse::new(StatusCode::METHOD_NOT_ALLOWED)
            .header("Allow", "GET, HEAD, PUT, OPTIONS");
    }
    let params: HashMap<String, String> =
        form_urlencoded::parse(parts.uri.query().unwrap_or("").as_bytes())
            .into_owned()
            .collect();
    if (parts.method == Method::PUT || super::signed::is_signed(&params))
        && let Err(message) = super::signed::validate_signed_request(&params, Utc::now())
    {
        return EmuResponse::gapi_error(StatusCode::BAD_REQUEST, message);
    }
    let base = base_url_from(&parts.headers);
    if parts.method == Method::GET || parts.method == Method::HEAD {
        let mut response = handle_media(
            emu,
            &base,
            &header_str(&parts.headers, "Accept-Encoding"),
            &header_str(&parts.headers, "Range"),
            Target {
                bucket,
                filename: key,
                generation: None,
            },
        )
        .await;
        if parts.method == Method::HEAD {
            response.body = EmuBody::Full(bytes::Bytes::new());
        }
        return response;
    }
    let upload = async {
        let conds = super::conds::parse_conds(&params)?;
        let mut staged = emu.store.stage().await?;
        // Content-Encoding describes the stored object, not transport compression.
        staged
            .write_all(RequestBody::streaming(body, false).into_stream())
            .await?;
        let mut meta = Object {
            name: key.to_owned(),
            content_type: header_str(&parts.headers, "Content-Type"),
            content_encoding: header_str(&parts.headers, "Content-Encoding"),
            content_disposition: header_str(&parts.headers, "Content-Disposition"),
            content_language: header_str(&parts.headers, "Content-Language"),
            cache_control: header_str(&parts.headers, "Cache-Control"),
            md5_hash: header_str(&parts.headers, "Content-MD5"),
            size: staged.len(),
            ..Default::default()
        };
        super::upload::finish_upload(emu, &base, &mut meta, staged, bucket, &conds).await
    }
    .await;
    match upload {
        Ok(meta) => EmuResponse::new(StatusCode::OK)
            .header("ETag", meta.etag)
            .header("X-Goog-Generation", meta.generation.to_string()),
        Err(error) => EmuResponse::from_error(&error),
    }
}
