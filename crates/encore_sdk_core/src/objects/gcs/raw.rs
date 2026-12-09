//! The GCS JSON API calls the `gcloud-storage` client lacks, or can't
//! express: uploads with object retention, patches that remove metadata keys,
//! reading an object's retention, and downloads, whose response headers say
//! which generation the bytes are of. Authenticated with the client's own
//! token source.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::SystemTime;

use bytes::Bytes;
use futures::{StreamExt, TryStreamExt};
use serde_json::{Map, Value, json};
use token_source::TokenSource;
use tokio::io::AsyncRead;

use crate::objects::{Error, ObjectAttrs, StorageClass};

pub(super) struct Raw {
    http: reqwest::Client,
    token: Option<Arc<dyn TokenSource>>,
    /// The JSON API base, `<endpoint>/storage/v1`.
    api: String,
    /// The upload base, `<endpoint>/upload/storage/v1`.
    upload: String,
}

impl Raw {
    pub(super) fn new(endpoint: &str, token: Option<Arc<dyn TokenSource>>) -> Self {
        let endpoint = endpoint.trim_end_matches('/');
        Self {
            http: reqwest::Client::builder()
                .tls_backend_preconfigured(crate::tls::gcs_client_config())
                .build()
                .expect("the HTTP client builds"),
            token,
            api: format!("{endpoint}/storage/v1"),
            upload: format!("{endpoint}/upload/storage/v1"),
        }
    }

    /// The request with the client's credentials.
    async fn authorized(
        &self,
        req: reqwest::RequestBuilder,
    ) -> Result<reqwest::RequestBuilder, Error> {
        Ok(match &self.token {
            Some(ts) => {
                let token = ts
                    .token()
                    .await
                    .map_err(|e| Error::Internal(anyhow::anyhow!("unable to get a token: {e}")))?;
                // The token source gives the whole header value, `Bearer
                // <token>`, as the storage client sends it.
                req.header(reqwest::header::AUTHORIZATION, token)
            }
            None => req,
        })
    }

    async fn send(&self, req: reqwest::RequestBuilder) -> Result<Value, Error> {
        let req = self.authorized(req).await?;
        let resp = req.send().await.map_err(|e| Error::Other(e.into()))?;
        let status = resp.status();
        let body = resp.bytes().await.map_err(|e| Error::Other(e.into()))?;
        if status.is_success() {
            if body.is_empty() {
                return Ok(Value::Null);
            }
            return serde_json::from_slice(&body).map_err(|e| Error::Other(e.into()));
        }
        Err(error_from_response(status.as_u16(), &body))
    }

    fn object_url(&self, bucket: &str, object: &str) -> String {
        format!(
            "{}/b/{}/o/{}",
            self.api,
            urlencoding::encode(bucket),
            urlencoding::encode(object)
        )
    }

    pub(super) async fn get(
        &self,
        bucket: &str,
        object: &str,
        generation: Option<i64>,
    ) -> Result<Value, Error> {
        let mut query = vec![];
        if let Some(generation) = generation {
            query.push(("generation", generation.to_string()));
        }
        self.send(self.http.get(self.object_url(bucket, object)).query(&query))
            .await
    }

    /// Begins a download of the object's data (`alt=media`), of `range` if
    /// one is given (a `Range` header's value): the response, once its
    /// headers are in. Its body is the data.
    pub(super) async fn download(
        &self,
        bucket: &str,
        object: &str,
        generation: Option<i64>,
        range: Option<String>,
    ) -> Result<reqwest::Response, Error> {
        let mut query = vec![("alt", "media".to_string())];
        if let Some(generation) = generation {
            query.push(("generation", generation.to_string()));
        }
        let mut req = self.http.get(self.object_url(bucket, object)).query(&query);
        if let Some(range) = range {
            req = req.header(reqwest::header::RANGE, range);
        }
        let resp = self
            .authorized(req)
            .await?
            .send()
            .await
            .map_err(|e| Error::Other(e.into()))?;
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        // 416 Range Not Satisfiable: the range lies outside the object.
        if status.as_u16() == 416 {
            return Err(Error::invalid("the byte range lies outside the object"));
        }
        let body = resp.bytes().await.map_err(|e| Error::Other(e.into()))?;
        Err(error_from_response(status.as_u16(), &body))
    }

    pub(super) async fn patch(
        &self,
        bucket: &str,
        object: &str,
        query: &[(&str, String)],
        body: Value,
    ) -> Result<Value, Error> {
        self.send(
            self.http
                .patch(self.object_url(bucket, object))
                .query(query)
                .json(&body),
        )
        .await
    }

