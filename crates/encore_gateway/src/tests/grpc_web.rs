//! gRPC-Web calls of a gRPC API through a local gateway (ADR 0011): a gRPC
//! server speaking only gRPC behind it, over HTTP/2, and gRPC-Web clients in
//! front, over HTTP/1.1 as a browser's `fetch` may be, and over HTTP/2.

use std::sync::Mutex;

use super::*;
use crate::middleware::testing::{Scripted, add, queue};
use crate::middleware::{Hooks, MiddlewareSpec};

const PATH: &str = "/greet.v1.Greeter/Greet";

/// What the gRPC server was sent.
#[derive(Debug, Clone)]
struct Call {
    headers: http::HeaderMap,
    body: Vec<u8>,
}

fn framed(flag: u8, message: &[u8]) -> Vec<u8> {
    let mut out = vec![flag];
    out.extend_from_slice(&(message.len() as u32).to_be_bytes());
    out.extend_from_slice(message);
    out
}

/// A gRPC server over cleartext HTTP/2 that answers as its request's
/// `x-case` says, recording what it was sent.
async fn spawn_grpc(calls: Arc<Mutex<Vec<Call>>>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let calls = calls.clone();
            tokio::spawn(async move {
                let Ok(mut conn) = h2::server::handshake(socket).await else {
                    return;
                };
                while let Some(Ok((req, respond))) = conn.accept().await {
                    tokio::spawn(answer(req, respond, calls.clone()));
                }
            });
        }
    });
    addr
}

async fn answer(
    req: http::Request<h2::RecvStream>,
    mut respond: h2::server::SendResponse<Bytes>,
    calls: Arc<Mutex<Vec<Call>>>,
) {
    let (parts, mut body) = req.into_parts();
    let mut bytes = Vec::new();
    while let Some(chunk) = body.data().await {
        let chunk = chunk.unwrap();
        let _ = body.flow_control().release_capacity(chunk.len());
        bytes.extend_from_slice(&chunk);
    }
    let case = parts
        .headers
        .get("x-case")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    calls.lock().unwrap().push(Call {
        headers: parts.headers,
        body: bytes,
    });
    let head = |extra: &[(&'static str, &'static str)]| {
        let mut resp = http::Response::builder()
            .status(200)
            .header("content-type", "application/grpc");
        for (name, value) in extra {
            resp = resp.header(*name, *value);
        }
        resp.body(()).unwrap()
    };
    let trailers = |pairs: &[(&'static str, &'static str)]| {
        let mut map = http::HeaderMap::new();
        for (name, value) in pairs {
            map.append(*name, http::HeaderValue::from_static(value));
        }
        map
    };
    match case.as_str() {
        "ok" => {
            let mut send = respond
                .send_response(head(&[("x-leading", "1")]), false)
                .unwrap();
            send.send_data(Bytes::from(framed(0, b"hello")), false)
                .unwrap();
            send.send_trailers(trailers(&[("grpc-status", "0")]))
                .unwrap();
        }
        "not-found" => {
            respond
                .send_response(
                    head(&[
                        ("grpc-status", "5"),
                        ("grpc-message", "no%20such%20greeting"),
                    ]),
                    true,
                )
                .unwrap();
        }
        "late-error" => {
            let mut send = respond.send_response(head(&[]), false).unwrap();
            send.send_trailers(trailers(&[("grpc-status", "13")]))
                .unwrap();
        }
        "stream" => {
            let mut send = respond.send_response(head(&[]), false).unwrap();
            send.send_data(Bytes::from(framed(0, b"hi")), false)
                .unwrap();
            send.send_data(Bytes::from(framed(0, b"there")), false)
                .unwrap();
            send.send_trailers(trailers(&[
                ("grpc-status", "14"),
                ("grpc-message", "draining"),
                ("x-trailing", "t"),
            ]))
            .unwrap();
        }
        other => panic!("no case {other:?}"),
    }
}

/// A gateway exposing [`PATH`], allowing one origin, with the Middleware
/// `specs`, in front of `upstream`.
async fn start(
    upstream: SocketAddr,
    specs: Vec<MiddlewareSpec>,
) -> (SocketAddr, watch::Sender<bool>) {
    let cors = pb::gateway::Cors {
        allowed_origins_without_credentials: Some(pb::gateway::CorsAllowedOrigins {
            allowed_origins: vec!["https://app.example.com".to_string()],
        }),
        ..Default::default()
    };
    let routes = [Route {
        path: PATH.to_string(),
        methods: vec!["POST".to_string()],
        service: "greeter".to_string(),
        service_path: String::new(),
    }];
    let (gateway, conflicts) = Gateway::new(
        "api",
        Some(&cors),
        MetaHeaders::none(),
        &routes,
        Upstream {
            addr: upstream,
            host: Some("127.0.0.1".to_string()),
            tls: false,
        },
    )
    .unwrap();
    assert!(conflicts.is_empty());
    let (gateway, warnings) = gateway.with_middleware(specs, queue()).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = watch::channel(false);
    tokio::spawn(gateway.serve_listener(listener, rx));
    assert!(wait_until_listening(addr, Duration::from_secs(5)).await);
    (addr, tx)
}

