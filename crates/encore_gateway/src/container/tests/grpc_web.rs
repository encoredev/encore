//! A public gRPC-Web call of a gRPC API (gateway ADR 0011): the container
//! gateway bridges it to gRPC, for the service and its Middleware, and
//! answers as gRPC-Web.

use super::*;
use crate::middleware::Hooks;
use crate::middleware::testing::{Log, Scripted, add};

const PATH: &str = "/greet.v1.Greeter/Greet";

fn framed(message: &[u8]) -> Vec<u8> {
    let mut out = vec![0];
    out.extend_from_slice(&(message.len() as u32).to_be_bytes());
    out.extend_from_slice(message);
    out
}

/// A gRPC server over cleartext HTTP/2 answering `hello`, or, for a
/// request naming `x-case: missing`, `NOT_FOUND` in trailers alone. It
/// records each request's content type and body.
async fn greeter() -> Recorder {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&seen);
    let accepting = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let log = Arc::clone(&log);
            tokio::spawn(async move {
                let mut conn = h2::server::handshake(stream).await.unwrap();
                while let Some(request) = conn.accept().await {
                    let (request, mut response) = request.unwrap();
                    let (parts, mut body) = request.into_parts();
                    let mut bytes = Vec::new();
                    while let Some(chunk) = body.data().await {
                        let chunk = chunk.unwrap();
                        let _ = body.flow_control().release_capacity(chunk.len());
                        bytes.extend_from_slice(&chunk);
                    }
                    let header = |name: &str| {
                        parts
                            .headers
                            .get(name)
                            .map_or("", |v| v.to_str().unwrap())
                            .to_string()
                    };
                    log.lock().unwrap().push(format!(
                        "{} {} te={} {:?}",
                        parts.uri.path(),
                        header("content-type"),
                        header("te"),
                        bytes
                    ));
                    let head = http::Response::builder().header("content-type", "application/grpc");
                    if header("x-case") == "missing" {
                        let head = head.header("grpc-status", "5").body(()).unwrap();
                        response.send_response(head, true).unwrap();
                        continue;
                    }
                    let mut send = response
                        .send_response(head.body(()).unwrap(), false)
                        .unwrap();
                    send.send_data(framed(b"hello").into(), false).unwrap();
                    let mut trailers = http::HeaderMap::new();
                    trailers.insert("grpc-status", http::HeaderValue::from_static("0"));
                    send.send_trailers(trailers).unwrap();
                }
            });
        }
    });
    Recorder {
        addr,
        seen,
        accepting,
    }
}

async fn setup() -> Setup {
    let mut setup = Setup::new().await;
    setup.users = greeter().await;
    setup.users_routes = vec![(
        route(PATH, "POST", "users"),
        service_route(PATH, "POST", "greet.v1.Greeter.Greet"),
    )];
    setup
}

/// A gRPC-Web call over HTTP/1.1, as a browser's `fetch` may make it, with
/// an empty message: as a protobuf message of default values is.
fn call(case: &str) -> String {
    format!(
        "POST {PATH} HTTP/1.1\r\nhost: api.example.com\r\norigin: https://app.example.com\r\n\
         content-type: application/grpc-web+proto\r\nx-grpc-web: 1\r\n\
         content-length: 5\r\nx-case: {case}\r\n"
    )
}

/// Sends `head` and an empty message, returning the response's head and
/// its body, unchunked.
async fn send_call(addr: SocketAddr, head: &str) -> (String, Vec<u8>) {
    let mut conn = TcpStream::connect(addr).await.unwrap();
    conn.write_all(format!("{head}connection: close\r\n\r\n").as_bytes())
        .await
        .unwrap();
    conn.write_all(&framed(b"")).await.unwrap();
    let mut raw = Vec::new();
    conn.read_to_end(&mut raw).await.unwrap();
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("a response head");
    let head = String::from_utf8_lossy(&raw[..split + 2]).into_owned();
    let mut rest = &raw[split + 4..];
    if header_value(&head, "transfer-encoding") != Some("chunked") {
        return (head, rest.to_vec());
    }
    let mut body = Vec::new();
    loop {
        let line = rest.windows(2).position(|w| w == b"\r\n").unwrap();
        let size = usize::from_str_radix(std::str::from_utf8(&rest[..line]).unwrap(), 16).unwrap();
        rest = &rest[line + 2..];
        if size == 0 {
            return (head, body);
        }
        body.extend_from_slice(&rest[..size]);
        rest = &rest[size + 2..];
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_public_call_is_sent_to_its_service_as_grpc() {
    let setup = setup().await;
    let gw = setup.serve().await;

    let (head, body) = send_call(gw.external, &call("ok")).await;
    assert_eq!(status(&head), "200", "{head}");
    assert_eq!(
        header_value(&head, "content-type"),
        Some("application/grpc-web"),
        "{head}"
    );
    let mut want = framed(b"hello");
    want.extend([0x80, 0, 0, 0, 15]);
    want.extend(b"grpc-status:0\r\n");
    assert_eq!(body, want, "{head}");
    assert_eq!(
        setup.users.only_raw(),
        format!(
            "{PATH} application/grpc+proto te=trailers {:?}",
            framed(b"")
        )
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_error_in_trailers_alone_is_answered_in_headers() {
    let setup = setup().await;
    let gw = setup.serve().await;

    let (head, body) = send_call(gw.external, &call("missing")).await;
    assert_eq!(status(&head), "200", "{head}");
    assert_eq!(header_value(&head, "grpc-status"), Some("5"), "{head}");
    assert_eq!(
        header_value(&head, "access-control-allow-origin"),
        Some("https://app.example.com"),
        "{head}"
    );
    assert!(body.is_empty(), "{body:?}");
    // The service answered: no failure is recorded, of the request or of
    // the call to the service.
    let spans = edge_spans(&gw, 2).await;
    assert!(!is_error(server(&spans)), "{spans:#?}");
    assert!(!is_error(client(&spans)), "{spans:#?}");
}

/// The Middleware sees a gRPC call, and its edits reach both ways.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn middleware_sees_a_grpc_call() {
    let log = Log::default();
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
    let mut setup = setup().await;
    setup.middleware = vec![mw.spec(
        Hooks::REQUEST | Hooks::RESPONSE,
        r#"{"headers": ["content-type"]}"#,
    )];
    let gw = setup.serve().await;

    let (head, _) = send_call(gw.external, &call("ok")).await;
    assert_eq!(status(&head), "200", "{head}");
    assert_eq!(header_value(&head, "x-seen"), Some("mw"), "{head}");
    assert_eq!(
        mw.seen.lock().unwrap()[0].headers,
        [(
            "content-type".to_string(),
            "application/grpc+proto".to_string()
        )]
    );
}
