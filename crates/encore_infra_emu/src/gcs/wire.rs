//! Internal request/response types shared by the dispatcher and the batch
//! handler, decoupled from axum so a single dispatch path serves both the live
//! HTTP server and re-entrant batch sub-requests.

use std::io::{self, Write};
use std::pin::Pin;
use std::task::{Context, Poll};

use axum::body::Body;
use axum::response::Response;
use bytes::Bytes;
use flate2::write::GzDecoder;
use http::{HeaderMap, HeaderValue, Method, StatusCode, Uri};
use serde::Serialize;
use tokio_stream::{Stream, StreamExt};

use super::store::ObjectBody;

/// A request to dispatch. Built either from an incoming axum request or from a
/// sub-request parsed out of a `/batch/storage/v1` body.
pub(crate) struct EmuRequest {
    pub method: Method,
    pub uri: Uri,
    pub headers: HeaderMap,
    pub body: RequestBody,
}

/// A request's body: read whole, or (an upload's) read as it arrives.
pub(crate) enum RequestBody {
    Full(Bytes),
    Streaming(BodyStream),
}

/// A request body, as it arrives.
pub(crate) type BodyStream = Pin<Box<dyn Stream<Item = io::Result<Bytes>> + Send>>;

impl RequestBody {
    /// `body`, read as it arrives; gunzipped as it is if it was sent
    /// gzipped.
    pub fn streaming(body: Body, gzip: bool) -> Self {
        let raw: BodyStream = Box::pin(
            body.into_data_stream()
                .map(|chunk| chunk.map_err(io::Error::other)),
        );
        RequestBody::Streaming(if gzip {
            Box::pin(Gunzip::new(raw))
        } else {
            raw
        })
    }

    /// The whole of the body.
    pub async fn into_bytes(self) -> io::Result<Bytes> {
        match self {
            RequestBody::Full(bytes) => Ok(bytes),
            RequestBody::Streaming(mut stream) => {
                let mut all = Vec::new();
                while let Some(chunk) = stream.next().await {
                    all.extend_from_slice(&chunk?);
                }
                Ok(Bytes::from(all))
            }
        }
    }

    /// The body, as a stream of chunks.
    pub fn into_stream(self) -> BodyStream {
        match self {
            RequestBody::Full(bytes) => Box::pin(tokio_stream::once(Ok(bytes))),
            RequestBody::Streaming(stream) => stream,
        }
    }
}

/// Whether a request with the method `method` and the query `query` carries
/// an object's bytes: a media or multipart upload, or a chunk of a resumable
/// one. Its body is read as it arrives.
pub(crate) fn carries_object(method: &Method, query: &str) -> bool {
    if *method != Method::POST && *method != Method::PUT {
        return false;
    }
    form_urlencoded::parse(query.as_bytes()).any(|(k, v)| {
        (k == "uploadType" && (v == "media" || v == "multipart"))
            || (k == "upload_id" && !v.is_empty())
    })
}

/// Gunzips a stream of gzipped chunks as they arrive.
struct Gunzip {
    inner: BodyStream,
    /// `None` once the stream has ended.
    decoder: Option<GzDecoder<Vec<u8>>>,
}

impl Gunzip {
    fn new(inner: BodyStream) -> Self {
        Gunzip {
            inner,
            decoder: Some(GzDecoder::new(Vec::new())),
        }
    }
}

impl Stream for Gunzip {
    type Item = io::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            if self.decoder.is_none() {
                return Poll::Ready(None);
            }
            let next = std::task::ready!(self.inner.as_mut().poll_next(cx));
            let decoder = self.decoder.as_mut().expect("checked above");
            let out = match next {
                Some(Ok(chunk)) => decoder
                    .write_all(&chunk)
                    .map(|()| std::mem::take(decoder.get_mut())),
                Some(Err(e)) => Err(e),
                None => {
                    let decoder = self.decoder.take().expect("checked above");
                    decoder.finish()
                }
            };
            match out {
                Ok(out) if out.is_empty() => continue,
                Ok(out) => return Poll::Ready(Some(Ok(Bytes::from(out)))),
                Err(e) => {
                    self.decoder = None;
                    return Poll::Ready(Some(Err(e)));
                }
            }
        }
    }
}

/// A response produced by the dispatcher.
pub(crate) struct EmuResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: EmuBody,
}

/// A response's body: in memory, or part of an object, read as it is sent.
pub(crate) enum EmuBody {
    Full(Bytes),
    Object {
        body: ObjectBody,
        offset: u64,
        len: u64,
    },
}

impl EmuResponse {
    pub fn new(status: StatusCode) -> Self {
        EmuResponse {
            status,
            headers: HeaderMap::new(),
            body: EmuBody::Full(Bytes::new()),
        }
    }

    /// Sets a header, ignoring invalid names/values.
    pub fn header(mut self, name: &'static str, value: impl AsRef<str>) -> Self {
        if let Ok(v) = HeaderValue::from_str(value.as_ref()) {
            self.headers.insert(name, v);
        }
        self
    }

    pub fn set_header(&mut self, name: &'static str, value: impl AsRef<str>) {
        if let Ok(v) = HeaderValue::from_str(value.as_ref()) {
            self.headers.insert(name, v);
        }
    }

