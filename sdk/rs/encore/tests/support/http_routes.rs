use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::process::Command;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::http::{Method, StatusCode, Version, header};
use axum::middleware;
use axum::routing::{get, post};
use encore::opentelemetry::trace::TraceContextExt;
use encore::telemetry::http::start_span;
use encore_telemetry::otlp::common::v1::any_value::Value;
use encore_telemetry::otlp::trace::v1::span::SpanKind;
use prost::Message;
use serde_json::{Value as Json, json};

use super::{pb, runtime_config_proto, serve_collector};

const CHILD: &str = "ENCORE_HTTP_ROUTES_TEST_CHILD";
const ORDERS_PATH: &str = "/orders/synthetic";
const GRAPHQL_PATH: &str = "/graphql";
const GRAPHQL_QUERY: &str = r#"query GetOrder { order(id: "synthetic") { id } }"#;
const GRPC_PATH: &str = "/orders.Orders/Get";
const SECRET_QUERY: &str = "?token=query-secret";
const CASES: &[(&str, &str, &str, StatusCode)] = &[
    ("GET", ORDERS_PATH, "", StatusCode::OK),
    ("POST", GRAPHQL_PATH, "", StatusCode::OK),
    ("POST", GRPC_PATH, "", StatusCode::OK),
    ("GET", ORDERS_PATH, SECRET_QUERY, StatusCode::OK),
    (
        "GET",
        "/shops/synthetic/orders/missing",
        SECRET_QUERY,
        StatusCode::NOT_FOUND,
    ),
    (
        "GET",
        "/missing/synthetic",
        SECRET_QUERY,
        StatusCode::NOT_FOUND,
    ),
    (
        "POST",
        ORDERS_PATH,
        SECRET_QUERY,
        StatusCode::METHOD_NOT_ALLOWED,
    ),
    (
        "BREW",
        ORDERS_PATH,
        SECRET_QUERY,
        StatusCode::METHOD_NOT_ALLOWED,
    ),
];

