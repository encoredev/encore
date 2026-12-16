//! A service's calls carry their context's trace and Request Context to the
//! app's services, and no Request Context to anything else: through
//! `clients::ServiceClient`, redirects included, and through `PropagateLayer`.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};

use encore::clients;
use encore::opentelemetry::Context;
use encore::opentelemetry::trace::{
    FutureExt, SpanContext, SpanId, TraceContextExt, TraceFlags, TraceId, TraceState,
};
use encore::reqctx::Field;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

/// What a server received.
#[derive(Debug, Clone)]
struct Received {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

type Log = Arc<Mutex<Vec<Received>>>;

/// A status and the headers to answer a path with.
type Answer = fn(&str) -> (u16, Vec<(&'static str, String)>);

/// A local HTTP/1.1 server recording what it receives, answering each
/// request with `answer(path)`'s status and headers. Returns its URL.
async fn server(log: Log, answer: Answer) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let log = log.clone();
            tokio::spawn(async move {
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let mut parts = line.split_whitespace();
                let method = parts.next().unwrap_or_default().to_string();
                let path = parts.next().unwrap_or_default().to_string();
                let mut headers = HashMap::new();
                loop {
                    let mut line = String::new();
                    stream.read_line(&mut line).await.unwrap();
                    let line = line.trim_end();
                    if line.is_empty() {
                        break;
                    }
                    let (name, value) = line.split_once(':').unwrap();
                    headers.insert(name.to_ascii_lowercase(), value.trim().to_string());
                }
                let length = headers
                    .get("content-length")
                    .map_or(0, |l| l.parse().unwrap());
                let mut body = vec![0; length];
                stream.read_exact(&mut body).await.unwrap();
                let (status, extra) = answer(&path);
                log.lock().unwrap().push(Received {
                    method,
                    path,
                    headers,
                    body: String::from_utf8(body).unwrap(),
                });
                let mut response =
                    format!("HTTP/1.1 {status} X\r\ncontent-length: 2\r\nconnection: close\r\n");
                for (name, value) in extra {
                    response.push_str(&format!("{name}: {value}\r\n"));
                }
                response.push_str("\r\nok");
                stream
                    .get_mut()
                    .write_all(response.as_bytes())
                    .await
                    .unwrap();
            });
        }
    });
    url
}

const TRACEPARENT: &str = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";

static PLAN: Field<String> = Field::new("plan");

/// A request's context: a span with Encore's mark, and a field.
fn request_context() -> Context {
    let sc = SpanContext::new(
        TraceId::from_hex("0af7651916cd43dd8448eb211c80319c").unwrap(),
        SpanId::from_hex("b7ad6b7169203331").unwrap(),
        TraceFlags::SAMPLED,
        true,
        TraceState::from_key_value([("encore", "rc"), ("vendor", "1")]).unwrap(),
    );
    let cx = Context::new().with_remote_span_context(sc);
    PLAN.context_in(&cx, &"pro".to_string()).unwrap()
}

fn no_field(received: &Received) {
    for name in received.headers.keys() {
        assert!(
            !name.starts_with("x-encore-meta-ctx-"),
            "{received:#?} carried {name}"
        );
    }
}

