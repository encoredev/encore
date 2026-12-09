//! The Encore dev dashboard server: the dashboard's frontend ([`frontend`]),
//! embedded in the binary or reverse-proxied from a frontend dev server, on a
//! plain HTTP/axum listener ([`serve`]). The data the frontend shows comes
//! from the daemon's API (`encore.daemon.v3`), which the daemon serves beside
//! it.

pub mod editors;
mod embedded;

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::extract::Request;
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::post;
use tokio::net::TcpListener;

pub use editors::local_path;

/// The dashboard's frontend: everything that is not an API call is a
/// frontend asset, and the stub of the GraphQL endpoint it calls.
///
/// The assets are reverse-proxied to `ENCORE_DEVDASH_URL` when it is set (see
/// [`DashboardProxy`]), and otherwise served from the frontend embedded at
/// build time. A binary built without one serves a page saying so.
pub fn frontend() -> axum::Router {
    let router = axum::Router::new().route("/__graphql", post(graphql_stub));
    if let Some(proxy) = DashboardProxy::from_env() {
        let proxy = Arc::new(proxy);
        router.fallback(move |req: Request| {
            let proxy = proxy.clone();
            async move { proxy.forward(req).await }
        })
    } else if embedded::is_embedded() {
        router.fallback(embedded::serve)
    } else {
        router.fallback(not_embedded)
    }
}

/// Served in place of the frontend by a binary built without one.
async fn not_embedded() -> Response {
    (
        StatusCode::NOT_FOUND,
        Html(
            "<!doctype html><title>Encore dev dashboard</title>\
             <h1>Dev dashboard not included</h1>\
             <p>This build of Encore has no dev dashboard frontend. Build it with \
             <code>ENCORE_DEVDASH_TARBALL</code> set to the dashboard's tarball, or \
             run the daemon with <code>ENCORE_DEVDASH_URL</code> set to a dashboard \
             dev server.</p>",
        ),
    )
        .into_response()
}

/// Largest request body the frontend reverse-proxy will buffer. Frontend asset
/// requests are GETs with no body; this is just a sanity bound.
const MAX_PROXY_BODY: usize = 4 * 1024 * 1024;

/// Reverse-proxies dashboard frontend requests to `ENCORE_DEVDASH_URL`, to
/// develop the dashboard against its `vite` dev server (e.g.
/// `http://localhost:3001`).
struct DashboardProxy {
    client: reqwest::Client,
    /// Base URL, trailing slash trimmed.
    target: String,
}

impl DashboardProxy {
    /// The proxy to `ENCORE_DEVDASH_URL`, if it is set.
    fn from_env() -> Option<Self> {
        let target = std::env::var("ENCORE_DEVDASH_URL").ok()?;
        let target = target.trim_end_matches('/').to_string();
        // Bound every upstream fetch: without timeouts a stalled/half-open
        // connection to the frontend host hangs the request forever, and because
        // this client pools its connection, one stuck request blocks later ones
        // (e.g. visiting a non-served path then loading a real app). A timeout
        // turns that into a logged 502 and lets the pool recover.
        let client = encore_platform::tls::http_client()
            .connect_timeout(Duration::from_secs(5))
            .read_timeout(Duration::from_secs(20))
            .build()
            .unwrap_or_default();
        Some(Self { client, target })
    }

    /// Forwards `req` to the configured frontend and streams the response back.
    async fn forward(&self, req: Request) -> Response {
        let (parts, body) = req.into_parts();
        let path_and_query = parts
            .uri
            .path_and_query()
            .map(|pq| pq.as_str())
            .unwrap_or("/");
        let url = format!("{}{}", self.target, path_and_query);
        tracing::debug!("dev dashboard: proxying {} {}", parts.method, url);

        let body_bytes = match axum::body::to_bytes(body, MAX_PROXY_BODY).await {
            Ok(b) => b,
            Err(_) => return (StatusCode::BAD_REQUEST, "request body too large").into_response(),
        };

        let mut builder = self.client.request(parts.method, &url).body(body_bytes);
        // Forward request headers, dropping Host so reqwest sets the upstream's.
        for (name, value) in parts.headers.iter() {
            if name == header::HOST {
                continue;
            }
            builder = builder.header(name.clone(), value.clone());
        }

        let upstream = match builder.send().await {
            Ok(r) => r,
            Err(err) => {
                tracing::warn!("dev dashboard: proxy to {url} failed: {err}");
                return (
                    StatusCode::BAD_GATEWAY,
                    format!("dev dashboard frontend unavailable: {err}"),
                )
                    .into_response();
            }
        };

        let mut builder = Response::builder().status(upstream.status());
        for (name, value) in upstream.headers().iter() {
            // Skip framing headers — we re-stream the body, so let the server
            // set its own content-length/transfer-encoding.
            if name == header::TRANSFER_ENCODING
                || name == header::CONTENT_LENGTH
                || name == header::CONNECTION
            {
                continue;
            }
            builder = builder.header(name.clone(), value.clone());
        }
        builder
            .body(Body::from_stream(upstream.bytes_stream()))
            .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response())
    }
}

/// Stub for the dashboard's `/__graphql` endpoint.
///
/// The frontend issues GraphQL queries (support-chat customer identity,
/// snippets, lessons, user role) against `/__graphql`. The old Go daemon served
/// this by reverse-proxying to the Encore cloud platform's GraphQL API
/// (`<api-base>/graphql`), injecting the logged-in user's OAuth token (see
/// `cli/daemon/dash/apiproxy` in the v1 repo). The v2 daemon has no auth/login
/// or platform connectivity yet, so there is nothing authenticated to forward
/// to; we return an empty result so those cloud-only features degrade
/// gracefully instead of 404ing.
///
/// TODO: once the v2 daemon gains `encore auth login` + a platform API base
/// URL, replace this with the real authenticated reverse proxy (forward POSTs
/// to `<api-base>/graphql` with `Authorization: Bearer <token>` and the
/// `X-Encore-Dev-Dash`/version headers), mirroring the v1 `apiproxy`.
async fn graphql_stub() -> impl axum::response::IntoResponse {
    (
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        r#"{"data":{}}"#,
    )
}

/// Serves `app` on `listener` until `shutdown` resolves, then drains in
/// flight requests. The caller binds the listener itself (so it can read back
/// the chosen address before serving), and drives `shutdown` from the run's
/// lifecycle (e.g. a `CancellationToken`).
///
/// Handlers are told where each connection came from (axum's
/// `ConnectInfo<SocketAddr>`): a guard on whether a request is local needs it.
pub async fn serve<F>(listener: TcpListener, app: axum::Router, shutdown: F) -> std::io::Result<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    let service = app.into_make_service_with_connect_info::<std::net::SocketAddr>();
    axum::serve(listener, service)
        .with_graceful_shutdown(shutdown)
        .await
}
