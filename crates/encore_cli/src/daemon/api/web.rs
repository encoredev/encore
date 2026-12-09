//! The API over HTTP on localhost: what a browser reaches.
//!
//! A port on localhost is reachable by every process on the machine and, in a
//! browser, by every page the developer happens to have open. The API can run
//! SQL and call the app, so a request over HTTP is let through only if it is
//! local, four ways:
//!
//! - **It comes from this machine.** The connection is from a loopback
//!   address. Whatever address the daemon listens on, nothing on the network
//!   gets in.
//! - **Its `Host` is this machine.** A page that has its own name resolve to
//!   127.0.0.1 is asking for that name, not for localhost (DNS rebinding).
//! - **Its `Origin`, if it has one, is the dashboard's.** A browser says where
//!   the page making a request was loaded from, and no page can lie about it.
//! - **With no `Origin`, it is not another page's.** A browser leaves the
//!   `Origin` out of a GET a page makes without asking to read the answer (an
//!   image, a script, a link followed), and says in `Sec-Fetch-Site` whether
//!   the page is the one being asked. A request with neither header is not a
//!   browser's: a tool's, or an MCP host's.
//!
//! There is no token. A process that runs as the developer could read one as
//! easily as it can use the daemon's local socket; what a token would add is
//! keeping out other users of the same machine, which is not worth a secret in
//! every MCP host's configuration and a handoff to the dashboard.
//!
//! The MCP server (`/mcp/…`, see [`mcp`](crate::daemon::mcp)) is behind the
//! same guard. Object URLs ([`signed`](super::signed)) are the
//! exception: one is good for one object, for a while, to whoever has it. The dashboard's frontend, which the daemon proxies, is not the guard's:
//! it is pages, not data. Nor is the endpoint a test's service calls reach
//! ([`calls`](crate::daemon::test::calls)): it answers each with an error and
//! does nothing else.

use std::net::SocketAddr;
use std::sync::Arc;
use tokio_stream::StreamExt;

use axum::body::Body;
use axum::extract::{ConnectInfo, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use encore_daemon_api as v3;
use encore_infra_emu::gcs::{BaseUrl, FileStore, Store};
use tower_http::cors::{AllowHeaders, AllowOrigin, CorsLayer};

use super::Api;
use super::objects::{self, MAX_TRANSFER_BYTES};
use super::signed::{self, Grant, ObjectUrls};

/// What says whether a request over HTTP is local.
pub struct Guard {
    /// The origins a browser's request may come from.
    origins: Vec<String>,
}

impl Guard {
    /// The guard of a daemon serving HTTP on `addr`, where the dashboard is.
    /// `extra` are origins allowed beside the dashboard's own: where a
    /// frontend under development is served from.
    pub fn new(addr: SocketAddr, extra: &[String]) -> Self {
        let port = addr.port();
        let mut origins: Vec<String> = ["localhost", "127.0.0.1", "[::1]"]
            .iter()
            .map(|host| format!("http://{host}:{port}"))
            .collect();
        origins.extend(
            extra
                .iter()
                .map(|origin| origin.trim_end_matches('/').to_string()),
        );
        Self { origins }
    }

    /// Why a request from `peer` with `headers` is refused, if it is. `peer`
    /// is `None` when the server did not say where the connection came from,
    /// which is refused too: nothing is let through on an assumption.
    fn refuses(&self, peer: Option<SocketAddr>, headers: &HeaderMap) -> Option<&'static str> {
        if !peer.is_some_and(|peer| peer.ip().to_canonical().is_loopback()) {
            return Some("requests are only accepted from localhost");
        }
        let text = |name: &str| {
            headers
                .get(name)
                .and_then(|value: &HeaderValue| value.to_str().ok())
        };
        if !text(header::HOST.as_str()).is_some_and(names_this_machine) {
            return Some("request Host header must target localhost");
        }
        match text(header::ORIGIN.as_str()) {
            Some(origin) if self.origins.iter().any(|allowed| allowed == origin) => None,
            Some(_) => Some("request origin is not allowed"),
            // `none` is no page at all: an address typed, or a bookmark.
            None if text(SEC_FETCH_SITE)
                .is_some_and(|site| !matches!(site, "same-origin" | "none")) =>
            {
                Some("request comes from another page")
            }
            None => None,
        }
    }
}

