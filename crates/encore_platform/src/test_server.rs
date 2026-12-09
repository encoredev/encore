//! A real HTTP server for tests, standing in for the Encore platform.
//!
//! Deliberately a real server rather than a mocked transport: what needs
//! exercising is the actual request path — headers, form encoding, statuses,
//! retries — not a stub of it.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::HeaderMap;
use axum::response::IntoResponse;

/// Whether a reply of this status arrives compressed.
///
/// Every success is, and no failure is: stricter than the platform's own two
/// rules — `api.OK` gzips a REST body over 10KB without consulting
/// `Accept-Encoding`, `/graphql` gzips everything a client will take, and
/// `api.Error` gzips nothing — but it needs no magic number.
///
/// Mirroring the 10KB figure would fail quietly: a fixture drifting under the
/// threshold stops exercising decompression while still passing. This way every
/// success-path test is on it, so dropping reqwest's `gzip` feature fails the
/// suite rather than one test.
fn compressed(status: u16) -> bool {
    (200..300).contains(&status)
}

/// A request the fake platform received.
#[derive(Debug, Clone)]
pub(crate) struct Seen {
    pub method: String,
    /// The request path, without the query string.
    pub path: String,
    /// The query string as sent, without the leading `?`. Empty when there was
    /// none. Recorded because some endpoints carry meaning there — which
    /// environment kind, and whether a fetch is a poll.
    pub query: String,
    pub headers: HeaderMap,
    pub body: String,
}

impl Seen {
    /// A form field from the request body, if it was form-encoded.
    pub fn form_field(&self, name: &str) -> Option<String> {
        url::form_urlencoded::parse(self.body.as_bytes())
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    }
}

/// Canned replies handed out in order — the last one repeats — plus a log of
/// what was asked for.
#[derive(Clone)]
pub(crate) struct Fake {
    replies: Arc<Mutex<VecDeque<(u16, String)>>>,
    seen: Arc<Mutex<Vec<Seen>>>,
    /// Sent as `ETag` on every success, when set. The platform sends one on the
    /// secret values endpoint, and a client that failed to *read* it would
    /// simply never send `If-None-Match` — costing a full decrypt every poll
    /// while every test still passed.
    etag: Arc<Mutex<Option<String>>>,
}

impl Fake {
    /// Every request received so far, in order.
    pub fn requests(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    /// How many requests were received.
    pub fn count(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    /// Makes every success carry this `ETag`.
    pub fn sends_etag(&self, tag: &str) {
        *self.etag.lock().unwrap() = Some(tag.to_owned());
    }
}

/// Starts a fake platform on an ephemeral port, returning its base URL.
pub(crate) async fn serve(replies: Vec<(u16, &str)>) -> (String, Fake) {
    let fake = Fake {
        replies: Arc::new(Mutex::new(
            replies
                .into_iter()
                .map(|(status, body)| (status, body.to_owned()))
                .collect(),
        )),
        seen: Arc::new(Mutex::new(Vec::new())),
        etag: Arc::new(Mutex::new(None)),
    };

    let app = Router::new().fallback(handle).with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    (format!("http://{addr}"), fake)
}

async fn handle(State(fake): State<Fake>, request: Request) -> impl IntoResponse {
    let method = request.method().to_string();
    let path = request.uri().path().to_owned();
    let query = request.uri().query().unwrap_or_default().to_owned();
    let headers = request.headers().clone();
    let body = axum::body::to_bytes(request.into_body(), 64 * 1024)
        .await
        .unwrap_or_else(|_| Bytes::new());

    fake.seen.lock().unwrap().push(Seen {
        method,
        path,
        query,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    });

    let mut replies = fake.replies.lock().unwrap();
    let (status, payload) = if replies.len() > 1 {
        replies.pop_front().unwrap()
    } else {
        replies.front().cloned().unwrap_or((200, "{}".into()))
    };

    let etag = fake.etag.lock().unwrap().clone();
    let mut response = if compressed(status) {
        use std::io::Write;
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(payload.as_bytes()).unwrap();
        let compressed = encoder.finish().unwrap();

        (
            axum::http::StatusCode::from_u16(status).unwrap(),
            [
                (axum::http::header::CONTENT_TYPE, "application/json"),
                (axum::http::header::CONTENT_ENCODING, "gzip"),
            ],
            compressed,
        )
            .into_response()
    } else {
        (
            axum::http::StatusCode::from_u16(status).unwrap(),
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            payload,
        )
            .into_response()
    };

    // Only on success: a 304 carries no fresh validator, and neither does a
    // refusal.
    if let Some(Ok(value)) = etag
        .filter(|_| (200..300).contains(&status))
        .map(|tag| tag.parse())
    {
        response
            .headers_mut()
            .insert(axum::http::header::ETAG, value);
    }
    response
}
