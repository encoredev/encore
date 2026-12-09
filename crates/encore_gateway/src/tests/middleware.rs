//! A local gateway's Middleware, through real pingora: a recording upstream
//! behind it, raw HTTP/1.1 in front.

use std::sync::Mutex;

use super::*;
use crate::middleware::testing::{Log, Scripted, add, queue, set};
use crate::middleware::{
    AttributeValue, Continue, Decision, HeaderEdit, Hooks, MiddlewareSpec, OnError, Rejection,
};

/// A Request Context value, `{"id":42}`, as a Middleware sets it.
const USER: &str = "eyJpZCI6NDJ9";

/// A gateway allowing one origin, routing `GET /users/{id}`, marking what it
/// forwards, with `specs`, in front of `upstream`. Its edge spans are
/// recorded.
async fn start(
    upstream: SocketAddr,
    specs: Vec<MiddlewareSpec>,
) -> (
    SocketAddr,
    watch::Sender<bool>,
    Arc<edge::testing::Recorded>,
) {
    let cors = pb::gateway::Cors {
        allowed_origins_without_credentials: Some(pb::gateway::CorsAllowedOrigins {
            allowed_origins: vec!["https://allowed.example.com".to_string()],
        }),
        ..Default::default()
    };
    start_with(upstream, specs, cors).await
}