/// Where a browser says a request comes from, relative to what it asks:
/// `same-origin`, `same-site` (another port of this machine among them),
/// `cross-site`, or `none`.
const SEC_FETCH_SITE: &str = "sec-fetch-site";

/// Whether a `Host` header names this machine by one of its own names.
fn names_this_machine(host: &str) -> bool {
    let name = match host.rsplit_once(':') {
        // An IPv6 address has colons of its own, inside its brackets.
        Some((name, port)) if !port.contains(']') => name,
        _ => host,
    };
    matches!(name, "localhost" | "127.0.0.1" | "[::1]")
}

/// The origins allowed beside the dashboard's own, from
/// `ENCORE_DEVDASH_ALLOWED_ORIGINS` (comma-separated).
pub fn extra_origins() -> Vec<String> {
    std::env::var("ENCORE_DEVDASH_ALLOWED_ORIGINS")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|origin| !origin.is_empty())
        .map(str::to_string)
        .collect()
}

/// What the daemon serves over HTTP beside the dashboard's frontend: the API,
/// the MCP server, the object URLs, and where a test's service calls go.
///
/// The guard needs to know where each connection came from, so whatever
/// serves these has to say: axum's `into_make_service_with_connect_info`.
pub fn routes(api: &Api, guard: Guard) -> axum::Router {
    let guard = Arc::new(guard);
    let rpc = api
        .router()
        .into_axum_service()
        .with_limits(super::limits());
    let mut guarded = axum::Router::new();
    for service in [
        v3::HOST_SERVICE_NAME,
        v3::APPS_SERVICE_NAME,
        v3::WORKSPACES_SERVICE_NAME,
        v3::SESSIONS_SERVICE_NAME,
        v3::TELEMETRY_SERVICE_NAME,
        v3::POSTGRES_DATABASES_SERVICE_NAME,
        v3::CLICK_HOUSE_DATABASES_SERVICE_NAME,
        v3::OBJECTS_SERVICE_NAME,
        v3::PUB_SUB_SERVICE_NAME,
        v3::REDIS_DATABASES_SERVICE_NAME,
        v3::NAMESPACES_SERVICE_NAME,
        v3::SECRETS_SERVICE_NAME,
        v3::CONFIGS_SERVICE_NAME,
        v3::POLICIES_SERVICE_NAME,
        v3::JOBS_SERVICE_NAME,
        v3::BUILDS_SERVICE_NAME,
        v3::MCP_CLIENTS_SERVICE_NAME,
        v3::PRODUCT_TELEMETRY_SERVICE_NAME,
        v3::MIGRATIONS_SERVICE_NAME,
        v3::BUG_REPORTS_SERVICE_NAME,
        v3::CORS_SERVICE_NAME,
    ] {
        guarded = guarded.route_service(&format!("/{service}/{{method}}"), rpc.clone());
    }
    // Config schemas, for editors: what a config file's `$schema` names.
    let guarded = guarded.route(
        "/schemas/{app}/{file}",
        get(config_schema).with_state(api.clone()),
    );
    // The MCP server is the API by other means, and as much the developer's
    // alone.
    let guarded = guarded
        .merge(crate::daemon::mcp::routes(api.clone()))
        .layer(axum::middleware::from_fn_with_state(guard.clone(), check));

    let objects = axum::Router::new()
        .route(
            &format!("{}/{{name}}", signed::PATH),
            get(download).put(upload),
        )
        // The upload's own limit is the one that applies.
        .layer(axum::extract::DefaultBodyLimit::disable())
        .with_state(api.urls.clone());

    let origins: Vec<HeaderValue> = guard
        .origins
        .iter()
        .filter_map(|origin| HeaderValue::from_str(origin).ok())
        .collect();
    // A browser asks before it sends a request a page could not send before
    // CORS existed. It is answered here, outside the guard, and the answer is
    // no for any origin but the dashboard's.
    let cors = CorsLayer::new()
        .allow_origin(AllowOrigin::list(origins))
        .allow_methods([Method::GET, Method::POST, Method::PUT])
        .allow_headers(AllowHeaders::mirror_request())
        .expose_headers([
            header::HeaderName::from_static("grpc-status"),
            header::HeaderName::from_static("grpc-message"),
            header::HeaderName::from_static("grpc-status-details-bin"),
            header::CONTENT_ENCODING,
        ]);

    guarded
        .merge(objects)
        .merge(crate::daemon::test::calls::routes())
        .layer(cors)
}