/// A response's status, lower-cased head, and body, its chunked encoding
/// undone.
struct Response {
    status: u16,
    head: String,
    body: Vec<u8>,
}

/// Sends `head` and `body` over HTTP/1.1 and reads the response to its end.
async fn call(addr: SocketAddr, head: &str, body: &[u8]) -> Response {
    let mut conn = TcpStream::connect(addr).await.unwrap();
    conn.write_all(head.as_bytes()).await.unwrap();
    conn.write_all(body).await.unwrap();
    let mut raw = Vec::new();
    conn.read_to_end(&mut raw).await.unwrap();
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("a response head");
    let head = String::from_utf8_lossy(&raw[..split]).to_lowercase();
    let mut body = raw[split + 4..].to_vec();
    if head.contains("transfer-encoding: chunked") {
        body = dechunk(&body);
    }
    let status = head[9..12].parse().unwrap();
    Response { status, head, body }
}

fn dechunk(mut raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let line = raw
            .windows(2)
            .position(|w| w == b"\r\n")
            .expect("a chunk size");
        let size =
            usize::from_str_radix(std::str::from_utf8(&raw[..line]).unwrap().trim(), 16).unwrap();
        raw = &raw[line + 2..];
        if size == 0 {
            return out;
        }
        out.extend_from_slice(&raw[..size]);
        raw = &raw[size + 2..];
    }
}

/// A gRPC-Web call's head, as connect-web's gRPC-Web transport sends one.
fn head(case: &str, length: usize) -> String {
    format!(
        "POST {PATH} HTTP/1.1\r\nHost: localhost\r\nconnection: close\r\n\
         origin: https://app.example.com\r\ncontent-type: application/grpc-web+proto\r\n\
         x-grpc-web: 1\r\ngrpc-timeout: 1500m\r\nx-case: {case}\r\n\
         content-length: {length}\r\n\r\n"
    )
}

/// gRPC-Web's frame of the trailers `lines`, each `name:value\r\n`.
fn trailer_frame(lines: &str) -> Vec<u8> {
    framed(0x80, lines.as_bytes())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_is_sent_as_grpc_and_answered_as_grpc_web() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (addr, shutdown) = start(spawn_grpc(calls.clone()).await, vec![]).await;

    let request = framed(0, b"hi");
    let resp = call(addr, &head("ok", request.len()), &request).await;
    assert_eq!(resp.status, 200, "{}", resp.head);
    assert!(
        resp.head.contains("content-type: application/grpc-web"),
        "{}",
        resp.head
    );
    assert!(resp.head.contains("x-leading: 1"), "{}", resp.head);
    assert!(
        resp.head
            .contains("access-control-allow-origin: https://app.example.com"),
        "{}",
        resp.head
    );
    let mut want = framed(0, b"hello");
    want.extend(trailer_frame("grpc-status:0\r\n"));
    assert_eq!(resp.body, want);

    let sent = calls.lock().unwrap()[0].clone();
    assert_eq!(sent.headers["content-type"], "application/grpc+proto");
    assert_eq!(sent.headers["te"], "trailers");
    assert_eq!(sent.headers["grpc-timeout"], "1500m");
    assert_eq!(sent.body, request);

    let _ = shutdown.send(true);
}

/// A message of default values is empty, and still framed: it needs nothing
/// of the gateway.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_message_reaches_the_server() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (addr, shutdown) = start(spawn_grpc(calls.clone()).await, vec![]).await;

    let request = framed(0, b"");
    let resp = call(addr, &head("ok", request.len()), &request).await;
    assert_eq!(resp.status, 200, "{}", resp.head);
    assert_eq!(calls.lock().unwrap()[0].body, request);

    let _ = shutdown.send(true);
}

/// An error in trailers alone stays in the headers, where gRPC-Web reads it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_error_in_trailers_alone_is_answered_in_headers() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (addr, shutdown) = start(spawn_grpc(calls.clone()).await, vec![]).await;

    let request = framed(0, b"hi");
    let resp = call(addr, &head("not-found", request.len()), &request).await;
    assert_eq!(resp.status, 200, "{}", resp.head);
    assert!(
        resp.head.contains("content-type: application/grpc-web"),
        "{}",
        resp.head
    );
    assert!(resp.head.contains("grpc-status: 5"), "{}", resp.head);
    assert!(
        resp.head.contains("grpc-message: no%20such%20greeting"),
        "{}",
        resp.head
    );
    assert!(
        resp.head
            .contains("access-control-allow-origin: https://app.example.com"),
        "{}",
        resp.head
    );
    assert!(resp.body.is_empty(), "{:?}", resp.body);

    let _ = shutdown.send(true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_error_after_headers_ends_the_body() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (addr, shutdown) = start(spawn_grpc(calls.clone()).await, vec![]).await;

    let request = framed(0, b"hi");
    let resp = call(addr, &head("late-error", request.len()), &request).await;
    assert_eq!(resp.status, 200, "{}", resp.head);
    assert_eq!(resp.body, trailer_frame("grpc-status:13\r\n"));

    let _ = shutdown.send(true);
}

