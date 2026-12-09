//! multipart/related upload body reader (port of `multipart.go`).

use super::error::{Error, Result};
use super::store::Staged;
use super::types::Object;
use super::wire::BodyStream;

/// Extracts the `boundary` parameter from a `multipart/*` Content-Type header.
///
/// `multer::parse_boundary` only accepts `multipart/form-data`, but GCS uses
/// `multipart/related` (uploads) and `multipart/mixed` (batch), so we parse the
/// boundary ourselves and hand it to `multer::Multipart::new`.
pub(crate) fn extract_boundary(content_type: &str) -> Option<String> {
    for part in content_type.split(';') {
        let part = part.trim();
        if let Some(rest) = part.strip_prefix("boundary=") {
            return Some(rest.trim().trim_matches('"').to_string());
        }
    }
    None
}

/// Reads a `multipart/related` insert body: part one is the object metadata
/// (JSON), part two is the file contents, which are written to `contents` as
/// they arrive.
pub(crate) async fn read_multipart_insert(
    content_type: &str,
    body: BodyStream,
    contents: &mut Staged,
) -> Result<Object> {
    if !content_type.starts_with("multipart/related") {
        return Err(Error::bad_request(format!(
            "failed to parse Content-Type header: {content_type:?}"
        )));
    }
    let boundary = extract_boundary(content_type).ok_or_else(|| {
        Error::bad_request(format!(
            "Content-Type header is missing boundary: {content_type:?}"
        ))
    })?;

    let mut mp = multer::Multipart::new(body, boundary);

    let meta_part = mp
        .next_field()
        .await
        .map_err(|e| Error::bad_request(format!("failed to read first part of body: {e}")))?
        .ok_or_else(|| Error::bad_request("missing first multipart part"))?;
    let meta_bytes = meta_part
        .bytes()
        .await
        .map_err(|e| Error::bad_request(format!("failed to read first part: {e}")))?;
    let mut obj: Object = serde_json::from_slice(&meta_bytes)
        .map_err(|e| Error::bad_request(format!("failed to parse body as json: {e}")))?;

    let mut content_part = mp
        .next_field()
        .await
        .map_err(|e| Error::bad_request(format!("failed to read second part of body: {e}")))?
        .ok_or_else(|| Error::bad_request("missing second multipart part"))?;
    let read = |e| Error::bad_request(format!("failed to read second part: {e}"));
    while let Some(chunk) = content_part.chunk().await.map_err(read)? {
        contents.write(chunk).await?;
    }

    obj.size = contents.len();
    Ok(obj)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;

    #[tokio::test]
    async fn parses_related_parts() {
        let boundary = "BOUNDARY";
        let body = format!(
            "--{b}\r\nContent-Type: application/json\r\n\r\n{{\"name\":\"mp.txt\"}}\r\n--{b}\r\nContent-Type: text/plain\r\n\r\ndata-here\r\n--{b}--\r\n",
            b = boundary
        );
        let ct = format!("multipart/related; boundary={boundary}");
        let body = crate::gcs::wire::RequestBody::Full(Bytes::from(body)).into_stream();
        let mut contents = Staged::in_memory();
        let obj = read_multipart_insert(&ct, body, &mut contents)
            .await
            .expect("should parse");
        assert_eq!(obj.name, "mp.txt");
        assert_eq!(obj.size, 9);
        assert_eq!(&contents.into_bytes().await.unwrap()[..], b"data-here");
    }
}