/// Lets a request through to the API if it is local.
async fn check(State(guard): State<Arc<Guard>>, request: Request, next: Next) -> Response {
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(peer)| *peer);
    match guard.refuses(peer, request.headers()) {
        None => next.run(request).await,
        // As Connect says an error, which is also something a person reads.
        Some(message) => (
            StatusCode::FORBIDDEN,
            [(header::CONTENT_TYPE, "application/json")],
            format!(r#"{{"code":"permission_denied","message":"{message}"}}"#),
        )
            .into_response(),
    }
}

/// What an object URL says: what it is for, and the signature over that.
#[derive(serde::Deserialize)]
struct Signed {
    #[serde(default)]
    app: String,
    #[serde(default)]
    namespace: String,
    #[serde(default)]
    bucket: String,
    #[serde(default)]
    key: String,
    #[serde(default)]
    expires: u64,
    /// "1" to serve the object as a file to save.
    #[serde(default)]
    download: String,
    #[serde(default)]
    signature: String,
}

impl Signed {
    /// The grant the URL claims, if its signature says the daemon made it.
    fn redeem(self, urls: &ObjectUrls, write: bool) -> Option<Grant> {
        let grant = Grant {
            write,
            app_key: self.app,
            namespace: self.namespace,
            bucket: self.bucket,
            key: self.key,
            attachment: self.download == "1",
            expires: self.expires,
        };
        urls.redeem(&grant, &self.signature).then_some(grant)
    }
}

async fn download(State(urls): State<Arc<ObjectUrls>>, Query(signed): Query<Signed>) -> Response {
    let Some(grant) = signed.redeem(&urls, false) else {
        return no_such_url();
    };
    let store = FileStore::new(grant.store_dir());
    let (bucket, key) = (&grant.bucket, &grant.key);
    let (object, body) = match store.get(&BaseUrl::none(), bucket, key, None).await {
        Ok(Some(read)) => read,
        Ok(None) => return (StatusCode::NOT_FOUND, "object not found").into_response(),
        Err(err) => return failed(crate::daemon::objects_status("read object", err)),
    };
    let len = body.len();
    if len > MAX_TRANSFER_BYTES {
        return (StatusCode::PAYLOAD_TOO_LARGE, objects::too_large(len)).into_response();
    }
    // Sent as it is read from the store.
    let body = match body.into_stream(0, len) {
        Ok(stream) => Body::from_stream(stream),
        Err(err) => {
            return failed(crate::daemon::objects_status(
                "read object",
                encore_infra_emu::gcs::Error::Io(err),
            ));
        }
    };
    let content_type = match object.content_type.as_str() {
        "" => "application/octet-stream",
        content_type => content_type,
    };
    let disposition = if grant.attachment {
        "attachment"
    } else {
        "inline"
    };
    let mut response = Response::builder()
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, len)
        // What is stored is what an app was given: it is not to be read as
        // anything else than it says it is.
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        // And it is served from the dashboard's origin, which the API lets
        // in: a stored HTML or SVG file must not run a script there.
        .header(header::CONTENT_SECURITY_POLICY, "sandbox")
        .header(
            header::CONTENT_DISPOSITION,
            content_disposition(disposition, signed::file_name(key)),
        );
    if !object.etag.is_empty() {
        response = response.header(header::ETAG, format!("\"{}\"", object.etag));
    }
    if let Ok(updated) = chrono::DateTime::parse_from_rfc3339(&object.updated) {
        let updated = updated.with_timezone(&chrono::Utc);
        response = response.header(
            header::LAST_MODIFIED,
            updated.format("%a, %d %b %Y %H:%M:%S GMT").to_string(),
        );
    }
    response
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