/// [`start`], with the CORS policy `cors`.
async fn start_with(
    upstream: SocketAddr,
    specs: Vec<MiddlewareSpec>,
    cors: pb::gateway::Cors,
) -> (
    SocketAddr,
    watch::Sender<bool>,
    Arc<edge::testing::Recorded>,
) {
    let routes = [Route {
        path: "/users/{id}".to_string(),
        methods: vec!["GET".to_string()],
        service: "users".to_string(),
        service_path: String::new(),
    }];
    let (tracer, spans) = edge::testing::tracer(1.0);
    let (gateway, _) = Gateway::new(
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
    let (gateway, warnings) = gateway
        .with_telemetry(tracer.with_propagation_check(true))
        .with_middleware(specs, queue())
        .unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = watch::channel(false);
    tokio::spawn(gateway.serve_listener(listener, rx));
    assert!(wait_until_listening(addr, Duration::from_secs(5)).await);
    (addr, tx, spans)
}

fn entries(log: &Log) -> Vec<String> {
    log.lock().unwrap().clone()
}

/// The `name` header lines of a raw response, lowercase.
fn header_values(resp: &str, name: &str) -> Vec<String> {
    resp.to_lowercase()
        .lines()
        .filter_map(|l| l.strip_prefix(&format!("{name}: ")).map(str::to_string))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_middlewares_answer_is_written_with_cors_and_never_forwarded() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let upstream = spawn_recording_upstream(seen.clone()).await;
    let log = Log::default();
    let auth = Arc::new(
        Scripted::new("auth", &log).deciding(Decision::Respond(Rejection {
            headers: vec![("www-authenticate".to_string(), "Bearer".to_string())],
            ..Rejection::error(401, "unauthenticated", "no token")
        })),
    );
    let meter = Arc::new(Scripted::new("meter", &log));
    let (addr, shutdown, spans) = start(
        upstream,
        vec![
            auth.spec(Hooks::REQUEST, "{}"),
            meter.spec(Hooks::COMPLETE, "{}"),
        ],
    )
    .await;

    let resp = request(
        addr,
        "GET /users/1 HTTP/1.1\r\nHost: localhost\r\n\
         Origin: https://allowed.example.com\r\nconnection: close\r\n\r\n",
    )
    .await;
    assert!(resp.starts_with("HTTP/1.1 401"), "{resp}");
    let body = r#"{"code":"unauthenticated","message":"no token","details":null}"#;
    assert!(resp.ends_with(body), "{resp}");
    assert_eq!(header_values(&resp, "www-authenticate"), ["bearer"]);
    assert_eq!(
        header_values(&resp, "access-control-allow-origin"),
        ["https://allowed.example.com"]
    );
    assert!(seen.lock().unwrap().is_empty(), "never forwarded");

    let completed = meter.completed(1).await;
    assert_eq!(completed[0].status, 401);
    assert_eq!(completed[0].rejected_by.as_deref(), Some("auth"));
    assert_eq!(completed[0].response_body_size, body.len() as u64);

    let got = wait_for_spans(&spans, 2).await;
    let edge = server(&got);
    assert_eq!(attr(edge, "error.type"), Some("middleware_rejected"));
    assert_eq!(attr(edge, "encore.middleware"), Some("auth"));
    let hook = got
        .iter()
        .find(|s| s.name == "middleware auth request")
        .expect("the hook's span");
    assert_eq!(hook.parent_span_id, edge.span_id);
    assert_eq!(attr(hook, "encore.middleware.hook"), Some("request"));
    assert_eq!(attr(hook, "encore.gateway.name"), Some("api"));
    let _ = shutdown.send(true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edits_and_request_context_reach_the_upstream_and_the_mark_says_so() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let upstream = spawn_recording_upstream(seen.clone()).await;
    let log = Log::default();
    let auth = Arc::new(
        Scripted::new("auth", &log)
            .continuing(Continue {
                header_edits: vec![
                    set("x-user-id", "42"),
                    HeaderEdit::Remove {
                        name: "authorization".to_string(),
                    },
                ],
                context: vec![("user".to_string(), Some(USER.to_string()))],
                attributes: vec![("app.plan".to_string(), AttributeValue::String("pro".into()))],
                skip: Hooks::NONE,
            })
            .editing_responses(vec![add("x-order", "auth")]),
    );
    let tag = Arc::new(Scripted::new("tag", &log).editing_responses(vec![add("x-order", "tag")]));
    let (addr, shutdown, spans) = start(
        upstream,
        vec![
            auth.spec(
                Hooks::REQUEST | Hooks::RESPONSE,
                r#"{"headers": ["authorization"]}"#,
            ),
            tag.spec(Hooks::RESPONSE, "{}"),
        ],
    )
    .await;

    // A client cannot set Request Context: its fields are stripped.
    let resp = request(
        addr,
        "GET /users/7 HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer t\r\n\
         x-encore-meta-ctx-user: e30\r\nx-encore-meta-ctx-plan: e30\r\n\
         x-encore-cron-execution: forged\r\n\
         Origin: https://allowed.example.com\r\nconnection: close\r\n\r\n",
    )
    .await;
    assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
    // In reverse order, then CORS.
    assert_eq!(header_values(&resp, "x-order"), ["tag", "auth"]);
    assert_eq!(
        header_values(&resp, "access-control-allow-origin"),
        ["https://allowed.example.com"]
    );

    let head = seen.lock().unwrap().first().cloned().unwrap();
    assert!(
        head.contains(&format!("x-encore-meta-ctx-user: {USER}\r\n")),
        "{head}"
    );
    let lower = head.to_lowercase();
    assert!(!lower.contains("x-encore-meta-ctx-plan"), "{head}");
    // Nor say it is a cron job's run.
    assert!(!lower.contains("x-encore-cron-execution"), "{head}");
    assert!(lower.contains("x-user-id: 42"), "{head}");
    assert!(!lower.contains("authorization"), "{head}");
    assert!(lower.contains("tracestate: encore=rc"), "{head}");

    let got = wait_for_spans(&spans, 5).await;
    let edge = server(&got);
    assert_eq!(attr(edge, "app.plan"), Some("pro"));
    for name in [
        "middleware auth request",
        "middleware tag response",
        "middleware auth response",
    ] {
        let span = got.iter().find(|s| s.name == name).expect(name);
        assert_eq!(span.parent_span_id, edge.span_id, "{name}");
    }
    let _ = shutdown.send(true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_middleware_past_its_deadline_fails_closed_or_open() {
    for (on_error, status) in [(OnError::FailClosed, "503"), (OnError::FailOpen, "200")] {
        let hits = Arc::new(AtomicUsize::new(0));
        let upstream = spawn_upstream(hits.clone()).await;
        let log = Log::default();
        let slow = Arc::new(Scripted::new("slow", &log).taking(Duration::from_secs(1)));
        let spec = MiddlewareSpec {
            timeout: Duration::from_millis(50),
            on_error,
            ..slow.spec(Hooks::REQUEST, "{}")
        };
        let (addr, shutdown, spans) = start(upstream, vec![spec]).await;

        let resp = request(
            addr,
            "GET /users/1 HTTP/1.1\r\nHost: localhost\r\n\
             Origin: https://allowed.example.com\r\nconnection: close\r\n\r\n",
        )
        .await;
        assert!(
            resp.starts_with(&format!("HTTP/1.1 {status}")),
            "{on_error:?}: {resp}"
        );
        assert_eq!(
            header_values(&resp, "access-control-allow-origin"),
            ["https://allowed.example.com"]
        );
        if on_error == OnError::FailClosed {
            assert_eq!(hits.load(Ordering::SeqCst), 0);
            let got = wait_for_spans(&spans, 2).await;
            let edge = server(&got);
            assert_eq!(attr(edge, "error.type"), Some("middleware_failed"));
            assert_eq!(attr(edge, "encore.middleware.failure"), Some("timeout"));
        } else {
            assert_eq!(hits.load(Ordering::SeqCst), 1);
        }
        let _ = shutdown.send(true);
    }
}

/// With the gateway's CORS on, it answers preflights itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn preflights_and_route_misses_never_reach_middleware() {
    let hits = Arc::new(AtomicUsize::new(0));
    let upstream = spawn_upstream(hits.clone()).await;
    let log = Log::default();
    let all = Arc::new(Scripted::new("all", &log));
    let (addr, shutdown, _spans) = start(upstream, vec![all.spec(Hooks::ALL, "{}")]).await;

    for (head, status) in [
        (
            "OPTIONS /users/1 HTTP/1.1\r\nHost: localhost\r\n\
             Origin: https://allowed.example.com\r\nAccess-Control-Request-Method: GET\r\n",
            "200",
        ),
        ("GET /nope HTTP/1.1\r\nHost: localhost\r\n", "404"),
        ("DELETE /users/1 HTTP/1.1\r\nHost: localhost\r\n", "405"),
    ] {
        let resp = request(addr, &format!("{head}connection: close\r\n\r\n")).await;
        assert!(resp.starts_with(&format!("HTTP/1.1 {status}")), "{resp}");
    }
    assert!(entries(&log).is_empty(), "{:?}", entries(&log));
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    let _ = shutdown.send(true);
}

/// An upstream answering every request with CORS headers of its own,
/// recording each request's head.
async fn spawn_cors_upstream(seen: Arc<Mutex<Vec<String>>>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let seen = seen.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                seen.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf[..n]).to_string());
                let resp = "HTTP/1.1 204 No Content\r\n\
                            access-control-allow-origin: https://mine.example\r\n\
                            access-control-allow-methods: GET, PATCH\r\n\
                            connection: close\r\n\r\n";
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    addr
}

/// With the gateway's CORS off, a preflight is the service's: it is routed
/// to the service serving its path, though no endpoint declares `OPTIONS`,
/// through Middleware, and answered with the service's CORS headers alone.
/// So is every other request's answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_cors_off_preflights_reach_middleware_and_the_service() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let upstream = spawn_cors_upstream(seen.clone()).await;
    let log = Log::default();
    let all = Arc::new(Scripted::new("all", &log));
    let off = pb::gateway::Cors {
        disabled: true,
        ..Default::default()
    };
    let (addr, shutdown, _spans) =
        start_with(upstream, vec![all.spec(Hooks::REQUEST, "{}")], off).await;

    for (head, method) in [
        (
            "OPTIONS /users/1 HTTP/1.1\r\nHost: localhost\r\n\
             Origin: https://allowed.example.com\r\nAccess-Control-Request-Method: PATCH\r\n",
            "OPTIONS",
        ),
        (
            "GET /users/1 HTTP/1.1\r\nHost: localhost\r\n\
             Origin: https://allowed.example.com\r\n",
            "GET",
        ),
    ] {
        let resp = request(addr, &format!("{head}connection: close\r\n\r\n")).await;
        assert!(resp.starts_with("HTTP/1.1 204"), "{resp}");
        assert_eq!(
            header_values(&resp, "access-control-allow-origin"),
            ["https://mine.example"]
        );
        assert_eq!(
            header_values(&resp, "access-control-allow-methods"),
            ["get, patch"]
        );
        for added in [
            "access-control-allow-credentials",
            "access-control-expose-headers",
            "vary",
        ] {
            assert!(header_values(&resp, added).is_empty(), "{added}: {resp}");
        }
        let forwarded = seen.lock().unwrap().last().cloned().unwrap();
        assert!(
            forwarded.starts_with(&format!("{method} /users/1 ")),
            "{forwarded}"
        );
        assert!(
            forwarded.to_lowercase().contains("x-encore-service: users"),
            "{forwarded}"
        );
    }
    let requests: Vec<String> = entries(&log)
        .into_iter()
        .filter(|e| e.ends_with(":request"))
        .collect();
    assert_eq!(requests, ["all:request", "all:request"]);

    // A path the gateway does not serve is still no one's.
    let resp = request(
        addr,
        "OPTIONS /nope HTTP/1.1\r\nHost: localhost\r\nconnection: close\r\n\r\n",
    )
    .await;
    assert!(resp.starts_with("HTTP/1.1 404"), "{resp}");
    assert!(header_values(&resp, "access-control-allow-origin").is_empty());
    assert_eq!(seen.lock().unwrap().len(), 2);
    let _ = shutdown.send(true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn complete_reaches_middleware_for_requests_that_failed_upstream() {
    // No server can listen on port zero; binding it assigns a nonzero port.
    let upstream = "127.0.0.1:0".parse().unwrap();
    let log = Log::default();
    let meter = Arc::new(Scripted::new("meter", &log));
    let (addr, shutdown, _spans) = start(
        upstream,
        vec![meter.spec(Hooks::REQUEST | Hooks::COMPLETE, "{}")],
    )
    .await;

    let resp = request(
        addr,
        "GET /users/1 HTTP/1.1\r\nHost: localhost\r\nconnection: close\r\n\r\n",
    )
    .await;
    assert!(resp.starts_with("HTTP/1.1 502"), "{resp}");
    let completed = meter.completed(1).await;
    assert_eq!(completed[0].status, 502);
    assert!(completed[0].error.is_some(), "{completed:?}");
    assert_eq!(completed[0].rejected_by, None);
    assert!(completed[0].upstream_duration.is_some(), "{completed:?}");
    // Each Middleware called is finished, after its `complete`.
    assert_eq!(
        entries(&log),
        ["meter:request", "meter:complete", "meter:finish"]
    );
    let _ = shutdown.send(true);
}

/// Reads one response off `stream`: its head, then the body its
/// `content-length` says. Panics if the connection closes first.
async fn read_response(stream: &mut tokio::net::TcpStream) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..end]).to_lowercase();
            let len: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length: "))
                .map_or(0, |v| v.trim().parse().unwrap());
            if buf.len() >= end + 4 + len {
                return String::from_utf8_lossy(&buf[..end + 4 + len]).into_owned();
            }
        }
        let n = stream.read(&mut chunk).await.unwrap();
        assert!(
            n > 0,
            "closed mid-response: {}",
            String::from_utf8_lossy(&buf)
        );
        buf.extend_from_slice(&chunk[..n]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_request_without_a_body_keeps_its_connection() {
    // A client refused over and over, as by a rate limit, reuses one
    // connection rather than opening one per request.
    let upstream = spawn_recording_upstream(Arc::new(Mutex::new(Vec::new()))).await;
    let log = Log::default();
    let limit = Arc::new(Scripted::new("limit", &log).deciding(Decision::Respond(
        Rejection::error(429, "resource_exhausted", "slow down"),
    )));
    let (addr, shutdown, _) = start(upstream, vec![limit.spec(Hooks::REQUEST, "{}")]).await;

    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    for _ in 0..3 {
        stream
            .write_all(b"GET /users/1 HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let resp = read_response(&mut stream).await;
        assert!(resp.starts_with("HTTP/1.1 429"), "{resp}");
        assert!(header_values(&resp, "connection") != ["close"], "{resp}");
    }
    let _ = shutdown.send(true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_request_with_an_unread_body_closes_its_connection() {
    // What is left of the body would be read as the next request.
    let upstream = spawn_recording_upstream(Arc::new(Mutex::new(Vec::new()))).await;
    let log = Log::default();
    let auth = Arc::new(
        Scripted::new("auth", &log).deciding(Decision::Respond(Rejection::error(
            401,
            "unauthenticated",
            "no token",
        ))),
    );
    let (addr, shutdown, _) = start(upstream, vec![auth.spec(Hooks::REQUEST, "{}")]).await;

    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(b"GET /users/1 HTTP/1.1\r\nHost: localhost\r\ncontent-length: 5\r\n\r\nhello")
        .await
        .unwrap();
    let resp = read_response(&mut stream).await;
    assert!(resp.starts_with("HTTP/1.1 401"), "{resp}");
    assert_eq!(header_values(&resp, "connection"), ["close"], "{resp}");
    let mut rest = Vec::new();
    stream.read_to_end(&mut rest).await.unwrap();
    assert!(rest.is_empty(), "{}", String::from_utf8_lossy(&rest));
    let _ = shutdown.send(true);
}