/// One test, as it sets the process's runtime config before the runtime
/// reads it.
#[tokio::test]
async fn calls_carry_their_context_only_to_services() {
    let third_log = Log::default();
    let third = server(third_log.clone(), |_| (200, vec![])).await;
    let svc_log = Log::default();
    // The third party's URL, for the service's redirects to it.
    static THIRD: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    THIRD.set(third.clone()).unwrap();
    let svc = server(svc_log.clone(), |path| match path {
        "/billing/away" => (
            307,
            vec![("location", format!("{}/landed", THIRD.get().unwrap()))],
        ),
        "/billing/here" => (303, vec![("location", "/billing/landed".to_string())]),
        "/billing/moved" => (302, vec![("location", "/billing/moved-to".to_string())]),
        _ => (200, vec![]),
    })
    .await;

    let config = serde_json::json!({
        "environment": {
            "app_id": "test-app", "app_slug": "test-app", "env_id": "test-env",
            "env_name": "test", "env_type": "development", "cloud": "local",
        },
        "deployment": {
            "deploy_id": "test-deploy",
            "hosted_services": [{"name": "users"}],
            "service_discovery": {"services": {
                "billing": {"base_url": format!("{svc}/billing/")},
                "orders": {"base_url": "https://orders.example.com/orders/"},
            }},
        },
    });
    // SAFETY: set before anything in this test binary reads the environment.
    unsafe {
        std::env::set_var("ENCORE_RUNTIME_CONFIG", config.to_string());
    }

    static BILLING: clients::ServiceClient = clients::ServiceClient::new("billing");
    assert_eq!(BILLING.base_url(), format!("{svc}/billing"));

    // The headers a handler received, as one copying them onto its own
    // requests passes them on.
    let inbound = |b: clients::RequestBuilder| {
        b.header("x-encore-meta-ctx-plan", "InN0YWxlIg")
            .header("x-encore-meta-ctx-stale", "x")
            .header("accept", "application/json")
    };

    async {
        inbound(BILLING.get("/invoices?limit=1"))
            .send()
            .await
            .unwrap();
        inbound(clients::ServiceClient::new("billing").get(&format!("{third}/hook")))
            .send()
            .await
            .unwrap();
        // A redirect away from the services keeps the method and body, but
        // not the credentials or Request Context.
        BILLING
            .put("away")
            .bearer_auth("t")
            .body("payload")
            .send()
            .await
            .unwrap();
        // A 303 within them turns into a GET, and still carries it.
        BILLING.post("here").body("form").send().await.unwrap();
        // A 302 keeps any method but POST, with its body.
        BILLING.put("moved").body("update").send().await.unwrap();
        BILLING.post("moved").body("create").send().await.unwrap();
        // A redirect that drops the body follows a streamed one too.
        BILLING
            .post("here")
            .body(clients::reqwest::Body::wrap_stream(chunks([
                "str", "eamed",
            ])))
            .send()
            .await
            .unwrap();
    }
    .with_context(request_context())
    .await;

    let svc_got = svc_log.lock().unwrap().clone();
    let third_got = third_log.lock().unwrap().clone();

    let invoices = &svc_got[0];
    assert_eq!(invoices.path, "/billing/invoices?limit=1");
    assert_eq!(invoices.headers["x-encore-meta-ctx-plan"], "InBybyI");
    assert!(!invoices.headers.contains_key("x-encore-meta-ctx-stale"));
    assert_ne!(invoices.headers["traceparent"], TRACEPARENT);
    assert_eq!(invoices.headers["tracestate"], "encore=rc,vendor=1");
    assert_eq!(invoices.headers["accept"], "application/json");

    let hook = &third_got[0];
    assert_eq!(hook.path, "/hook");
    no_field(hook);
    assert!(!hook.headers.contains_key("traceparent"));
    assert_eq!(hook.headers["accept"], "application/json");

    let landed = &third_got[1];
    assert_eq!(
        (landed.method.as_str(), landed.path.as_str()),
        ("PUT", "/landed")
    );
    assert_eq!(landed.body, "payload");
    assert!(!landed.headers.contains_key("authorization"));
    assert_eq!(landed.headers["traceparent"], TRACEPARENT);
    no_field(landed);

    let within = svc_got
        .iter()
        .find(|r| r.path == "/billing/landed")
        .unwrap();
    assert_eq!(within.method, "GET");
    assert_eq!(within.body, "");
    assert_eq!(within.headers["x-encore-meta-ctx-plan"], "InBybyI");

    let moved: Vec<(&str, &str)> = svc_got
        .iter()
        .filter(|r| r.path == "/billing/moved-to")
        .map(|r| (r.method.as_str(), r.body.as_str()))
        .collect();
    assert_eq!(moved, [("PUT", "update"), ("GET", "")]);
    let landed: Vec<&str> = svc_got
        .iter()
        .filter(|r| r.path == "/billing/landed")
        .map(|r| r.method.as_str())
        .collect();
    assert_eq!(landed, ["GET", "GET"]);

    // A traceparent the request carries is kept.
    let own = "00-11111111111111111111111111111111-2222222222222222-01";
    BILLING
        .get("x")
        .header("traceparent", own)
        .send()
        .with_context(request_context())
        .await
        .unwrap();
    assert_eq!(
        svc_log.lock().unwrap().last().unwrap().headers["traceparent"],
        own
    );

    // A request made in a context and sent from a spawned task carries it.
    let sent = {
        let _cx = request_context().attach();
        tokio::spawn(BILLING.get("spawned").send())
    };
    sent.await.unwrap().unwrap();
    let spawned = svc_log.lock().unwrap().last().unwrap().clone();
    assert_eq!(spawned.path, "/billing/spawned");
    assert_eq!(spawned.headers["x-encore-meta-ctx-plan"], "InBybyI");

    // A tracestate of another trace, without its traceparent, is replaced.
    BILLING
        .get("x")
        .header("tracestate", "encore=r,stale=1")
        .send()
        .with_context(request_context())
        .await
        .unwrap();
    assert_eq!(
        svc_log.lock().unwrap().last().unwrap().headers["tracestate"],
        "encore=rc,vendor=1"
    );

    // A POST, PUT or PATCH without a body says it is empty, as a front end
    // that wants a request's length, such as Google's in front of Cloud Run,
    // refuses one that does not with a 411. Other methods say nothing, and a
    // body keeps its own length.
    use clients::generated::{Settings, http::Call};
    use clients::reqwest::Method;
    let generated = |method: Method, path: &str| {
        Call::new(&BILLING, &Settings::new(), &Settings::new(), method, path)
    };
    for method in [
        Method::POST,
        Method::PUT,
        Method::PATCH,
        Method::GET,
        Method::DELETE,
        Method::HEAD,
    ] {
        generated(method.clone(), "/echo")
            .empty_answer()
            .await
            .unwrap();
        let echo = svc_log.lock().unwrap().last().unwrap().clone();
        assert_eq!(echo.method, method.as_str());
        let has_payload = matches!(method, Method::POST | Method::PUT | Method::PATCH);
        assert_eq!(
            echo.headers.get("content-length").map(String::as_str),
            has_payload.then_some("0"),
            "{echo:#?}"
        );
        assert!(!echo.headers.contains_key("transfer-encoding"), "{echo:#?}");
    }
    generated(Method::POST, "/echo")
        .body("text/plain", Vec::new())
        .empty_answer()
        .await
        .unwrap();
    let empty = svc_log.lock().unwrap().last().unwrap().clone();
    assert_eq!(empty.headers["content-length"], "0");
    assert!(!empty.headers.contains_key("transfer-encoding"));
    generated(Method::POST, "/echo")
        .json("hi")
        .empty_answer()
        .await
        .unwrap();
    let json = svc_log.lock().unwrap().last().unwrap().clone();
    assert_eq!(
        (json.headers["content-length"].as_str(), json.body.as_str()),
        ("4", "\"hi\"")
    );
    BILLING.post("echo").send().await.unwrap();
    let plain = svc_log.lock().unwrap().last().unwrap().clone();
    assert_eq!(plain.headers["content-length"], "0");

    use tower_layer::Layer;
    use tower_service::Service;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut client = clients::PropagateLayer.layer(tower_fn(seen.clone(), || {
        http::Response::builder().status(404).body(()).unwrap()
    }));
    let cx = request_context();
    let _cx = cx.clone().attach();
    let request = |uri: String| {
        http::Request::builder()
            .uri(uri)
            .header("x-encore-meta-ctx-stale", "x")
            .body(())
            .unwrap()
    };
    // A configured origin receives Request Context only once looked up.
    let orders = "https://orders.example.com/orders";
    let take_headers = || seen.lock().unwrap().pop().unwrap();
    client.call(request(orders.into())).await.unwrap();
    assert!(!take_headers().contains_key("x-encore-meta-ctx-plan"));
    for _ in 0..2 {
        let service = encore::env::service("orders");
        assert_eq!(service.url, orders);
        client.call(request(service.url.clone())).await.unwrap();
        assert_eq!(take_headers()["x-encore-meta-ctx-plan"], "InBybyI");
    }

    for uri in [
        format!("{svc}/billing/x"),
        format!("{third}/y"),
        "/pkg.Svc/M".into(),
    ] {
        let response = client.call(request(uri)).await.unwrap();
        assert_eq!(response.status(), http::StatusCode::NOT_FOUND);
    }

    let seen = seen.lock().unwrap();
    assert_eq!(seen[0]["x-encore-meta-ctx-plan"], "InBybyI");
    for headers in &seen[1..] {
        assert!(
            headers
                .keys()
                .all(|n| !n.as_str().starts_with("x-encore-meta-ctx-"))
        );
        assert!(!headers.contains_key("traceparent"));
    }
    let child =
        encore::telemetry::parse_traceparent(seen[0]["traceparent"].to_str().unwrap(), None)
            .unwrap();
    let parent = cx.span();
    assert_ne!(child.span_id(), parent.span_context().span_id());
    assert_eq!(child.trace_id(), parent.span_context().trace_id());
    assert!(child.is_sampled());
}