    /// A JSON response (compact, like Go's `json.NewEncoder`), HTTP 200.
    pub fn json<T: Serialize>(value: &T) -> Self {
        match serde_json::to_vec(value) {
            Ok(body) => EmuResponse::new(StatusCode::OK)
                .header("Content-Type", "application/json; charset=utf-8")
                .with_body(Bytes::from(body)),
            Err(_) => EmuResponse::gapi_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to encode response",
            ),
        }
    }

    pub fn with_body(mut self, body: Bytes) -> Self {
        self.body = EmuBody::Full(body);
        self
    }

    /// Sends `len` bytes of `body`, from `offset` on, as they are read.
    pub fn with_object_body(mut self, body: ObjectBody, offset: u64, len: u64) -> Self {
        self.body = EmuBody::Object { body, offset, len };
        self
    }

    /// A GCS-style API error body (port of `gapiError`).
    pub fn gapi_error(code: StatusCode, message: impl Into<String>) -> Self {
        Self::gapi_error_with_reason(code, super::error::reason_for(code), message)
    }

    /// The GCS-style error body for `err`, with its reason.
    pub fn from_error(err: &super::error::Error) -> Self {
        Self::gapi_error_with_reason(err.status(), err.reason(), err.message())
    }

    /// The GCS-style error body for `err`, its message after `context`.
    pub fn from_error_in(context: &str, err: &super::error::Error) -> Self {
        Self::gapi_error_with_reason(
            err.status(),
            err.reason(),
            format!("{context}: {}", err.message()),
        )
    }

    /// A GCS-style API error body, whose one error gives `reason`, as GCS's
    /// `error.errors[].reason`.
    pub fn gapi_error_with_reason(
        code: StatusCode,
        reason: &str,
        message: impl Into<String>,
    ) -> Self {
        let mut code = code;
        if code.as_u16() == 0 {
            code = StatusCode::INTERNAL_SERVER_ERROR;
        }
        let mut message = message.into();
        if message.is_empty() {
            message = code.canonical_reason().unwrap_or("error").to_string();
        }

        #[derive(Serialize)]
        struct Body<'a> {
            error: Inner<'a>,
        }
        #[derive(Serialize)]
        struct Inner<'a> {
            code: u16,
            message: String,
            errors: [Detail<'a>; 1],
        }
        #[derive(Serialize)]
        struct Detail<'a> {
            message: &'a str,
            domain: &'static str,
            reason: &'a str,
        }

        let body = serde_json::to_vec_pretty(&Body {
            error: Inner {
                code: code.as_u16(),
                errors: [Detail {
                    message: &message,
                    domain: "global",
                    reason,
                }],
                message: message.clone(),
            },
        })
        .unwrap_or_default();

        EmuResponse {
            status: code,
            headers: HeaderMap::new(),
            body: EmuBody::Full(Bytes::from(body)),
        }
        .header("Content-Type", "application/json; charset=utf-8")
    }

    /// Converts to an axum response for the live HTTP server.
    pub fn into_axum(self) -> Response {
        let body = match self.body {
            EmuBody::Full(bytes) => Body::from(bytes),
            EmuBody::Object { body, offset, len } => match body.into_stream(offset, len) {
                Ok(stream) => Body::from_stream(stream),
                Err(e) => {
                    return EmuResponse::gapi_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("failed to read object: {e}"),
                    )
                    .into_axum();
                }
            },
        };
        let mut resp = Response::new(body);
        *resp.status_mut() = self.status;
        *resp.headers_mut() = self.headers;
        resp
    }

    /// Reads a body that is read as it is sent into memory, as a batch
    /// response, which is one message, needs it.
    pub async fn buffered(mut self) -> Self {
        if let EmuBody::Object { body, offset, len } = self.body {
            self.body = EmuBody::Full(Bytes::new());
            match body.into_bytes().await {
                Ok(bytes) => {
                    let end = bytes.len().min((offset + len) as usize);
                    self.body = EmuBody::Full(bytes.slice((offset as usize).min(end)..end));
                }
                Err(e) => {
                    return EmuResponse::gapi_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("failed to read object: {e}"),
                    );
                }
            }
        }
        self
    }

    /// Serializes as an HTTP/1.1 response message, for embedding in a batch
    /// `multipart/mixed` part (port of `rsp.Write`). The body must be
    /// [`buffered`](Self::buffered); one that is not is left out.
    pub fn write_http_1_1(&self) -> Vec<u8> {
        let reason = self.status.canonical_reason().unwrap_or("");
        let mut out = format!("HTTP/1.1 {} {}\r\n", self.status.as_u16(), reason).into_bytes();
        for (name, value) in self.headers.iter() {
            out.extend_from_slice(name.as_str().as_bytes());
            out.extend_from_slice(b": ");
            out.extend_from_slice(value.as_bytes());
            out.extend_from_slice(b"\r\n");
        }
        let body = match &self.body {
            EmuBody::Full(bytes) => &bytes[..],
            EmuBody::Object { .. } => &[],
        };
        out.extend_from_slice(format!("Content-Length: {}\r\n", body.len()).as_bytes());
        out.extend_from_slice(b"\r\n");
        out.extend_from_slice(body);
        out
    }
}
