//! The HTTP proxy a test's browser makes every request through.
//!
//! A frontend says itself where its API is, which is where `encore run` has
//! it, such as `http://localhost:4000`. A test session's listeners are on
//! other ports. So the browser is started with this proxy, which sends what
//! is addressed to one of the app's usual addresses to where the test
//! session has it instead ([`Route`]): the page's origin and its API's are
//! then those of development, with its CORS and its cookies. To such a
//! request it adds the headers that make it the test's, which a page could
//! not add itself without the browser asking the server first, and records
//! it as a span that what the app did for it continues.
//!
//! A WebSocket is tunnelled (`CONNECT`), and is plain HTTP inside until it
//! is upgraded: one to a route gets the headers too. What is addressed
//! elsewhere is passed on as it is.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;

use bytes::Bytes;
use http::header::{HeaderName, HeaderValue};
use http::{Method, Request, Response, StatusCode, Uri};
use http_body_util::{BodyExt, Full, combinators::BoxBody};
use hyper::body::Incoming;
use hyper_util::client::legacy::{Client, connect::HttpConnector};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

use crate::timeline::{Timeline, hex_id};

/// One of the app's addresses: the port a browser is told, on this machine,
/// and where the test session listens for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    /// What it is: a gateway's name, a frontend's, or `proxy` for the
    /// session's service proxy.
    pub name: String,
    /// The port a page addresses it by, on `localhost` or a loopback address.
    pub port: u16,
    /// Where the test session has it.
    pub to: SocketAddr,
    /// Whether it serves the app's API, every request to which is recorded.
    /// Of what a frontend serves, only pages and what they fetch are: not
    /// each script and image.
    pub api: bool,
}

/// What the proxy adds to a request to a [`Route`].
#[derive(Debug, Clone, Default)]
pub struct Tagging {
    /// Added as they are, unless the request has one of that name.
    pub headers: Vec<(String, String)>,
    /// The trace the requests' spans are in: 32 hex digits. With it a
    /// request that has no `traceparent` is given one, of its own span.
    pub trace_id: Option<String>,
}

type Body = BoxBody<Bytes, hyper::Error>;

struct Shared {
    routes: Vec<Route>,
    tagging: Tagging,
    timeline: Arc<Timeline>,
    client: Client<HttpConnector, Incoming>,
}

/// The proxy, listening. Dropped with its [`CancellationToken`].
pub struct Proxy {
    pub addr: SocketAddr,
}

/// Whether `host` names this machine.
fn is_loopback(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host.to_ascii_lowercase().ends_with(".localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback() || ip.is_unspecified())
}

impl Shared {
    fn route(&self, host: &str, port: u16) -> Option<&Route> {
        if !is_loopback(host) {
            return None;
        }
        self.routes.iter().find(|route| route.port == port)
    }
}

impl Proxy {
    /// Starts the proxy on a port of its own, until `cancel`.
    pub async fn start(
        routes: Vec<Route>,
        tagging: Tagging,
        timeline: Arc<Timeline>,
        cancel: CancellationToken,
    ) -> std::io::Result<Proxy> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let addr = listener.local_addr()?;
        let shared = Arc::new(Shared {
            routes,
            tagging,
            timeline,
            client: Client::builder(TokioExecutor::new()).build_http(),
        });
        tokio::spawn(async move {
            loop {
                let stream = tokio::select! {
                    _ = cancel.cancelled() => return,
                    accepted = listener.accept() => match accepted {
                        Ok((stream, _)) => stream,
                        Err(_) => continue,
                    },
                };
                let shared = shared.clone();
                let cancel = cancel.clone();
                tokio::spawn(async move {
                    let service = hyper::service::service_fn(move |request| {
                        let shared = shared.clone();
                        async move { Ok::<_, Infallible>(serve(shared, request).await) }
                    });
                    let conn = hyper::server::conn::http1::Builder::new()
                        .preserve_header_case(true)
                        .title_case_headers(true)
                        .serve_connection(TokioIo::new(stream), service)
                        .with_upgrades();
                    tokio::select! {
                        _ = cancel.cancelled() => {}
                        _ = conn => {}
                    }
                });
            }
        });
        Ok(Proxy { addr })
    }
}