#[test]
fn http_routes_export_over_otlp() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (receiver, endpoint) = serve_collector(&rt);
    for schema in [false, true] {
        let mut config = runtime_config_proto(&endpoint, "");
        let service = &mut config.deployment.as_mut().unwrap().hosted_services[0];
        let mut route = service.routes.pop().unwrap();
        if schema {
            route.path = "/orders/{schema_id}".into();
            if let Some(pb::endpoint::Recording::Redaction(rules)) =
                &mut route.endpoint.as_mut().unwrap().recording
            {
                rules.path_params = vec!["schema_id".into()];
            }
            service.routes.push(route);
            for (name, path) in [("graphql", GRAPHQL_PATH), ("get_order", GRPC_PATH)] {
                service.routes.push(pb::hosted_service::Route {
                    path: path.into(),
                    methods: vec!["POST".into()],
                    endpoint: Some(pb::Endpoint {
                        name: name.into(),
                        recording: Some(pb::endpoint::Recording::Redaction(pb::Redaction {
                            request_headers: vec!["user-agent".into()],
                            ..Default::default()
                        })),
                        ..Default::default()
                    }),
                });
            }
        }
        // Runtime configuration is process-wide.
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["http_routes::axum_app", "--exact", "--nocapture"])
            .env(CHILD, "1")
            .env(
                "ENCORE_RUNTIME_CONFIG",
                encore_runtimecfg::encoding::encode_env_value(&config),
            )
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        let spans = std::mem::take(&mut *receiver.spans.lock().unwrap());
        assert_eq!(spans.len(), CASES.len(), "{spans:?}");
        for (i, &(request_method, path, query, _)) in CASES.iter().enumerate() {
            let case = format!(
                "schema={schema} {request_method} {path} query={}",
                !query.is_empty()
            );
            let trace_id = [i as u8 + 1; 16];
            let span = spans
                .iter()
                .find(|s| s.trace_id == trace_id)
                .unwrap_or_else(|| panic!("{case}: span not exported"));
            assert_eq!(span.kind, SpanKind::Server as i32, "{case}");
            assert_eq!(span.parent_span_id, [0xaa; 8], "{case}");
            let (name, method) = match (schema, request_method, path) {
                (true, "GET", ORDERS_PATH) => ("GET /orders/{schema_id}", "GET"),
                (true, "POST", GRAPHQL_PATH) => ("POST /graphql", "POST"),
                (true, "POST", GRPC_PATH) => ("POST /orders.Orders/Get", "POST"),
                (_, "BREW", _) => ("HTTP", "_OTHER"),
                _ => (request_method, request_method),
            };
            let mut expected = BTreeMap::from([("http.request.method", method)]);
            if request_method == "BREW" {
                expected.insert("http.request.method_original", "BREW");
            }
            if schema {
                let target = match (request_method, path) {
                    ("GET", ORDERS_PATH) => {
                        if !query.is_empty() {
                            expected.insert("url.query", "token=REDACTED");
                        }
                        Some(("/orders/{schema_id}", "/orders/REDACTED"))
                    }
                    ("POST", GRAPHQL_PATH) => Some(("/graphql", "/graphql")),
                    ("POST", GRPC_PATH) => Some(("/orders.Orders/Get", "/orders.Orders/Get")),
                    _ => None,
                };
                if let Some((route, url_path)) = target {
                    expected.insert("http.route", route);
                    expected.insert("url.path", url_path);
                    expected.insert("user_agent.original", "[REDACTED]");
                }
            }
            let attrs: BTreeMap<_, _> = span
                .attributes
                .iter()
                .map(|attr| {
                    let Some(Value::StringValue(value)) =
                        attr.value.as_ref().and_then(|v| v.value.as_ref())
                    else {
                        panic!("{case}: unexpected attribute {attr:?}");
                    };
                    (attr.key.as_str(), value.as_str())
                })
                .collect();
            println!("{case}: {} {attrs:?}", span.name);
            assert_eq!(span.name, name, "{case}");
            // Exact keys rule out fallback routes, response attributes, and rpc.*, graphql.*, encore.*.
            assert_eq!(attrs, expected, "{case}");
            assert_eq!(span.attributes.len(), expected.len(), "{case}");
        }
        let exported = format!("{spans:?}");
        assert!(
            !["synthetic", "query-secret", "agent-secret", "forged-route"]
                .iter()
                .any(|value| exported.contains(value))
        );
    }
}

#[test]
fn axum_app() {
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    std::thread::Builder::new()
        .name("main".into())
        .spawn(|| {
            encore::builder()
                .without_logging()
                .without_tracing()
                .start()
                .unwrap()
        })
        .unwrap()
        .join()
        .unwrap();
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let orders = get(|| async { "order-synthetic" });
        let missing_order = get(|| async { StatusCode::NOT_FOUND });
        let app = Router::new()
            .route("/orders/{id}", orders)
            .nest(
                "/shops/{shop}",
                Router::new().route("/orders/{id}", missing_order),
            )
            .route(GRAPHQL_PATH, post(graphql))
            .route(GRPC_PATH, post(grpc))
            .layer(middleware::from_fn(trace_request));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(async { stopped.await.unwrap() })
                .await
                .unwrap();
        });
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        for (i, &(method, path, query, status)) in CASES.iter().enumerate() {
            let trace_id = format!("{:02x}", i + 1).repeat(16);
            let traceparent = format!("00-{trace_id}-aaaaaaaaaaaaaaaa-01");
            if path == GRPC_PATH {
                tokio::time::timeout(Duration::from_secs(5), call_grpc(addr, &traceparent))
                    .await
                    .expect("gRPC request timed out");
                continue;
            }
            let request = client
                .request(
                    Method::from_bytes(method.as_bytes()).unwrap(),
                    format!("http://{addr}{path}{query}"),
                )
                .header("traceparent", traceparent)
                .header("user-agent", "agent-secret")
                .header("x-http-route", "/forged-route");
            let request = if path == GRAPHQL_PATH {
                request.json(&json!({"operationName": "GetOrder", "query": GRAPHQL_QUERY}))
            } else {
                request
            };
            let response = request.send().await.unwrap();
            assert_eq!(response.status(), status, "{method} {path}");
            if path == GRAPHQL_PATH {
                assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
                assert_eq!(
                    response.json::<Json>().await.unwrap(),
                    json!({"data": {"order": {"id": "order-synthetic"}}})
                );
            } else if (method, path) == ("GET", ORDERS_PATH) {
                assert_eq!(response.text().await.unwrap(), "order-synthetic");
            }
        }
        drop(client);
        stop.send(()).unwrap();
        server.await.unwrap();
        assert_eq!(encore::shutdown::drained().await.code(), 0);
    });
}