async fn upload(
    State(urls): State<Arc<ObjectUrls>>,
    Query(signed): Query<Signed>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let Some(grant) = signed.redeem(&urls, true) else {
        return no_such_url();
    };
    // Turned away on the length it says, before any of it is read; the limit
    // kept as it is read is for a body that does not say, or says less than
    // it is.
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    if declared.is_some_and(|length| length > MAX_TRANSFER_BYTES) {
        return too_large();
    }
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let store = FileStore::new(grant.store_dir());
    // Written to the store as it arrives, never held whole.
    let mut staged = match store.stage().await {
        Ok(staged) => staged,
        Err(err) => return failed(crate::daemon::objects_status("stage upload", err)),
    };
    let mut chunks = body.into_data_stream();
    while let Some(chunk) = chunks.next().await {
        let Ok(chunk) = chunk else {
            return (StatusCode::BAD_REQUEST, "upload was interrupted").into_response();
        };
        if staged.len() + chunk.len() as u64 > MAX_TRANSFER_BYTES {
            return too_large();
        }
        if let Err(err) = staged.write(chunk).await {
            return failed(crate::daemon::objects_status(
                "write upload",
                encore_infra_emu::gcs::Error::Io(err),
            ));
        }
    }
    match objects::put(&store, &grant.bucket, &grant.key, staged, content_type).await {
        Ok(attrs) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            serde_json::to_string(&attrs).unwrap_or_else(|_| "{}".to_string()),
        )
            .into_response(),
        Err(status) => failed(status),
    }
}

fn too_large() -> Response {
    (
        StatusCode::PAYLOAD_TOO_LARGE,
        format!("upload exceeds the maximum size of {MAX_TRANSFER_BYTES} bytes"),
    )
        .into_response()
}