/// A tower service recording the headers of the requests it is given.
fn tower_fn<R>(
    seen: Arc<Mutex<Vec<http::HeaderMap>>>,
    respond: fn() -> R,
) -> impl tower_service::Service<
    http::Request<()>,
    Response = R,
    Error = Infallible,
    Future = std::future::Ready<Result<R, Infallible>>,
> {
    struct Record<R>(Arc<Mutex<Vec<http::HeaderMap>>>, fn() -> R);
    impl<R> tower_service::Service<http::Request<()>> for Record<R> {
        type Response = R;
        type Error = Infallible;
        type Future = std::future::Ready<Result<R, Infallible>>;
        fn poll_ready(
            &mut self,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Infallible>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn call(&mut self, request: http::Request<()>) -> Self::Future {
            self.0.lock().unwrap().push(request.headers().clone());
            std::future::ready(Ok((self.1)()))
        }
    }
    Record(seen, respond)
}

/// A stream of `chunks`, as a streamed body's.
fn chunks(
    chunks: [&'static str; 2],
) -> impl futures_core::Stream<Item = Result<&'static str, Infallible>> + Send + 'static {
    struct Chunks(std::array::IntoIter<&'static str, 2>);
    impl futures_core::Stream for Chunks {
        type Item = Result<&'static str, Infallible>;
        fn poll_next(
            mut self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Option<Self::Item>> {
            std::task::Poll::Ready(self.0.next().map(Ok))
        }
    }
    Chunks(chunks.into_iter())
}

fn ensure_runtime_config() {
    if std::env::var_os("ENCORE_RUNTIME_CONFIG").is_none() {
        let config = serde_json::json!({
            "environment": {
                "app_id": "test-app", "app_slug": "test-app", "env_id": "test-env",
                "env_name": "test", "env_type": "development", "cloud": "local",
            },
            "deployment": {
                "deploy_id": "test-deploy",
                "hosted_services": [{"name": "users"}],
                "service_discovery": {"services": {}},
            },
        });
        // SAFETY: test-only env initialization before runtime access in isolated process.
        unsafe {
            std::env::set_var("ENCORE_RUNTIME_CONFIG", config.to_string());
        }
    }
}

#[tokio::test]
async fn response_info_captures_http_and_graphql_status_headers_and_cookies() {
    ensure_runtime_config();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let path = line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_string();
                let mut content_len = 0usize;
                loop {
                    let mut h = String::new();
                    stream.read_line(&mut h).await.unwrap();
                    let h = h.trim_end();
                    if h.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = h.split_once(':')
                        && k.eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                }
                if content_len > 0 {
                    let mut buf = vec![0u8; content_len];
                    stream.read_exact(&mut buf).await.unwrap();
                }
                let raw = match path.as_str() {
                    "/created" => concat!(
                        "HTTP/1.1 201 Created\r\n",
                        "Content-Type: application/json\r\n",
                        "X-Request-Id: req-123\r\n",
                        "Set-Cookie: sid=abc; Path=/\r\n",
                        "Set-Cookie: theme=dark\r\n",
                        "Content-Length: 11\r\n\r\n",
                        "{\"ok\":true}"
                    ),
                    "/err" => concat!(
                        "HTTP/1.1 429 Too Many Requests\r\n",
                        "Content-Type: application/json\r\n",
                        "Retry-After: 30\r\n",
                        "Content-Length: 48\r\n\r\n",
                        "{\"code\":\"resource_exhausted\",\"message\":\"slow\"}"
                    ),
                    "/graphql" => concat!(
                        "HTTP/1.1 200 OK\r\n",
                        "Content-Type: application/json\r\n",
                        "X-Gql-Trace: tr-1\r\n",
                        "Content-Length: 24\r\n\r\n",
                        "{\"data\":{\"ping\":\"pong\"}}"
                    ),
                    _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
                };
                stream.into_inner().write_all(raw.as_bytes()).await.unwrap();
            });
        }
    });

    static SVC: clients::ServiceClient = clients::ServiceClient::new("nowhere");
    let client_settings = clients::generated::Settings::new().base_url(&base);

    // HTTP success + multiple Set-Cookie headers
    let mut info = clients::ResponseInfo::new();
    let call_settings = clients::generated::Settings::new().response_info(&mut info);
    let call = clients::generated::http::Call::new(
        &SVC,
        &client_settings,
        &call_settings,
        clients::reqwest::Method::POST,
        "/created",
    );
    let val: serde_json::Value = call.json_answer().await.unwrap();
    assert_eq!(val["ok"], true);
    assert_eq!(info.status(), 201);
    assert_eq!(info.headers().get("x-request-id").unwrap(), "req-123");
    let headers = info.headers();
    let cookies: Vec<&str> = headers
        .get_all("set-cookie")
        .iter()
        .map(|v| v.to_str().unwrap())
        .collect();
    assert_eq!(cookies, vec!["sid=abc; Path=/", "theme=dark"]);

    // HTTP error response still populates status & headers, without leaking prior ones
    let call_settings = clients::generated::Settings::new().response_info(&mut info);
    let call = clients::generated::http::Call::new(
        &SVC,
        &client_settings,
        &call_settings,
        clients::reqwest::Method::GET,
        "/err",
    );
    let err = call.empty_answer().await.unwrap_err();
    assert_eq!(err.code, encore::ErrCode::ResourceExhausted);
    assert_eq!(info.status(), 429);
    assert_eq!(info.headers().get("retry-after").unwrap(), "30");
    assert!(info.headers().get("x-request-id").is_none());

    // GraphQL response
    let call_settings = clients::generated::Settings::new().response_info(&mut info);
    let pong: String = clients::generated::http::graphql(
        &SVC,
        &client_settings,
        &call_settings,
        "/graphql",
        "query { ping }",
        clients::generated::http::Variables::new(),
        "ping",
    )
    .await
    .unwrap();
    assert_eq!(pong, "pong");
    assert_eq!(info.status(), 200);
    assert_eq!(info.headers().get("x-gql-trace").unwrap(), "tr-1");
}