/// Over HTTP/2 too, the trailers are the body's end, not trailers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn over_http2_a_streams_trailers_end_its_body() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (addr, shutdown) = start(spawn_grpc(calls.clone()).await, vec![]).await;

    let (status, headers, body, trailers) =
        h2_call(addr, "application/grpc-web+proto", "stream").await;
    assert_eq!(status, 200);
    assert_eq!(headers["content-type"], "application/grpc-web");
    let mut want = framed(0, b"hi");
    want.extend(framed(0, b"there"));
    want.extend(trailer_frame(
        "grpc-status:14\r\ngrpc-message:draining\r\nx-trailing:t\r\n",
    ));
    assert_eq!(body, want);
    assert!(
        trailers
            .as_ref()
            .is_none_or(|t| t.get("grpc-status").is_none()),
        "{trailers:?}"
    );

    let _ = shutdown.send(true);
}

/// A gRPC client's call is not the bridge's: it passes as it did.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_grpc_call_passes_as_it_is() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (addr, shutdown) = start(spawn_grpc(calls.clone()).await, vec![]).await;

    let (status, headers, body, trailers) = h2_call(addr, "application/grpc", "ok").await;
    assert_eq!(status, 200);
    assert_eq!(headers["content-type"], "application/grpc");
    assert_eq!(body, framed(0, b"hello"));
    assert_eq!(trailers.unwrap()["grpc-status"], "0");
    assert_eq!(
        calls.lock().unwrap()[0]
            .headers
            .get("te")
            .map(|v| v.to_str().unwrap()),
        Some("trailers")
    );

    let _ = shutdown.send(true);
}

/// The Middleware sees a gRPC call, and its edits reach both ways.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn middleware_sees_a_grpc_call() {
    let log = Default::default();
    let mw = Arc::new(
        Scripted::new("mw", &log)
            .continuing(crate::middleware::Continue {
                header_edits: vec![add("x-user-id", "42")],
                context: vec![],
                attributes: vec![],
                skip: Hooks::NONE,
            })
            .editing_responses(vec![add("x-seen", "mw")]),
    );
    let calls = Arc::new(Mutex::new(Vec::new()));
    let (addr, shutdown) = start(
        spawn_grpc(calls.clone()).await,
        vec![mw.spec(
            Hooks::REQUEST | Hooks::RESPONSE,
            r#"{"headers": ["content-type"]}"#,
        )],
    )
    .await;

    let request = framed(0, b"hi");
    let resp = call(addr, &head("ok", request.len()), &request).await;
    assert_eq!(resp.status, 200, "{}", resp.head);
    assert!(resp.head.contains("x-seen: mw"), "{}", resp.head);
    assert!(
        resp.head.contains("content-type: application/grpc-web"),
        "{}",
        resp.head
    );
    assert_eq!(
        mw.seen.lock().unwrap()[0].headers,
        [(
            "content-type".to_string(),
            "application/grpc+proto".to_string()
        )]
    );
    assert_eq!(calls.lock().unwrap()[0].headers["x-user-id"], "42");

    let _ = shutdown.send(true);
}

/// Calls [`PATH`] over cleartext HTTP/2 as `content_type`, sending one
/// message, returning the response's status, headers, body and trailers.
async fn h2_call(
    addr: SocketAddr,
    content_type: &str,
    case: &str,
) -> (u16, http::HeaderMap, Vec<u8>, Option<http::HeaderMap>) {
    let socket = TcpStream::connect(addr).await.unwrap();
    let (client, conn) = h2::client::handshake(socket).await.unwrap();
    tokio::spawn(conn);
    let mut client = client.ready().await.unwrap();
    let req = http::Request::builder()
        .method("POST")
        .uri(format!("http://localhost{PATH}"))
        .header("content-type", content_type)
        .header("te", "trailers")
        .header("x-case", case)
        .body(())
        .unwrap();
    let (resp, mut send) = client.send_request(req, false).unwrap();
    send.send_data(Bytes::from(framed(0, b"hi")), true).unwrap();
    let resp = resp.await.unwrap();
    let (parts, mut body) = resp.into_parts();
    let mut bytes = Vec::new();
    while let Some(chunk) = body.data().await {
        let chunk = chunk.unwrap();
        let _ = body.flow_control().release_capacity(chunk.len());
        bytes.extend_from_slice(&chunk);
    }
    let trailers = body.trailers().await.unwrap();
    (parts.status.as_u16(), parts.headers, bytes, trailers)
}
