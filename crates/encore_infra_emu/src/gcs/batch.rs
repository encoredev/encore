//! Batch requests (`/batch/storage/v1`) — port of `batch.go`.
//!
//! Each `multipart/mixed` part carries an `application/http` sub-request, which
//! we re-dispatch through [`super::handler::dispatch`] and serialize back into a
//! `multipart/mixed` response with the matching `Content-ID`.

use bytes::Bytes;
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};

use super::GcsEmu;
use super::error::{Error, Result};
use super::handler::dispatch;
use super::multipart::extract_boundary;
use super::wire::RequestBody;
use super::wire::{EmuRequest, EmuResponse};

/// A stable response boundary. `Date::now`/randomness aren't available here, and
/// a dev emulator never needs an unguessable boundary.
const RESPONSE_BOUNDARY: &str = "batch_encore_infra_emu_boundary_3f1c8a2e";

pub(crate) async fn handle_batch(
    emu: &GcsEmu,
    content_type: &str,
    body: Bytes,
    outer_host: &str,
) -> EmuResponse {
    let Some(boundary) = extract_boundary(content_type) else {
        return EmuResponse::gapi_error(
            StatusCode::BAD_REQUEST,
            "missing multipart boundary".to_string(),
        );
    };

    let stream = tokio_stream::once(Ok::<Bytes, std::io::Error>(body));
    let mut mp = multer::Multipart::new(stream, boundary);

    let mut content_ids: Vec<Option<String>> = Vec::new();
    let mut reqs: Vec<EmuRequest> = Vec::new();

    loop {
        let field = match mp.next_field().await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => return EmuResponse::gapi_error(StatusCode::BAD_REQUEST, e.to_string()),
        };

        let part_ct = field
            .headers()
            .get("Content-Type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        if part_ct != "application/http" {
            return EmuResponse::gapi_error(
                StatusCode::BAD_REQUEST,
                format!("Content-Type: want=application/http, got={part_ct}"),
            );
        }
        let content_id = field
            .headers()
            .get("Content-ID")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());

        let content = match field.bytes().await {
            Ok(b) => b,
            Err(e) => return EmuResponse::gapi_error(StatusCode::BAD_REQUEST, e.to_string()),
        };

        match parse_embedded_request(&content, outer_host) {
            Ok(req) => {
                reqs.push(req);
                content_ids.push(content_id);
            }
            Err(e) => return EmuResponse::gapi_error(StatusCode::BAD_REQUEST, e.message()),
        }
    }

    // Run each sub-request and serialize the responses.
    let mut out = Vec::new();
    for (req, content_id) in reqs.into_iter().zip(content_ids) {
        let resp = dispatch(emu, req).await.buffered().await;

        out.extend_from_slice(format!("--{RESPONSE_BOUNDARY}\r\n").as_bytes());
        out.extend_from_slice(b"Content-Type: application/http\r\n");
        if let Some(cid) = content_id {
            let cid = if let Some(rest) = cid.strip_prefix('<') {
                format!("<response-{rest}")
            } else {
                format!("response-{cid}")
            };
            out.extend_from_slice(format!("Content-ID: {cid}\r\n").as_bytes());
        }
        out.extend_from_slice(b"\r\n");
        out.extend_from_slice(&resp.write_http_1_1());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(format!("--{RESPONSE_BOUNDARY}--\r\n").as_bytes());

    EmuResponse::new(StatusCode::OK)
        .header(
            "Content-Type",
            format!("multipart/mixed; boundary={RESPONSE_BOUNDARY}"),
        )
        .with_body(Bytes::from(out))
}

/// Parses an embedded `application/http` request: request-line + headers via
/// httparse, with the remaining bytes as the body. The host is patched from the
/// outer request, since encoded requests omit it.
fn parse_embedded_request(content: &[u8], outer_host: &str) -> Result<EmuRequest> {
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut parsed = httparse::Request::new(&mut headers);
    let body_offset = match parsed
        .parse(content)
        .map_err(|e| Error::bad_request(format!("unable to parse request: {e}")))?
    {
        httparse::Status::Complete(n) => n,
        httparse::Status::Partial => return Err(Error::bad_request("incomplete embedded request")),
    };

    let method = Method::from_bytes(parsed.method.unwrap_or("GET").as_bytes())
        .map_err(|_| Error::bad_request("bad method in embedded request"))?;
    let uri: Uri = parsed
        .path
        .unwrap_or("/")
        .parse()
        .map_err(|_| Error::bad_request("bad request target in embedded request"))?;

    let mut hmap = HeaderMap::new();
    for h in parsed.headers.iter() {
        if h.name.is_empty() {
            continue;
        }
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(h.name.as_bytes()),
            HeaderValue::from_bytes(h.value),
        ) {
            hmap.append(name, value);
        }
    }
    if !outer_host.is_empty()
        && let Ok(v) = HeaderValue::from_str(outer_host)
    {
        hmap.insert("host", v);
    }

    Ok(EmuRequest {
        method,
        uri,
        headers: hmap,
        body: RequestBody::Full(Bytes::copy_from_slice(&content[body_offset..])),
    })
}