/// A `Content-Disposition` naming `file_name`: quoted when it is printable
/// ASCII, and otherwise as RFC 5987 says (`filename*=utf-8''…`), as Go's
/// `mime.FormatMediaType` writes it.
fn content_disposition(kind: &str, file_name: &str) -> String {
    if file_name
        .chars()
        .all(|c| c.is_ascii() && !c.is_ascii_control())
    {
        let quoted = file_name.replace('\\', r"\\").replace('"', "\\\"");
        return format!("{kind}; filename=\"{quoted}\"");
    }
    let mut encoded = String::new();
    for byte in file_name.bytes() {
        if byte.is_ascii_alphanumeric() || b"!#$&+-.^_`|~".contains(&byte) {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    format!("{kind}; filename*=utf-8''{encoded}")
}

fn no_such_url() -> Response {
    (
        StatusCode::NOT_FOUND,
        "object URL is invalid or has expired",
    )
        .into_response()
}

fn failed(status: tonic::Status) -> Response {
    let code = match status.code() {
        tonic::Code::NotFound => StatusCode::NOT_FOUND,
        tonic::Code::InvalidArgument => StatusCode::BAD_REQUEST,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (code, status.message().to_string()).into_response()
}

/// `GET /schemas/<app-ref>/<config>.json`: the schema an editor checks one of
/// a config's files against (`<config>.value.json`: a whole value), for the
/// workspace `<app-ref>` names (`<app-id>%23<workspace>`, or the id alone for
/// the default one). Not cached, since it changes whenever the config's type
/// does.
async fn config_schema(
    State(api): State<Api>,
    axum::extract::Path((app, file)): axum::extract::Path<(String, String)>,
) -> Response {
    match api.config_schema_for_editor(&app, &file).await {
        Ok(schema) => (
            [
                (header::CONTENT_TYPE, "application/schema+json"),
                (header::CACHE_CONTROL, "no-cache"),
            ],
            serde_json::to_string_pretty(&schema).unwrap_or_default(),
        )
            .into_response(),
        Err(err) => {
            let status = match err.code {
                connectrpc::ErrorCode::NotFound => StatusCode::NOT_FOUND,
                connectrpc::ErrorCode::InvalidArgument => StatusCode::BAD_REQUEST,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            };
            let message = err.message.unwrap_or_else(|| err.code.as_str().to_string());
            (status, format!("{message}\n")).into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guard() -> Guard {
        Guard::new(
            ([127, 0, 0, 1], 9400).into(),
            &["http://localhost:3000/".to_string()],
        )
    }

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.insert(
                header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_str(value).unwrap(),
            );
        }
        headers
    }

    /// A connection from this machine.
    const LOCAL: Option<SocketAddr> = Some(SocketAddr::new(
        std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        52000,
    ));

    #[test]
    fn a_local_request_is_let_through() {
        let guard = guard();
        // As a tool sends it: no origin.
        assert!(
            guard
                .refuses(LOCAL, &headers(&[("host", "127.0.0.1:9400")]))
                .is_none()
        );
        // As the dashboard's page sends it.
        let from_the_dashboard = [
            ("host", "localhost:9400"),
            ("origin", "http://localhost:9400"),
        ];
        assert!(
            guard
                .refuses(LOCAL, &headers(&from_the_dashboard))
                .is_none()
        );
        // A frontend under development, from the origin that was allowed.
        let from_a_frontend = [
            ("host", "localhost:9400"),
            ("origin", "http://localhost:3000"),
        ];
        assert!(guard.refuses(LOCAL, &headers(&from_a_frontend)).is_none());
        // Over IPv6, and IPv4 as IPv6 writes it.
        let host = headers(&[("host", "[::1]:9400")]);
        for peer in ["[::1]:52000", "[::ffff:127.0.0.1]:52000"] {
            assert!(
                guard.refuses(Some(peer.parse().unwrap()), &host).is_none(),
                "{peer}"
            );
        }
    }

    #[test]
    fn a_request_from_another_page_is_refused() {
        for origin in [
            "https://evil.example",
            // Another port of this machine is another page too.
            "http://localhost:5173",
            // What a sandboxed page, or one that sends no referrer, says.
            "null",
        ] {
            let from_the_page = [("host", "localhost:9400"), ("origin", origin)];
            assert!(
                guard().refuses(LOCAL, &headers(&from_the_page)).is_some(),
                "{origin}"
            );
        }
    }

    #[test]
    fn a_request_another_page_makes_without_an_origin_is_refused() {
        // An image, a script, a link followed: a GET with no `Origin`.
        for site in ["cross-site", "same-site", "something-new"] {
            let from_the_page = [("host", "localhost:9400"), ("sec-fetch-site", site)];
            assert!(
                guard().refuses(LOCAL, &headers(&from_the_page)).is_some(),
                "{site}"
            );
        }
        // The dashboard's own GET, and an address typed into the browser.
        for site in ["same-origin", "none"] {
            let from_here = [("host", "localhost:9400"), ("sec-fetch-site", site)];
            assert!(
                guard().refuses(LOCAL, &headers(&from_here)).is_none(),
                "{site}"
            );
        }
    }

    #[test]
    fn an_allowed_origin_is_let_through_wherever_its_site_is() {
        // The origin says exactly which page asks, so it decides.
        let guard = Guard::new(
            ([127, 0, 0, 1], 9400).into(),
            &["https://dash.example".to_string()],
        );
        let allowed = [
            ("host", "localhost:9400"),
            ("origin", "https://dash.example"),
            ("sec-fetch-site", "cross-site"),
        ];
        assert!(guard.refuses(LOCAL, &headers(&allowed)).is_none());
        let other = [
            ("host", "localhost:9400"),
            ("origin", "https://evil.example"),
            ("sec-fetch-site", "cross-site"),
        ];
        assert!(guard.refuses(LOCAL, &headers(&other)).is_some());
    }

    #[test]
    fn a_request_addressed_to_another_name_is_refused() {
        // A name made to resolve to 127.0.0.1: the browser thinks it is
        // talking to that site, and says so.
        let rebound = headers(&[("host", "evil.example:9400")]);
        assert!(guard().refuses(LOCAL, &rebound).is_some());
        assert!(guard().refuses(LOCAL, &headers(&[])).is_some());
    }

    #[test]
    fn a_request_from_another_machine_is_refused_whatever_it_says() {
        // It can say `localhost`; it cannot come from there.
        let says_local = headers(&[("host", "localhost:9400")]);
        for peer in ["192.168.1.20:52000", "[fe80::1]:52000", "10.0.0.2:52000"] {
            let peer = Some(peer.parse().unwrap());
            assert!(guard().refuses(peer, &says_local).is_some());
        }
        // Nor is a request whose server did not say where it came from.
        assert!(guard().refuses(None, &says_local).is_some());
    }

    #[test]
    fn this_machine_has_three_names() {
        for host in [
            "localhost",
            "localhost:9400",
            "127.0.0.1:9400",
            "[::1]:9400",
            "[::1]",
        ] {
            assert!(names_this_machine(host), "{host}");
        }
        for host in [
            "example.com",
            "localhost.evil.example:9400",
            "127.0.0.1.nip.io",
            "",
        ] {
            assert!(!names_this_machine(host), "{host}");
        }
    }
}