    /// A multipart upload: `metadata` (the object resource) and the data,
    /// streamed from `data`.
    pub(super) async fn upload(
        &self,
        bucket: &str,
        query: &[(&str, String)],
        metadata: Value,
        data: Box<dyn AsyncRead + Unpin + Send + Sync + 'static>,
    ) -> Result<Value, Error> {
        // The data isn't scanned for the boundary, so it must be one the data
        // can't contain by chance or design: random for each upload.
        let boundary = format!("encore_{:032x}", rand::random::<u128>());
        let content_type = metadata
            .get("contentType")
            .and_then(Value::as_str)
            .unwrap_or("application/octet-stream")
            .to_string();
        if content_type.bytes().any(|b| b.is_ascii_control()) {
            return Err(Error::invalid(
                "a content type can't contain control characters",
            ));
        }
        let head = format!(
            "--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{metadata}\r\n--{boundary}\r\nContent-Type: {content_type}\r\n\r\n"
        );
        let tail = format!("\r\n--{boundary}--\r\n");
        let body = futures::stream::once(async move { Ok::<_, std::io::Error>(Bytes::from(head)) })
            .chain(tokio_util::io::ReaderStream::new(data))
            .chain(futures::stream::once(async move {
                Ok::<_, std::io::Error>(Bytes::from(tail))
            }));

        let mut q: Vec<(&str, String)> = query.to_vec();
        q.push(("uploadType", "multipart".to_string()));
        let url = format!("{}/b/{}/o", self.upload, urlencoding::encode(bucket));
        self.send(
            self.http
                .post(url)
                .query(&q)
                .header(
                    reqwest::header::CONTENT_TYPE,
                    format!("multipart/related; boundary={boundary}"),
                )
                .body(reqwest::Body::wrap_stream(
                    body.map_err(std::io::Error::other),
                )),
        )
        .await
    }
}

/// The core's error for a failed GCS JSON API response.
pub(super) fn error_from_response(status: u16, body: &[u8]) -> Error {
    let parsed: Option<Value> = serde_json::from_slice(body).ok();
    let message = parsed
        .as_ref()
        .and_then(|v| v.pointer("/error/message"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| String::from_utf8_lossy(body).into_owned());
    let reasons: Vec<&str> = parsed
        .as_ref()
        .and_then(|v| v.pointer("/error/errors"))
        .and_then(Value::as_array)
        .map(|errs| {
            errs.iter()
                .filter_map(|e| e.get("reason").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default();
    classify(status, &reasons, &message)
}

/// Classifies a GCS error by its status, reasons and message.
pub(super) fn classify(status: u16, reasons: &[&str], message: &str) -> Error {
    match status {
        404 => Error::NotFound,
        412 => Error::PreconditionFailed,
        403 if is_retention(reasons, message) => Error::Retained,
        400 => Error::invalid(message.to_string()),
        _ => Error::Other(anyhow::anyhow!("GCS returned {status}: {message}")),
    }
}

fn is_retention(reasons: &[&str], message: &str) -> bool {
    reasons
        .iter()
        .any(|r| r.eq_ignore_ascii_case("retentionPolicyNotMet"))
        || message.to_ascii_lowercase().contains("retention")
}

/// The provider's name of a storage class, `None` for the provider's default.
pub(super) fn class_name(class: StorageClass) -> Option<&'static str> {
    match class {
        StorageClass::Standard => Some("STANDARD"),
        StorageClass::Infrequent => Some("NEARLINE"),
        StorageClass::Cold => Some("COLDLINE"),
        // Autoclass decides; an object in an Autoclass bucket names none.
        StorageClass::Auto => None,
    }
}

/// The storage class a provider's class name stands for.
pub(super) fn class_from_name(name: &str) -> Option<StorageClass> {
    match name {
        "STANDARD" => Some(StorageClass::Standard),
        "NEARLINE" => Some(StorageClass::Infrequent),
        "COLDLINE" => Some(StorageClass::Cold),
        _ => None,
    }
}

/// An RFC 3339 timestamp, as GCS writes and reads them.
pub(super) fn rfc3339(t: SystemTime) -> String {
    chrono::DateTime::<chrono::Utc>::from(t).to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn parse_time(v: Option<&Value>) -> Option<SystemTime> {
    let s = v?.as_str()?;
    chrono::DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|t| SystemTime::from(t.with_timezone(&chrono::Utc)))
}

/// The value of a JSON field that GCS writes as a string or a number.
fn int_field(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::String(s) => s.parse().ok(),
        Value::Number(n) => n.as_i64(),
        _ => None,
    }
}

/// An object resource's attributes. `name` is the object's name in the
/// bucket, key prefix stripped; `auto` reports every object's class as
/// [`StorageClass::Auto`].
pub(super) fn attrs_from_json(obj: &Value, name: String, auto: bool) -> ObjectAttrs {
    let str_field = |key: &str| obj.get(key).and_then(Value::as_str).map(str::to_string);
    let metadata: BTreeMap<String, String> = obj
        .get("metadata")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string())))
                .collect()
        })
        .unwrap_or_default();
    let storage_class = if auto {
        Some(StorageClass::Auto)
    } else {
        str_field("storageClass").and_then(|c| class_from_name(&c))
    };
    ObjectAttrs {
        name,
        version: int_field(obj.get("generation")).map(|g| g.to_string()),
        size: int_field(obj.get("size")).unwrap_or_default().max(0) as u64,
        content_type: str_field("contentType"),
        etag: str_field("etag").unwrap_or_default(),
        cache_control: str_field("cacheControl").filter(|s| !s.is_empty()),
        content_disposition: str_field("contentDisposition").filter(|s| !s.is_empty()),
        metadata,
        last_modified: parse_time(obj.get("timeCreated")),
        storage_class,
        retain_until: parse_time(obj.pointer("/retention/retainUntilTime")),
    }
}