#[tokio::test]
#[allow(clippy::result_large_err)]
async fn graphql_ws_streams_next_messages_and_handles_errors() {
    use futures_util::{SinkExt, StreamExt};
    use http::header::{HeaderValue, SEC_WEBSOCKET_PROTOCOL};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    // Ensure the runtime config is initialized without requiring a daemon.
    ensure_runtime_config();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws =
                tokio_tungstenite::accept_hdr_async(stream, |req: &Request, mut resp: Response| {
                    assert_eq!(
                        req.headers()
                            .get(SEC_WEBSOCKET_PROTOCOL)
                            .and_then(|v| v.to_str().ok()),
                        Some("graphql-transport-ws")
                    );
                    resp.headers_mut().insert(
                        SEC_WEBSOCKET_PROTOCOL,
                        HeaderValue::from_static("graphql-transport-ws"),
                    );
                    resp.headers_mut()
                        .insert("x-gql-sub", HeaderValue::from_static("ok"));
                    Ok(resp)
                })
                .await
                .unwrap();

            let init = ws.next().await.unwrap().unwrap();
            assert!(init.to_text().unwrap().contains("connection_init"));
            ws.send(Message::Text(r#"{"type":"ping"}"#.into()))
                .await
                .unwrap();
            let pong = ws.next().await.unwrap().unwrap();
            assert!(pong.to_text().unwrap().contains("pong"));
            ws.send(Message::Text(r#"{"type":"connection_ack"}"#.into()))
                .await
                .unwrap();

            let sub_text = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let sub: serde_json::Value = serde_json::from_str(sub_text.as_str()).unwrap();
            let id = sub["id"].as_str().unwrap();
            if sub["payload"]["variables"]["fail"] == true {
                ws.send(Message::Text(
                    format!(
                        r#"{{"type":"error","id":"{id}","payload":[{{"message":"denied","extensions":{{"code":"PERMISSION_DENIED"}}}}]}}"#
                    )
                    .into(),
                ))
                .await
                .unwrap();
            } else {
                ws.send(Message::Text(
                    format!(r#"{{"type":"next","id":"{id}","payload":{{"data":{{"tick":1}}}}}}"#)
                        .into(),
                ))
                .await
                .unwrap();
                ws.send(Message::Text(r#"{"type":"ping"}"#.into()))
                    .await
                    .unwrap();
                ws.send(Message::Text(
                    format!(r#"{{"type":"next","id":"{id}","payload":{{"data":{{"tick":2}}}}}}"#)
                        .into(),
                ))
                .await
                .unwrap();
                ws.send(Message::Text(
                    format!(r#"{{"type":"complete","id":"{id}"}}"#).into(),
                ))
                .await
                .unwrap();
            }
        }
    });

    #[derive(Debug, serde::Deserialize, PartialEq)]
    struct TickResult {
        tick: i32,
    }

    static SVC: clients::ServiceClient = clients::ServiceClient::new("nowhere");
    let client_settings = clients::generated::Settings::new().base_url(format!("http://{addr}"));

    let mut info = clients::ResponseInfo::new();
    let call_settings = clients::generated::Settings::new().response_info(&mut info);
    let mut sub: clients::GraphQlSubscription<TickResult> =
        clients::generated::graphql_ws::subscribe(
            &SVC,
            &client_settings,
            &call_settings,
            "/graphql",
            "subscription OnTick { tick }",
            clients::generated::http::Variables::new(),
        )
        .await
        .unwrap();
    assert_eq!(info.status(), 101);
    assert_eq!(
        info.headers()
            .get("x-gql-sub")
            .and_then(|v| v.to_str().ok()),
        Some("ok")
    );
    assert_eq!(sub.message().await.unwrap(), Some(TickResult { tick: 1 }));
    assert_eq!(sub.message().await.unwrap(), Some(TickResult { tick: 2 }));
    assert_eq!(sub.message().await.unwrap(), None);

    let mut sub2: clients::GraphQlSubscription<TickResult> =
        clients::generated::graphql_ws::subscribe(
            &SVC,
            &client_settings,
            &clients::generated::Settings::new(),
            "/graphql",
            "subscription OnTick($fail: Boolean) { tick }",
            clients::generated::http::Variables::new().set("fail", &true),
        )
        .await
        .unwrap();
    let err = sub2.message().await.unwrap_err();
    assert_eq!(err.code, encore::ErrCode::PermissionDenied);
    assert_eq!(err.graphql_errors.len(), 1);
    assert_eq!(err.graphql_errors[0]["message"], "denied");

    server.await.unwrap();
}