fn text(status: StatusCode, body: String) -> Response<Body> {
    let mut response = Response::new(Full::new(Bytes::from(body)).map_err(|e| match e {}).boxed());
    *response.status_mut() = status;
    response.headers_mut().insert(
        http::header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

/// The headers that are a connection's own, not the request's to pass on.
const HOP_BY_HOP: &[&str] = &[
    "proxy-connection",
    "proxy-authorization",
    "proxy-authenticate",
    "keep-alive",
    "te",
    "trailer",
];

async fn serve(shared: Arc<Shared>, request: Request<Incoming>) -> Response<Body> {
    if request.method() == Method::CONNECT {
        return tunnel(shared, request);
    }
    forward(shared, request).await
}

/// Whether a request for what a frontend serves is one to record: a page, or
/// what a page fetched, by what the browser says it is for.
fn worth_recording(request: &Request<Incoming>) -> bool {
    if request.method() != Method::GET {
        return true;
    }
    match request
        .headers()
        .get("sec-fetch-dest")
        .and_then(|dest| dest.to_str().ok())
    {
        Some(dest) => matches!(dest, "document" | "empty" | "iframe"),
        None => false,
    }
}

async fn forward(shared: Arc<Shared>, mut request: Request<Incoming>) -> Response<Body> {
    let uri = request.uri().clone();
    let (Some(host), Some("http")) = (uri.host(), uri.scheme_str()) else {
        return text(
            StatusCode::BAD_REQUEST,
            "this is the proxy of a test's browser: it takes requests for http:// URLs".into(),
        );
    };
    let port = uri.port_u16().unwrap_or(80);
    let route = shared.route(host, port).cloned();
    let record = match &route {
        Some(route) => route.api || worth_recording(&request),
        None => worth_recording(&request),
    };
    let (span, parent, start) = shared.timeline.begin_request();
    let recorded = recorded_url(&uri.to_string());
    let name = format!("{} {recorded}", request.method());
    let mut attributes = vec![
        (
            "http.request.method".to_string(),
            request.method().to_string(),
        ),
        ("url.full".to_string(), recorded),
    ];

    let authority = match &route {
        Some(route) => {
            attributes.push(("encore.browser.route".to_string(), route.name.clone()));
            route.to.to_string()
        }
        None => match uri.authority() {
            Some(authority) => authority.to_string(),
            None => host.to_string(),
        },
    };
    let path = uri.path_and_query().map(|p| p.as_str()).unwrap_or("/");
    let upstream: Uri = match format!("http://{authority}{path}").parse() {
        Ok(uri) => uri,
        Err(err) => return text(StatusCode::BAD_REQUEST, format!("bad URL: {err}")),
    };
    *request.uri_mut() = upstream;
    for name in HOP_BY_HOP {
        request.headers_mut().remove(*name);
    }
    if route.is_some() {
        tag(
            &shared.tagging,
            request.headers_mut(),
            record.then_some(&span),
        );
    }

    let answer = shared.client.request(request).await;
    let (response, error) = match answer {
        Ok(response) => {
            let status = response.status();
            attributes.push((
                "http.response.status_code".to_string(),
                status.as_u16().to_string(),
            ));
            let error = status
                .is_server_error()
                .then(|| format!("answered {}", status.as_u16()));
            (response.map(|body| body.boxed()), error)
        }
        Err(err) => {
            let why = match &route {
                Some(route) => format!(
                    "could not reach {} in the test session at {}: {err}",
                    route.name, route.to
                ),
                None => format!("could not reach {authority}: {err}"),
            };
            (text(StatusCode::BAD_GATEWAY, why.clone()), Some(why))
        }
    };
    if record {
        shared
            .timeline
            .end_request(span, parent, start, name, error, attributes);
    }
    response
}

/// The query parameters whose values a recorded URL does not keep, by
/// their exact names: those that sign a URL, as HTTP semantic conventions
/// list them for `url.full`, and as a gateway's own span of the request
/// leaves them out.
const REDACTED_QUERY_PARAMS: &[&str] = &["AWSAccessKeyId", "Signature", "sig", "X-Goog-Signature"];

/// What in a query parameter's name says its value is a credential,
/// wherever in the name it is: `access_token`, `clientSecret`.
const CREDENTIAL_PARTS: &[&str] = &[
    "token",
    "secret",
    "password",
    "passwd",
    "credential",
    "signature",
    "apikey",
    "jwt",
    "session",
];

/// The words of a query parameter's name that say the same when they are
/// a word of it: `code`, `api_key`, `authCode`. Not as part of another
/// word: an `author` is no `auth`, a `keyword` no `key`.
const CREDENTIAL_WORDS: &[&str] = &[
    "code",
    "key",
    "sig",
    "pwd",
    "pass",
    "otp",
    "pin",
    "auth",
    "sid",
    "assertion",
];

/// A query parameter's name as the server that takes it reads it: with
/// each percent-escape the byte it stands for, and `+` a space. An escape
/// that is none is left as written.
fn decoded(name: &str) -> String {
    let bytes = name.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let escaped = match bytes[at] {
            b'%' => name
                .get(at + 1..at + 3)
                .and_then(|hex| u8::from_str_radix(hex, 16).ok()),
            _ => None,
        };
        match (escaped, bytes[at]) {
            (Some(byte), _) => {
                out.push(byte);
                at += 3;
            }
            (None, b'+') => {
                out.push(b' ');
                at += 1;
            }
            (None, byte) => {
                out.push(byte);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Whether the query parameter `name` says its value is a credential: an
/// OAuth code, a token, a password, a key. Told by the name alone, which
/// is all a proxy knows of it, and by the name as it is once decoded: a
/// name written with escapes is the same name to the server.
fn names_a_credential(name: &str) -> bool {
    let name = decoded(name);
    let name = name.as_str();
    if REDACTED_QUERY_PARAMS.contains(&name) {
        return true;
    }
    // The name's words: apart at anything that is no letter or digit, and
    // where a capital follows a small letter.
    let mut words: Vec<String> = vec![String::new()];
    let mut small = false;
    for c in name.chars() {
        if !c.is_ascii_alphanumeric() {
            words.push(String::new());
            small = false;
            continue;
        }
        if c.is_ascii_uppercase() && small {
            words.push(String::new());
        }
        small = c.is_ascii_lowercase();
        if let Some(word) = words.last_mut() {
            word.push(c.to_ascii_lowercase());
        }
    }
    let whole: String = words.concat();
    CREDENTIAL_PARTS.iter().any(|part| whole.contains(part))
        || words
            .iter()
            .any(|word| CREDENTIAL_WORDS.contains(&word.as_str()))
}

/// `pairs`, a query's `name=value` pairs, with the value of each whose
/// name says it is a credential `REDACTED` ([`names_a_credential`]).
fn redacted_pairs(pairs: &str) -> String {
    pairs
        .split('&')
        .map(|pair| match pair.split_once('=') {
            Some((name, _)) if names_a_credential(name) => format!("{name}=REDACTED"),
            _ => pair.to_string(),
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// `url` as a request's span records it: with the value of each query
/// parameter whose name says it is a credential `REDACTED`
/// ([`names_a_credential`]), and no credentials before its host. The rest
/// of its query is kept: it is what tells one request of a test from
/// another, and the app's own spans of the request have it.
///
/// Its fragment is read the same way: a sign-in that answers in the
/// fragment puts its token there as a pair (`#access_token=…`), and an
/// app that routes by fragment has a query inside it (`#/callback?code=…`).
pub(crate) fn recorded_url(url: &str) -> String {
    let (rest, fragment) = match url.split_once('#') {
        Some((rest, fragment)) => (rest, Some(fragment)),
        None => (url, None),
    };
    let (before, query) = match rest.split_once('?') {
        Some((before, query)) => (before, Some(query)),
        None => (rest, None),
    };
    let mut out = before.to_string();
    // `http://user:secret@host/`: what is before the `@` of the authority.
    if let Some(scheme) = out.find("://") {
        let authority = scheme + 3;
        let end = out[authority..]
            .find('/')
            .map_or(out.len(), |at| authority + at);
        if let Some(at) = out[authority..end].rfind('@') {
            out.replace_range(authority..=authority + at, "");
        }
    }
    if let Some(query) = query {
        out.push('?');
        out.push_str(&redacted_pairs(query));
    }
    if let Some(fragment) = fragment {
        out.push('#');
        match fragment.split_once('?') {
            Some((route, query)) => {
                out.push_str(route);
                out.push('?');
                out.push_str(&redacted_pairs(query));
            }
            None => out.push_str(&redacted_pairs(fragment)),
        }
    }
    out
}

/// Adds what makes a request the test's to `headers`. `span` is the span
/// recorded for the request, which what answers it continues.
///
/// Which test a request is for is the session's to say, not the page's: a
/// header of that name the page sent is replaced, so that no page puts its
/// request among another test's.
fn tag(tagging: &Tagging, headers: &mut http::HeaderMap, span: Option<&[u8; 8]>) {
    for (name, value) in &tagging.headers {
        let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) else {
            continue;
        };
        if name == "traceparent" || name == "tracestate" {
            continue;
        }
        headers.insert(name, value);
    }
    if let (Some(trace_id), Some(span)) = (&tagging.trace_id, span) {
        // A page that traces its own requests has said what continues it.
        if !headers.contains_key("traceparent") {
            let value = format!("00-{trace_id}-{}-01", hex_id(span));
            if let Ok(value) = HeaderValue::from_str(&value) {
                headers.insert("traceparent", value);
            }
        }
    }
}

/// The most of a tunnelled request's head that is read to add headers to it.
const MAX_HEAD: usize = 64 * 1024;

fn tunnel(shared: Arc<Shared>, request: Request<Incoming>) -> Response<Body> {
    let Some(authority) = request.uri().authority().cloned() else {
        return text(StatusCode::BAD_REQUEST, "CONNECT needs host:port".into());
    };
    let route = shared
        .route(authority.host(), authority.port_u16().unwrap_or(443))
        .cloned();
    tokio::spawn(async move {
        let Ok(upgraded) = hyper::upgrade::on(request).await else {
            return;
        };
        let mut browser = TokioIo::new(upgraded);
        let target = match &route {
            Some(route) => route.to.to_string(),
            None => authority.to_string(),
        };
        let Ok(mut upstream) = TcpStream::connect(&target).await else {
            return;
        };
        if route.is_some() {
            // What a browser tunnels to an http:// address is a WebSocket's
            // handshake: a request, which the test's headers are added to.
            let mut head = Vec::new();
            let mut buf = [0u8; 4096];
            let end = loop {
                if let Some(end) = find(&head, b"\r\n\r\n") {
                    break Some(end);
                }
                if head.len() > MAX_HEAD {
                    break None;
                }
                match browser.read(&mut buf).await {
                    Ok(0) | Err(_) => break None,
                    Ok(n) => head.extend_from_slice(&buf[..n]),
                }
            };
            let sent = match end {
                Some(end) => {
                    let mut out = tagged_head(&shared.tagging, &head[..end]);
                    out.extend_from_slice(&head[end..]);
                    upstream.write_all(&out).await
                }
                None => upstream.write_all(&head).await,
            };
            if sent.is_err() {
                return;
            }
        }
        let _ = tokio::io::copy_bidirectional(&mut browser, &mut upstream).await;
    });
    Response::new(Full::new(Bytes::new()).map_err(|e| match e {}).boxed())
}

/// `head`, a request's line and its headers without the blank line that
/// ends them, with what makes the request the test's: as [`tag`] does it
/// for a request that is no tunnel's, a header of the page's own by one of
/// those names is left out for the session's.
fn tagged_head(tagging: &Tagging, head: &[u8]) -> Vec<u8> {
    let own: Vec<(String, &str)> = tagging
        .headers
        .iter()
        .map(|(name, value)| (name.to_ascii_lowercase(), value.as_str()))
        .filter(|(name, _)| name != "traceparent" && name != "tracestate")
        .collect();
    let mut out = Vec::with_capacity(head.len() + 128);
    for (i, line) in head.split(|byte| *byte == b'\n').enumerate() {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let name = line.iter().position(|byte| *byte == b':').map(|colon| {
            String::from_utf8_lossy(&line[..colon])
                .trim()
                .to_ascii_lowercase()
        });
        // The first line is the request's own.
        let replaced = i > 0 && name.is_some_and(|name| own.iter().any(|(own, _)| *own == name));
        if replaced {
            continue;
        }
        if i > 0 {
            out.extend_from_slice(b"\r\n");
        }
        out.extend_from_slice(line);
    }
    for (name, value) in own {
        out.extend_from_slice(format!("\r\n{name}: {value}").as_bytes());
    }
    out
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_machine_s_names() {
        for host in [
            "localhost",
            "LOCALHOST",
            "127.0.0.1",
            "[::1]",
            "app.localhost",
            "0.0.0.0",
        ] {
            assert!(is_loopback(host), "{host}");
        }
        for host in ["example.com", "10.0.0.1", "localhost.example.com"] {
            assert!(!is_loopback(host), "{host}");
        }
    }

    #[test]
    fn a_recorded_url_keeps_no_signature_and_no_credentials() {
        assert_eq!(
            recorded_url("http://localhost:4000/orders?sku=tee&qty=2"),
            "http://localhost:4000/orders?sku=tee&qty=2"
        );
        assert_eq!(
            recorded_url("http://files.example/receipt.pdf?X-Goog-Signature=abc123&expires=9"),
            "http://files.example/receipt.pdf?X-Goog-Signature=REDACTED&expires=9"
        );
        assert_eq!(
            recorded_url("http://s3.example/key?AWSAccessKeyId=AKIA&Signature=s%2Fg&sig=x#part"),
            "http://s3.example/key?AWSAccessKeyId=REDACTED&Signature=REDACTED&sig=REDACTED#part"
        );
        assert_eq!(
            recorded_url("http://ada:hunter2@localhost:4000/me?a=b@c"),
            "http://localhost:4000/me?a=b@c"
        );
        // What a name says is a credential, however the name is written.
        assert_eq!(
            recorded_url(
                "http://localhost:4000/callback?code=4%2FP7q&state=xyz&access_token=ya29&apiKey=k1&q=tee"
            ),
            "http://localhost:4000/callback?code=REDACTED&state=xyz&access_token=REDACTED&apiKey=REDACTED&q=tee"
        );
        // The name is kept as it was written, and its value is not.
        assert_eq!(
            recorded_url("http://localhost:4000/callback?auth%5Fcode=4%2FP7q&q=tee"),
            "http://localhost:4000/callback?auth%5Fcode=REDACTED&q=tee"
        );
        // A token answered in the fragment, as a sign-in's implicit flow
        // does, and a query inside a fragment an app routes by.
        assert_eq!(
            recorded_url(
                "https://idp.example/callback#access_token=ya29&token_type=bearer&state=xyz"
            ),
            "https://idp.example/callback#access_token=REDACTED&token_type=REDACTED&state=xyz"
        );
        assert_eq!(
            recorded_url("http://localhost:5173/#/callback?code=4%2FP7q&next=%2Fhome"),
            "http://localhost:5173/#/callback?code=REDACTED&next=%2Fhome"
        );
        // A fragment that names a place in the page is the page's own.
        assert_eq!(
            recorded_url("http://localhost:5173/docs?page=2#pricing"),
            "http://localhost:5173/docs?page=2#pricing"
        );
        assert_eq!(
            recorded_url("http://ada:hunter2@localhost:4000#top"),
            "http://localhost:4000#top"
        );
        // An `@` that is not the authority's is the URL's own.
        assert_eq!(
            recorded_url("http://localhost:4000/users/ada@example.com"),
            "http://localhost:4000/users/ada@example.com"
        );
    }

    #[test]
    fn a_credential_is_told_by_its_parameter_s_name() {
        for name in [
            "code",
            "auth_code",
            "authCode",
            "access_token",
            "id_token",
            "refreshToken",
            "client_secret",
            "password",
            "api_key",
            "api-key",
            "apikey",
            "key",
            "X-Amz-Signature",
            "session_id",
            "sessionId",
            "otp",
            "user[password]",
            // Written with escapes, which a server reads through.
            "auth%5Fcode",
            "api%5fkey",
            "%61ccess_token",
            "user%5Bpassword%5D",
            "client+secret",
            "X-Goog-Sign%61ture",
        ] {
            assert!(names_a_credential(name), "{name}");
        }
        for name in [
            "q",
            "sku",
            "qty",
            "page",
            "author",
            "keyword",
            "state",
            "user_id",
            "passenger",
            "zipcode",
            "encoding",
            "sort",
            "q%20text",
            "100%",
            "a%zz",
            "caf%C3%A9",
        ] {
            assert!(!names_a_credential(name), "{name}");
        }
    }

    #[test]
    fn a_request_is_tagged_once() {
        let tagging = Tagging {
            headers: vec![
                ("x-encore-meta-ctx-encore-test".into(), "abc".into()),
                ("traceparent".into(), "00-ignored".into()),
            ],
            trace_id: Some("1".repeat(32)),
        };
        let mut headers = http::HeaderMap::new();
        tag(&tagging, &mut headers, Some(&[2; 8]));
        assert_eq!(headers["x-encore-meta-ctx-encore-test"], "abc");
        assert_eq!(
            headers["traceparent"],
            format!("00-{}-0202020202020202-01", "1".repeat(32))
        );

        // A page's own trace is left to continue.
        let mut headers = http::HeaderMap::new();
        headers.insert("traceparent", HeaderValue::from_static("00-page"));
        tag(&tagging, &mut headers, Some(&[2; 8]));
        assert_eq!(headers["traceparent"], "00-page");
    }

    /// Which test a request is for is not the page's to say.
    #[test]
    fn a_page_cannot_name_another_test() {
        let tagging = Tagging {
            headers: vec![("x-encore-meta-ctx-encore-test".into(), "mine".into())],
            trace_id: None,
        };
        let mut headers = http::HeaderMap::new();
        headers.insert(
            "x-encore-meta-ctx-encore-test",
            HeaderValue::from_static("another"),
        );
        headers.append(
            "x-encore-meta-ctx-encore-test",
            HeaderValue::from_static("and-another"),
        );
        tag(&tagging, &mut headers, None);
        let said: Vec<_> = headers
            .get_all("x-encore-meta-ctx-encore-test")
            .iter()
            .collect();
        assert_eq!(said, ["mine"]);

        // In a WebSocket's handshake too, however the page cased the name.
        let head = b"GET /live HTTP/1.1\r\nHost: localhost:4000\r\n\
            X-Encore-Meta-Ctx-Encore-Test: another\r\nUpgrade: websocket";
        let tagged = String::from_utf8(tagged_head(&tagging, head)).unwrap();
        assert_eq!(
            tagged,
            "GET /live HTTP/1.1\r\nHost: localhost:4000\r\nUpgrade: websocket\r\n\
             x-encore-meta-ctx-encore-test: mine"
        );
    }
}