async fn graphql(headers: http::HeaderMap, body: Bytes) -> impl axum::response::IntoResponse {
    assert_eq!(headers[header::CONTENT_TYPE], "application/json");
    assert_eq!(
        serde_json::from_slice::<Json>(&body).unwrap(),
        json!({"operationName": "GetOrder", "query": GRAPHQL_QUERY})
    );
    (
        [(header::CONTENT_TYPE, "application/json")],
        r#"{"data":{"order":{"id":"order-synthetic"}}}"#,
    )
}

#[derive(Clone, Message)]
struct OrderId {
    #[prost(string, tag = "1")]
    id: String,
}

async fn grpc(request: Request) -> http::Response<Body> {
    struct GetOrder;
    impl tonic::server::UnaryService<OrderId> for GetOrder {
        type Response = OrderId;
        type Future = std::future::Ready<Result<tonic::Response<OrderId>, tonic::Status>>;

        fn call(&mut self, request: tonic::Request<OrderId>) -> Self::Future {
            assert_eq!(request.into_inner().id, "synthetic");
            std::future::ready(Ok(tonic::Response::new(OrderId {
                id: "order-synthetic".into(),
            })))
        }
    }

    assert_eq!(request.version(), Version::HTTP_2);
    assert_eq!(request.headers()[header::CONTENT_TYPE], "application/grpc");
    tonic::server::Grpc::new(tonic_prost::ProstCodec::default())
        .unary(GetOrder, request)
        .await
        .map(Body::new)
}

async fn call_grpc(addr: SocketAddr, traceparent: &str) {
    let socket = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (mut client, connection) = h2::client::handshake(socket).await.unwrap();
    let connection = tokio::spawn(connection);
    let request = http::Request::post(format!("http://{addr}{GRPC_PATH}"))
        .version(Version::HTTP_2)
        .header(header::CONTENT_TYPE, "application/grpc")
        .header(header::TE, "trailers")
        .header("traceparent", traceparent)
        .header("user-agent", "agent-secret")
        .header("x-http-route", "/forged-route")
        .body(())
        .unwrap();
    let (response, mut send) = client.send_request(request, false).unwrap();
    // Uncompressed gRPC frame containing protobuf field 1 ("synthetic").
    send.send_data(Bytes::from_static(b"\0\0\0\0\x0b\x0a\x09synthetic"), true)
        .unwrap();

    let response = response.await.unwrap();
    assert_eq!(response.version(), Version::HTTP_2);
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "application/grpc");
    assert!(!response.headers().contains_key("grpc-status"));
    let mut body = response.into_body();
    let mut data = Vec::new();
    while let Some(chunk) = body.data().await {
        data.extend_from_slice(&chunk.unwrap());
    }
    let trailers = body.trailers().await.unwrap().unwrap();
    assert_eq!(trailers["grpc-status"], "0");
    let (prefix, message) = data.split_at(5);
    assert_eq!(prefix[0], 0);
    assert_eq!(prefix[1..], (message.len() as u32).to_be_bytes());
    assert_eq!(OrderId::decode(message).unwrap().id, "order-synthetic");
    connection.abort();
}

async fn trace_request(request: Request, next: middleware::Next) -> axum::response::Response {
    use encore::opentelemetry::trace::FutureExt;

    let ctx = start_span(&request);
    let response = next.run(request).with_context(ctx.clone()).await;
    ctx.span().end();
    response
}