/// The object's metageneration, for a patch's precondition.
pub(super) fn metageneration(obj: &Value) -> Option<i64> {
    int_field(obj.get("metageneration"))
}

/// The object resource fields for content type, cache control, content
/// disposition and metadata, set to what is given.
pub(super) fn attrs_body(
    content_type: Option<&str>,
    cache_control: Option<&str>,
    content_disposition: Option<&str>,
    metadata: &BTreeMap<String, String>,
) -> Map<String, Value> {
    let mut body = Map::new();
    if let Some(v) = content_type {
        body.insert("contentType".into(), json!(v));
    }
    if let Some(v) = cache_control {
        body.insert("cacheControl".into(), json!(v));
    }
    if let Some(v) = content_disposition {
        body.insert("contentDisposition".into(), json!(v));
    }
    if !metadata.is_empty() {
        body.insert("metadata".into(), json!(metadata));
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retention_errors_are_retained() {
        assert!(matches!(
            classify(403, &["retentionPolicyNotMet"], "x"),
            Error::Retained
        ));
        assert!(matches!(
            classify(
                403,
                &["forbidden"],
                "Object 'a' is subject to object retention and cannot be deleted"
            ),
            Error::Retained
        ));
        assert!(matches!(
            classify(403, &["forbidden"], "no access"),
            Error::Other(_)
        ));
        assert!(matches!(classify(412, &[], ""), Error::PreconditionFailed));
        assert!(matches!(
            classify(400, &[], "bad"),
            Error::InvalidArgument(_)
        ));
    }

    #[test]
    fn attrs_read_from_an_object_resource() {
        let obj = json!({
            "name": "p/a.txt",
            "generation": "1730000000000",
            "metageneration": "3",
            "size": "12",
            "contentType": "text/plain",
            "etag": "CJ",
            "cacheControl": "no-cache",
            "metadata": {"owner": "42"},
            "timeCreated": "2026-10-29T10:00:00.000Z",
            "storageClass": "NEARLINE",
            "retention": {"mode": "Unlocked", "retainUntilTime": "2030-01-01T00:00:00Z"}
        });
        let attrs = attrs_from_json(&obj, "a.txt".into(), false);
        assert_eq!(attrs.name, "a.txt");
        assert_eq!(attrs.version.as_deref(), Some("1730000000000"));
        assert_eq!(attrs.size, 12);
        assert_eq!(attrs.cache_control.as_deref(), Some("no-cache"));
        assert_eq!(attrs.content_disposition, None);
        assert_eq!(attrs.metadata.get("owner").map(String::as_str), Some("42"));
        assert_eq!(attrs.storage_class, Some(StorageClass::Infrequent));
        assert!(attrs.last_modified.is_some());
        assert!(attrs.retain_until.is_some());
        assert_eq!(metageneration(&obj), Some(3));
        assert_eq!(
            attrs_from_json(&obj, "a.txt".into(), true).storage_class,
            Some(StorageClass::Auto)
        );
    }
}
