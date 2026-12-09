//! The generated clients call a mock of the `catalog` service: each kind of
//! API, through the base URL Encore gives the service, carrying the trace
//! and Request Context of the context they are made in, and failing with the
//! `CallError` the answer means. A client given a base URL of its own calls
//! that, without either.

use std::convert::Infallible;
use std::future::IntoFuture;
use std::pin::Pin;
use std::sync::Mutex;
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use encore::ErrCode;
use encore::clients::generated::prost::Message as _;
use encore::clients::generated::prost_types;
use encore::clients::{ResponseInfo, Stream, UnlessNotFound};
use encore::opentelemetry::Context;
use encore::opentelemetry::trace::{
    FutureExt, SpanContext, SpanId, TraceContextExt, TraceFlags, TraceId, TraceState,
};
use encore::reqctx::Field;
use encore_clients_fixture::encore_gen::clients::catalog;
use encore_clients_fixture::encore_gen::clients::catalog::grpc::{
    ChatMessage, GetProductRequest, Product, UploadProductsResponse, WatchProductsRequest,
};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_stream::StreamExt as _;
use tonic::Status;
use tonic::server::{
    ClientStreamingService, Grpc, ServerStreamingService, StreamingService, UnaryService,
};
use tonic_prost::ProstCodec;

/// A request a mock received: which mock, its path and query, and headers.
#[derive(Debug, Clone)]
struct Received {
    mock: &'static str,
    uri: String,
    headers: HeaderMap,
}

static RECEIVED: Mutex<Vec<Received>> = Mutex::new(Vec::new());

/// The variables of the GraphQL requests the mocks received.
static VARIABLES: Mutex<Vec<Value>> = Mutex::new(Vec::new());

/// The avatars the mocks received.
static AVATARS: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());

/// The numbers of the unknown fields of each product uploaded with some.
static UNKNOWN_UPLOADED: Mutex<Vec<Vec<u32>>> = Mutex::new(Vec::new());

/// `google.rpc.Status`, which gRPC sends a status's details in.
#[derive(Clone, PartialEq, encore::clients::generated::prost::Message)]
#[prost(prost_path = "encore::clients::generated::prost")]
struct RpcStatus {
    #[prost(int32, tag = "1")]
    code: i32,
    #[prost(string, tag = "2")]
    message: String,
    #[prost(message, repeated, tag = "3")]
    details: Vec<prost_types::Any>,
}

/// The one request a mock received at `uri`.
fn received(mock: &str, uri: &str) -> Received {
    let got = RECEIVED.lock().unwrap();
    let matching: Vec<&Received> = got
        .iter()
        .filter(|r| r.mock == mock && r.uri == uri)
        .collect();
    assert_eq!(matching.len(), 1, "{mock} {uri}: {got:#?}");
    matching[0].clone()
}

const TRACE_ID: &str = "0af7651916cd43dd8448eb211c80319c";

static PLAN: Field<String> = Field::new("plan");

/// A request's context: a span with Encore's mark, and a field.
fn request_context() -> Context {
    let sc = SpanContext::new(
        TraceId::from_hex(TRACE_ID).unwrap(),
        SpanId::from_hex("b7ad6b7169203331").unwrap(),
        TraceFlags::SAMPLED,
        true,
        TraceState::from_key_value([("encore", "rc")]).unwrap(),
    );
    let cx = Context::new().with_remote_span_context(sc);
    PLAN.context_in(&cx, &"pro".to_string()).unwrap()
}

/// Whether a request carried the context of [`request_context`].
fn carried_context(r: &Received) -> bool {
    let trace = r
        .headers
        .get("traceparent")
        .is_some_and(|t| t.to_str().unwrap().contains(TRACE_ID));
    let field = r.headers.contains_key("x-encore-meta-ctx-plan");
    assert_eq!(trace, field, "{r:#?}");
    trace
}

/// Serves the mock of `catalog` at `/catalog` on `listener`, as `mock`.
fn serve(mock: &'static str, listener: TcpListener) {
    let app = app(mock);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
}

/// Serves the mock of `catalog`, as `mock`, on `listener` with TLS, with a
/// certificate for `localhost` that `ca` signs.
fn serve_tls(
    mock: &'static str,
    listener: TcpListener,
    ca: &rcgen::CertifiedIssuer<'static, rcgen::KeyPair>,
) {
    let mut params = rcgen::CertificateParams::new(vec!["localhost".to_string()]).unwrap();
    params.use_authority_key_identifier_extension = true;
    let key = rcgen::KeyPair::generate().unwrap();
    let cert = params.signed_by(&key, ca).unwrap();
    let identity = tonic::transport::Identity::from_pem(cert.pem(), key.serialize_pem());
    let server = tonic::transport::Server::builder()
        .tls_config(tonic::transport::ServerTlsConfig::new().identity(identity))
        .unwrap()
        .add_routes(tonic::service::Routes::from(app(mock)));
    let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
    tokio::spawn(async move { server.serve_with_incoming(incoming).await.unwrap() });
}

/// The mock of `catalog`, as `mock`; at `/proxied`, a proxy that answers
/// every request `502 Bad Gateway`.
fn app(mock: &'static str) -> Router {
    Router::new()
        .route("/catalog/users", get(list_users).post(create_user))
        .route("/catalog/users/{id}", get(get_user))
        .route(
            "/catalog/users/{id}/avatar",
            get(get_avatar).put(upload_avatar),
        )
        .route("/catalog/graphql", post(graphql))
        .nest_service(
            "/catalog/shop.v1.ProductService",
            tower::service_fn(|r| async { Ok::<_, Infallible>(products(r).await) }),
        )
        .route(
            "/proxied/{*rest}",
            post(|| async { (StatusCode::BAD_GATEWAY, "upstream down") }),
        )
        .layer(middleware::from_fn_with_state(mock, record))
}

async fn record(
    State(mock): State<&'static str>,
    req: axum::extract::Request,
    next: Next,
) -> Response {
    RECEIVED.lock().unwrap().push(Received {
        mock,
        uri: req.uri().to_string(),
        headers: req.headers().clone(),
    });
    next.run(req).await
}

fn user(id: i64, name: &str) -> Value {
    json!({ "createdAt": "2026-11-06T00:00:00Z", "id": id, "name": name, "status": "active" })
}

async fn list_users() -> Json<Value> {
    Json(json!({ "total": 1, "users": [user(1, "Ada")] }))
}

async fn create_user(Json(body): Json<Value>) -> (StatusCode, Json<Value>) {
    (
        StatusCode::CREATED,
        Json(user(2, body["name"].as_str().unwrap())),
    )
}

async fn get_user(Path(id): Path<i64>) -> Response {
    match id {
        404 => (
            StatusCode::NOT_FOUND,
            Json(json!({ "code": "not_found", "message": "no user 404", "details": null })),
        )
            .into_response(),
        502 => (StatusCode::BAD_GATEWAY, "upstream down").into_response(),
        // An error answer whose body stalls.
        503 => (StatusCode::SERVICE_UNAVAILABLE, stalled_body()).into_response(),
        // Slower than a client's timeout of 200ms, which a call can lift.
        997 => {
            tokio::time::sleep(Duration::from_millis(400)).await;
            Json(user(id, "Slow")).into_response()
        }
        999 => {
            tokio::time::sleep(Duration::from_secs(5)).await;
            Json(user(id, "Late")).into_response()
        }
        _ => Json(user(id, "Ada")).into_response(),
    }
}

async fn get_avatar(Path(id): Path<i64>) -> Response {
    let headers = [("content-type", "image/png")];
    if id != 998 {
        return (headers, &b"\x89PNG"[..]).into_response();
    }
    (headers, stalled_body()).into_response()
}

/// A body's start, then nothing for longer than any call waits.
fn stalled_body() -> axum::body::Body {
    let chunks = tokio_stream::iter([&b"\x89P"[..], b"NG"])
        .map(|c| Ok::<_, Infallible>(axum::body::Bytes::from_static(c)))
        .throttle(Duration::from_secs(5));
    axum::body::Body::from_stream(chunks)
}

async fn upload_avatar(headers: HeaderMap, body: axum::body::Bytes) -> StatusCode {
    assert_eq!(headers["content-type"], "image/png");
    AVATARS.lock().unwrap().push(body.to_vec());
    StatusCode::NO_CONTENT
}

async fn graphql(Json(body): Json<Value>) -> Json<Value> {
    let query = body["query"].as_str().unwrap();
    VARIABLES.lock().unwrap().push(body["variables"].clone());
    let me = json!({
        "id": "u1", "name": "Ada", "email": null, "role": "ADMIN",
        "joinedAt": "2026-11-06", "posts": [],
    });
    Json(if query.starts_with("query Me") {
        json!({ "data": { "me": me } })
    } else if query.starts_with("query Users") {
        json!({ "data": { "users": [me] } })
    } else if query.starts_with("query User(") {
        json!({ "data": { "user": null } })
    } else {
        json!({
            "data": null,
            "errors": [{ "message": "no user u9", "extensions": { "code": "NOT_FOUND" } }],
        })
    })
}

/// The mock's `shop.v1.ProductService`, by path within it.
async fn products(req: axum::extract::Request) -> Response {
    let path = req.uri().path().to_string();
    match path.as_str() {
        "/GetProduct" => Grpc::new(ProstCodec::<Product, GetProductRequest>::default())
            .unary(GetProduct, req)
            .await
            .into_response(),
        "/WatchProducts" => Grpc::new(ProstCodec::<Product, WatchProductsRequest>::default())
            .server_streaming(WatchProducts, req)
            .await
            .into_response(),
        "/UploadProducts" => Grpc::new(ProstCodec::<UploadProductsResponse, Product>::default())
            .client_streaming(UploadProducts, req)
            .await
            .into_response(),
        "/Chat" => Grpc::new(ProstCodec::<ChatMessage, ChatMessage>::default())
            .streaming(Chat, req)
            .await
            .into_response(),
        _ => Status::unimplemented(path)
            .into_http::<axum::body::Body>()
            .into_response(),
    }
}

type Answer<T> = Pin<Box<dyn Future<Output = Result<tonic::Response<T>, Status>> + Send>>;
type Messages<T> = Pin<Box<dyn Stream<Item = Result<T, Status>> + Send>>;

struct GetProduct;

impl UnaryService<GetProductRequest> for GetProduct {
    type Response = Product;
    type Future = Answer<Product>;

    fn call(&mut self, request: tonic::Request<GetProductRequest>) -> Self::Future {
        Box::pin(async move {
            let tenant = request
                .metadata()
                .get("x-tenant")
                .map(|t| t.to_str().unwrap().to_string());
            let id = request.into_inner().id;
            match id.as_str() {
                "missing" => Err(Status::not_found("no product missing")),
                "detailed" => {
                    let detail = Product {
                        id: "why".to_string(),
                        ..Default::default()
                    };
                    let details = RpcStatus {
                        code: tonic::Code::NotFound as i32,
                        message: "no product detailed".to_string(),
                        details: vec![prost_types::Any::from_msg(&detail).unwrap()],
                    };
                    Err(Status::with_details(
                        tonic::Code::NotFound,
                        "no product detailed",
                        details.encode_to_vec().into(),
                    ))
                }
                // A product from a newer schema, with a field 99 this one
                // lacks.
                "newer" => {
                    let mut newer = Product {
                        id,
                        ..Default::default()
                    }
                    .encode_to_vec();
                    newer.extend([0x9a, 0x06, 0x05]);
                    newer.extend(b"added");
                    Ok(tonic::Response::new(
                        Product::decode(newer.as_slice()).unwrap(),
                    ))
                }
                "slow" => {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    Err(Status::internal("too late"))
                }
                "meta" => {
                    let mut resp = tonic::Response::new(Product {
                        id,
                        display_name: tenant.unwrap_or_default(),
                        ..Default::default()
                    });
                    resp.metadata_mut()
                        .insert("x-grpc-initial", "hello".parse().unwrap());
                    Ok(resp)
                }
                "meta-err" => {
                    let mut st = Status::not_found("missing with meta");
                    st.metadata_mut()
                        .insert("x-grpc-err-meta", "boom".parse().unwrap());
                    Err(st)
                }
                _ => Ok(tonic::Response::new(Product {
                    id,
                    display_name: tenant.unwrap_or_default(),
                    ..Default::default()
                })),
            }
        })
    }
}

struct WatchProducts;

impl ServerStreamingService<WatchProductsRequest> for WatchProducts {
    type Response = Product;
    type ResponseStream = Messages<Product>;
    type Future = Answer<Messages<Product>>;

    fn call(&mut self, request: tonic::Request<WatchProductsRequest>) -> Self::Future {
        if request
            .get_ref()
            .ids
            .first()
            .is_some_and(|id| id == "stall")
        {
            // The first product, then nothing for longer than any call waits.
            let first = Product {
                id: "stall".to_string(),
                ..Default::default()
            };
            let products =
                tokio_stream::iter([Ok(first.clone()), Ok(first)]).throttle(Duration::from_secs(5));
            return Box::pin(async move {
                Ok(tonic::Response::new(Box::pin(products) as Messages<Product>))
            });
        }
        let products: Vec<Result<Product, Status>> = request
            .into_inner()
            .ids
            .into_iter()
            .map(|id| {
                Ok(Product {
                    id,
                    ..Default::default()
                })
            })
            .chain([Err(Status::aborted("watch ended"))])
            .collect();
        Box::pin(async move {
            let mut resp =
                tonic::Response::new(Box::pin(tokio_stream::iter(products)) as Messages<Product>);
            resp.metadata_mut()
                .insert("x-watch-initial", "stream-hdr".parse().unwrap());
            Ok(resp)
        })
    }
}

struct UploadProducts;

impl ClientStreamingService<Product> for UploadProducts {
    type Response = UploadProductsResponse;
    type Future = Answer<UploadProductsResponse>;

    fn call(&mut self, request: tonic::Request<tonic::Streaming<Product>>) -> Self::Future {
        Box::pin(async move {
            let mut products = request.into_inner();
            let mut count = 0;
            while let Some(product) = products.message().await? {
                if let Some(unknown) = &product.unknown_fields {
                    UNKNOWN_UPLOADED.lock().unwrap().push(unknown.numbers());
                }
                count += 1;
            }
            Ok(tonic::Response::new(UploadProductsResponse {
                count,
                ..Default::default()
            }))
        })
    }
}

struct Chat;

impl StreamingService<ChatMessage> for Chat {
    type Response = ChatMessage;
    type ResponseStream = Messages<ChatMessage>;
    type Future = Answer<Messages<ChatMessage>>;

    fn call(&mut self, request: tonic::Request<tonic::Streaming<ChatMessage>>) -> Self::Future {
        let echoed = request.into_inner().map(|m| {
            m.map(|m| ChatMessage {
                text: format!("echo {}", m.text),
                ..Default::default()
            })
        });
        Box::pin(async move {
            Ok(tonic::Response::new(
                Box::pin(echoed) as Messages<ChatMessage>
            ))
        })
    }
}

/// The messages of `items`, as a client stream.
struct Iter<I>(I);

impl<I: Iterator + Unpin> Stream for Iter<I> {
    type Item = I::Item;

    fn poll_next(mut self: Pin<&mut Self>, _: &mut TaskContext<'_>) -> Poll<Option<I::Item>> {
        Poll::Ready(self.0.next())
    }
}

/// One test, as it sets the process's runtime config before the runtime
/// reads it.
#[tokio::test(flavor = "multi_thread")]
async fn generated_clients_call_the_service() {
    let service = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let service_url = format!("http://{}", service.local_addr().unwrap());
    serve("service", service);
    let other = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let other_url = format!("http://{}/catalog", other.local_addr().unwrap());
    serve("other", other);
    // A service with TLS, whose certificate a CA of the test's own signs,
    // which the calls trust as the system's roots in `SSL_CERT_FILE`.
    let mut ca = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let ca = rcgen::CertifiedIssuer::self_signed(ca, rcgen::KeyPair::generate().unwrap()).unwrap();
    let ca_file = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("clients-ca-{}.pem", std::process::id()));
    std::fs::write(&ca_file, ca.pem()).unwrap();
    let tls = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tls_url = format!(
        "https://localhost:{}/catalog",
        tls.local_addr().unwrap().port()
    );

    let config = json!({
        "environment": {
            "app_id": "test-app", "app_slug": "test-app", "env_id": "test-env",
            "env_name": "test", "env_type": "development", "cloud": "local",
        },
        "deployment": {
            "deploy_id": "test-deploy",
            "hosted_services": [{"name": "orders"}],
            "service_discovery": {"services": {"catalog": {"base_url": format!("{service_url}/catalog")}}},
        },
    });
    // SAFETY: set before the runtime starts, and nothing else in this test
    // binary reads the environment concurrently.
    unsafe {
        std::env::set_var("ENCORE_RUNTIME_CONFIG", config.to_string());
        std::env::set_var("SSL_CERT_FILE", &ca_file);
    }

    // rustls has two crypto providers in this binary (this crate turns ring
    // on beside the SDK's aws-lc-rs, as an app with a dependency on it does,
    // and as the workspace's other crates do when it is built with them), so
    // it picks none itself, and tonic's TLS, client or server, panics without
    // one. The runtime installs aws-lc-rs's as it starts, which the first call
    // does: this one, to an https:// base URL nothing answers. The TLS mock is
    // served after it.
    assert!(rustls::crypto::CryptoProvider::get_default().is_none());
    let refused = catalog::grpc::Client::new()
        .base_url("https://127.0.0.1:1/catalog")
        .product_service()
        .get_product(GetProductRequest::default())
        .await
        .unwrap_err();
    assert_eq!(refused.code, ErrCode::Unavailable);
    assert!(rustls::crypto::CryptoProvider::get_default().is_some());
    serve_tls("tls", tls, &ca);

    async {
        openapi(&other_url).await;
        graphql_calls().await;
        grpc(&other_url).await;
        grpc_answers().await;
        grpc_transport(&service_url, &tls_url).await;
        response_info_calls(&service_url).await;
        unknown_service().await;
    }
    .with_context(request_context())
    .await;
}

async fn openapi(other_url: &str) {
    let user = catalog::openapi::get_user(7).await.unwrap();
    assert_eq!((user.id, user.name.as_str()), (7, "Ada"));
    // A call spawned carries the context of the code that made it, not the
    // spawned task's.
    let spawned = tokio::spawn(catalog::openapi::get_user(11).into_future())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(spawned.id, 11);
    assert!(carried_context(&received("service", "/catalog/users/11")));
    assert!(carried_context(&received("service", "/catalog/users/7")));

    let users = catalog::openapi::list_users()
        .limit(10)
        .status(catalog::openapi::Status::Suspended)
        .tags(vec!["a b".to_string(), "c".to_string()])
        .x_request_id("r1")
        .header("x-tenant", "t1")
        .await
        .unwrap();
    assert_eq!(users.total, 1);
    let list = received(
        "service",
        "/catalog/users?limit=10&status=suspended&tags=a+b&tags=c",
    );
    assert_eq!(list.headers["x-request-id"], "r1");
    assert_eq!(list.headers["x-tenant"], "t1");

    let created = catalog::openapi::create_user(catalog::openapi::CreateUserRequest {
        name: "Grace".to_string(),
        email: None,
        status: None,
    })
    .await
    .unwrap();
    assert_eq!((created.id, created.name.as_str()), (2, "Grace"));

    catalog::openapi::upload_avatar(2, b"png".to_vec())
        .await
        .unwrap();
    assert_eq!(*AVATARS.lock().unwrap(), [b"png".to_vec()]);
    let avatar = catalog::openapi::get_avatar(2).await.unwrap();
    assert_eq!(avatar, b"\x89PNG");
    // A timeout while the body arrives.
    let err = catalog::openapi::get_avatar(998)
        .timeout(Duration::from_millis(200))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrCode::DeadlineExceeded, "{err}");

    // Encore's error body, and an answer without one.
    let err = catalog::openapi::get_user(404).await.unwrap_err();
    assert_eq!((err.code, err.status), (ErrCode::NotFound, 404));
    assert_eq!(err.message, "no user 404");
    // An error answer has no error of its own; a call with no answer keeps
    // reqwest's.
    assert!(std::error::Error::source(&err).is_none());
    assert_eq!(encore::Error::from(err).code, ErrCode::NotFound);
    // Not found as None, for a call for something that may not be there.
    let user = catalog::openapi::get_user(404).await.unless_not_found();
    assert!(matches!(user, Ok(None)), "{user:?}");
    let err = catalog::openapi::get_user(502)
        .await
        .unless_not_found()
        .unwrap_err();
    assert_eq!(err.code, ErrCode::Unavailable);
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let nowhere = format!("http://{}/catalog", closed.local_addr().unwrap());
    drop(closed);
    let err = catalog::openapi::Client::new()
        .base_url(&nowhere)
        .get_user(1)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrCode::Unavailable, "{err}");
    // No answer, so no status.
    assert_eq!(err.status, 0);
    let source = std::error::Error::source(&err).expect("the error it failed with");
    assert!(
        source
            .downcast_ref::<encore::clients::reqwest::Error>()
            .is_some(),
        "{source:?}"
    );
    // Its message names the URL, but not the query, which may hold secrets.
    let err = catalog::openapi::Client::new()
        .base_url(&nowhere)
        .search("s3cret")
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrCode::Unavailable, "{err}");
    assert!(err.message.starts_with(&format!("GET {nowhere}/")), "{err}");
    assert!(
        !format!("{err} {:?}", std::error::Error::source(&err)).contains("s3cret"),
        "{err}"
    );
    let err = catalog::openapi::get_user(502).await.unwrap_err();
    assert_eq!((err.code, err.status), (ErrCode::Unavailable, 502));
    assert_eq!(err.message, "upstream down");
    // A timeout while an error's body arrives.
    let err = catalog::openapi::get_user(503)
        .timeout(Duration::from_millis(200))
        .await
        .unwrap_err();
    assert_eq!(
        (err.code, err.status),
        (ErrCode::DeadlineExceeded, 503),
        "{err}"
    );

    // A call's timeout, and a client's.
    let err = catalog::openapi::get_user(999)
        .timeout(Duration::from_millis(200))
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrCode::DeadlineExceeded, "{err}");
    let slow = catalog::openapi::Client::new().timeout(Duration::from_millis(200));
    let err = slow.get_user(999).await.unwrap_err();
    assert_eq!(err.code, ErrCode::DeadlineExceeded, "{err}");
    // A call can lift its client's timeout, and one too long to end is none.
    slow.get_user(997).no_timeout().await.unwrap();
    slow.get_user(997).timeout(Duration::MAX).await.unwrap();

    // A client's headers, under a call's.
    let client = catalog::openapi::Client::new()
        .header("x-tenant", "client")
        .header("x-client", "yes");
    client.get_user(8).header("x-tenant", "call").await.unwrap();
    let got = received("service", "/catalog/users/8");
    assert_eq!(got.headers["x-tenant"], "call");
    assert_eq!(got.headers["x-client"], "yes");

    // A base URL of the caller's gets no context.
    let mock = catalog::openapi::Client::new().base_url(other_url);
    mock.get_user(9).await.unwrap();
    assert!(!carried_context(&received("other", "/catalog/users/9")));
}

async fn graphql_calls() {
    let me = catalog::storefront::me().await.unwrap();
    assert_eq!(
        (me.me.id.as_str(), me.me.role),
        ("u1", catalog::storefront::Role::Admin)
    );
    let users = catalog::storefront::users().first(5).await.unwrap();
    assert_eq!(users.users.len(), 1);
    // A nullable field in the result struct.
    assert!(
        catalog::storefront::user("u2")
            .await
            .unwrap()
            .user
            .is_none()
    );
    // Unset arguments are left out of the variables.
    let variables = VARIABLES.lock().unwrap().clone();
    assert_eq!(variables[1], json!({ "first": 5 }));
    assert_eq!(variables[2], json!({ "id": "u2" }));
    assert!(
        RECEIVED
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.uri == "/catalog/graphql")
            .all(carried_context)
    );

    // Raw execute escape hatch
    let raw: serde_json::Value = catalog::storefront::execute("query Me { me { id name } }")
        .await
        .unwrap();
    assert_eq!(raw["me"]["id"], "u1");

    let err = catalog::storefront::set_role("u9", catalog::storefront::Role::Member)
        .await
        .unwrap_err();
    assert_eq!((err.code, err.status), (ErrCode::NotFound, 404));
    assert_eq!(err.message, "no user u9");
    assert_eq!(err.graphql_errors.len(), 1);
}

async fn grpc(other_url: &str) {
    let product = catalog::grpc::product_service::get_product(GetProductRequest {
        id: "p1".to_string(),
        ..Default::default()
    })
    .header("x-tenant", "t1")
    .await
    .unwrap();
    assert_eq!(
        (product.id.as_str(), product.display_name.as_str()),
        ("p1", "t1")
    );
    let path = "/catalog/shop.v1.ProductService/GetProduct";
    let got = RECEIVED.lock().unwrap().clone();
    let calls: Vec<&Received> = got
        .iter()
        .filter(|r| r.mock == "service" && r.uri.ends_with(path))
        .collect();
    assert_eq!(calls.len(), 1, "{got:#?}");
    assert!(carried_context(calls[0]));

    let err = catalog::grpc::product_service::get_product(GetProductRequest {
        id: "missing".to_string(),
        ..Default::default()
    })
    .await
    .unwrap_err();
    assert_eq!((err.code, err.status), (ErrCode::NotFound, 404));
    assert_eq!(err.message, "no product missing");
    let status = std::error::Error::source(&err).and_then(|s| s.downcast_ref::<Status>());
    assert_eq!(status.map(Status::code), Some(tonic::Code::NotFound));

    // A spawned call carries the context of the code that made it.
    let spawned = tokio::spawn(
        catalog::grpc::product_service::get_product(GetProductRequest {
            id: "p3".to_string(),
            ..Default::default()
        })
        .header("x-call", "spawned")
        .into_future(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(spawned.id, "p3");
    let got = RECEIVED.lock().unwrap().clone();
    let spawned_call = got
        .iter()
        .find(|r| r.headers.get("x-call").is_some_and(|v| v == "spawned"))
        .expect("the spawned call");
    assert!(carried_context(spawned_call));

    let err = catalog::grpc::Client::new()
        .timeout(Duration::from_millis(200))
        .product_service()
        .get_product(GetProductRequest {
            id: "slow".to_string(),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrCode::DeadlineExceeded, "{err}");

    // A stream of answers, ending with the call's error.
    let mut watch = catalog::grpc::product_service::watch_products(WatchProductsRequest {
        ids: vec!["a".to_string(), "b".to_string()],
        ..Default::default()
    })
    .await
    .unwrap();
    assert_eq!(watch.message().await.unwrap().unwrap().id, "a");
    assert_eq!(watch.message().await.unwrap().unwrap().id, "b");
    let err = watch.message().await.unwrap_err();
    assert_eq!(
        (err.code, err.message.as_str()),
        (ErrCode::Aborted, "watch ended")
    );

    let products = (0..3).map(|i| Product {
        id: i.to_string(),
        ..Default::default()
    });
    let uploaded = catalog::grpc::product_service::upload_products(Iter(products))
        .await
        .unwrap();
    assert_eq!(uploaded.count, 3);

    let messages = ["hi", "there"].map(|text| ChatMessage {
        text: text.to_string(),
        ..Default::default()
    });
    let chat = catalog::grpc::product_service::chat(Iter(messages.into_iter()))
        .await
        .unwrap();
    let echoed: Vec<String> = chat.map(|m| m.unwrap().text).collect().await;
    assert_eq!(echoed, ["echo hi", "echo there"]);

    // A base URL of the caller's gets no context.
    catalog::grpc::Client::new()
        .base_url(other_url)
        .product_service()
        .get_product(GetProductRequest {
            id: "p2".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
    let got = RECEIVED.lock().unwrap().clone();
    let other: Vec<&Received> = got
        .iter()
        .filter(|r| r.mock == "other" && r.uri.ends_with(path))
        .collect();
    assert_eq!(other.len(), 1, "{got:#?}");
    assert!(!carried_context(other[0]));
}

/// What a gRPC service answers reaches the caller whole: a status's
/// details, a newer schema's fields, binary metadata.
async fn grpc_answers() {
    let err = catalog::grpc::product_service::get_product(GetProductRequest {
        id: "detailed".to_string(),
        ..Default::default()
    })
    .await
    .unwrap_err();
    assert_eq!((err.code, err.status), (ErrCode::NotFound, 404));
    assert_eq!(err.grpc_details.len(), 1, "{err:?}");
    let detail: Product = err.grpc_details[0].to_msg().unwrap();
    assert_eq!(detail.id, "why");

    // Fields a newer schema added are sent on with the message.
    let newer = catalog::grpc::product_service::get_product(GetProductRequest {
        id: "newer".to_string(),
        ..Default::default()
    })
    .await
    .unwrap();
    let unknown = newer.unknown_fields.as_ref().map(|u| u.numbers());
    assert_eq!(unknown, Some(vec![99]));
    catalog::grpc::product_service::upload_products(Iter([newer].into_iter()))
        .await
        .unwrap();
    assert_eq!(*UNKNOWN_UPLOADED.lock().unwrap(), [vec![99]]);

    // Binary metadata, base64 as gRPC sends it.
    catalog::grpc::product_service::get_product(GetProductRequest {
        id: "binary".to_string(),
        ..Default::default()
    })
    .header("x-trace-bin", "AP8Q")
    .await
    .unwrap();
    let got = RECEIVED.lock().unwrap().clone();
    let binary = got
        .iter()
        .find(|r| r.headers.contains_key("x-trace-bin"))
        .expect("the call with binary metadata");
    assert_eq!(binary.headers["x-trace-bin"], "AP8Q");
    let err = catalog::grpc::product_service::get_product(GetProductRequest::default())
        .header("x-trace-bin", "not base64!")
        .await
        .unwrap_err();
    assert_eq!((err.code, err.status), (ErrCode::InvalidArgument, 0));
}

/// A gRPC call goes over TLS to an `https://` URL, and never in the clear;
/// its timeout covers it whole; and one that got no answer, or no gRPC
/// answer, fails with what that means.
async fn grpc_transport(service_url: &str, tls_url: &str) {
    let client = |base: &str| catalog::grpc::Client::new().base_url(base);
    let get = |id: &str| GetProductRequest {
        id: id.to_string(),
        ..Default::default()
    };

    let product = client(tls_url)
        .product_service()
        .get_product(get("p-tls"))
        .await
        .unwrap();
    assert_eq!(product.id, "p-tls");

    // A host whose TLS handshake never ends: the call's timeout covers
    // connecting, and what it sent is TLS's.
    let (silent, first_bytes) = listen(|mut conn, first| async move {
        use tokio::io::AsyncReadExt as _;
        let mut buf = [0; 16];
        let n = conn.read(&mut buf).await.unwrap_or(0);
        let _ = first.send(buf[..n].to_vec());
        tokio::time::sleep(Duration::from_secs(30)).await;
    })
    .await;
    let start = std::time::Instant::now();
    let err = client(&format!("https://localhost:{}", silent.port()))
        .product_service()
        .get_product(get("p"))
        .timeout(Duration::from_millis(300))
        .await
        .unwrap_err();
    assert_eq!(
        (err.code, err.status),
        (ErrCode::DeadlineExceeded, 0),
        "{err}"
    );
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "{:?}",
        start.elapsed()
    );
    let first = first_bytes.await.unwrap();
    assert_eq!(first.first(), Some(&0x16), "not a TLS handshake: {first:?}");

    // A stream whose next message does not come by the deadline.
    let start = std::time::Instant::now();
    let mut watch = client(&format!("{service_url}/catalog"))
        .product_service()
        .watch_products(WatchProductsRequest {
            ids: vec!["stall".to_string()],
            ..Default::default()
        })
        .timeout(Duration::from_millis(300))
        .await
        .unwrap();
    assert_eq!(watch.message().await.unwrap().unwrap().id, "stall");
    let err = watch.message().await.unwrap_err();
    assert_eq!(err.code, ErrCode::DeadlineExceeded, "{err}");
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "{:?}",
        start.elapsed()
    );
    assert!(watch.message().await.unwrap().is_none());

    // No answer: the connection reset, or a peer speaking HTTP/1.1.
    let (reset, _) = listen(|conn, _| async move {
        let _ = conn.set_zero_linger();
    })
    .await;
    let (http1, _) = listen(|mut conn, _| async move {
        use tokio::io::AsyncWriteExt as _;
        let _ = conn
            .write_all(b"HTTP/1.1 400 Bad Request\r\ncontent-length: 0\r\n\r\n")
            .await;
    })
    .await;
    for addr in [reset, http1] {
        let err = client(&format!("http://{addr}"))
            .product_service()
            .get_product(get("p"))
            .timeout(Duration::from_secs(5))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code, err.status),
            (ErrCode::Unavailable, 0),
            "{addr}: {err}"
        );
    }

    // An HTTP answer that is no gRPC one, as a proxy's: the code gRPC gives
    // its status, which it keeps, and its text.
    let err = client(&format!("{service_url}/proxied"))
        .product_service()
        .get_product(get("p"))
        .await
        .unwrap_err();
    assert_eq!(
        (err.code, err.status, err.message.as_str()),
        (ErrCode::Unavailable, 502, "upstream down"),
        "{err}"
    );
}

/// A listener serving each connection with `serve`, which may send what it
/// read on the first: its address, and that.
async fn listen<F, Fut>(
    serve: F,
) -> (
    std::net::SocketAddr,
    tokio::sync::oneshot::Receiver<Vec<u8>>,
)
where
    F: Fn(tokio::net::TcpStream, tokio::sync::oneshot::Sender<Vec<u8>>) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let mut tx = Some(tx);
        while let Ok((conn, _)) = listener.accept().await {
            let first = tx
                .take()
                .unwrap_or_else(|| tokio::sync::oneshot::channel().0);
            tokio::spawn(serve(conn, first));
        }
    });
    (addr, rx)
}

/// A call's `.response_info(&mut info)` captures HTTP status, headers, and
/// trailers across OpenAPI, GraphQL, and gRPC (unary, error, and streaming),
/// drops the borrow immediately (so futures remain `'static`), and resets on reuse.
async fn response_info_calls(service_url: &str) {
    let mut info = ResponseInfo::new();

    // OpenAPI 201 Created
    let created = catalog::openapi::create_user(catalog::openapi::CreateUserRequest {
        name: "Lin".to_string(),
        email: None,
        status: None,
    })
    .response_info(&mut info)
    .await
    .unwrap();
    assert_eq!(created.name, "Lin");
    assert_eq!(info.status(), 201);
    assert!(
        info.headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .contains("application/json")
    );

    // OpenAPI 404 error still populates ResponseInfo and resets previous state
    let err = catalog::openapi::get_user(404)
        .response_info(&mut info)
        .await
        .unwrap_err();
    assert_eq!(err.code, ErrCode::NotFound);
    assert_eq!(info.status(), 404);

    // Borrow is dropped immediately, so tokio::spawn stays 'static
    let fut = catalog::openapi::get_user(7)
        .response_info(&mut info)
        .into_future();
    let spawned = tokio::spawn(fut).await.unwrap().unwrap();
    assert_eq!(spawned.id, 7);
    assert_eq!(info.status(), 200);

    // GraphQL success, raw execute & GraphQL error
    let me = catalog::storefront::me()
        .response_info(&mut info)
        .await
        .unwrap();
    assert_eq!(me.me.id, "u1");
    assert_eq!(info.status(), 200);

    let raw: serde_json::Value = catalog::storefront::execute("query Me { me { id } }")
        .response_info(&mut info)
        .await
        .unwrap();
    assert_eq!(raw["me"]["id"], "u1");
    assert_eq!(info.status(), 200);

    let gql_err = catalog::storefront::set_role("u9", catalog::storefront::Role::Member)
        .response_info(&mut info)
        .await
        .unwrap_err();
    assert_eq!(gql_err.code, ErrCode::NotFound);
    assert_eq!(info.status(), 200);

    // gRPC unary success: headers and trailers are captured separately
    let product = catalog::grpc::product_service::get_product(GetProductRequest {
        id: "meta".to_string(),
        ..Default::default()
    })
    .response_info(&mut info)
    .await
    .unwrap();
    assert_eq!(product.id, "meta");
    assert_eq!(info.status(), 200);
    assert_eq!(info.headers().get("x-grpc-initial").unwrap(), "hello");
    assert!(info.headers().get("grpc-status").is_none());
    assert_eq!(info.trailers().get("grpc-status").unwrap(), "0");

    // gRPC unary trailers-only error
    let grpc_err = catalog::grpc::product_service::get_product(GetProductRequest {
        id: "meta-err".to_string(),
        ..Default::default()
    })
    .response_info(&mut info)
    .await
    .unwrap_err();
    assert_eq!(grpc_err.code, ErrCode::NotFound);
    assert_eq!(info.status(), 200);
    assert_eq!(info.headers().get("x-grpc-err-meta").unwrap(), "boom");
    assert!(info.trailers().is_empty());

    // gRPC server stream: initial headers visible before stream ends, trailers after
    let mut watch = catalog::grpc::product_service::watch_products(WatchProductsRequest {
        ids: vec!["p1".to_string()],
        ..Default::default()
    })
    .response_info(&mut info)
    .await
    .unwrap();
    assert_eq!(info.status(), 200);
    assert_eq!(info.headers().get("x-watch-initial").unwrap(), "stream-hdr");
    assert!(info.trailers().is_empty());
    assert_eq!(watch.message().await.unwrap().unwrap().id, "p1");
    let stream_err = watch.message().await.unwrap_err();
    assert_eq!(stream_err.code, ErrCode::Aborted);
    assert_eq!(info.trailers().get("grpc-status").unwrap(), "10");

    // Non-gRPC 502 proxy answer still captures HTTP status
    let proxy_err = catalog::grpc::Client::new()
        .base_url(format!("{service_url}/proxied"))
        .product_service()
        .get_product(GetProductRequest {
            id: "p".to_string(),
            ..Default::default()
        })
        .response_info(&mut info)
        .await
        .unwrap_err();
    assert_eq!(proxy_err.code, ErrCode::Unavailable);
    assert_eq!(info.status(), 502);
    assert!(info.trailers().is_empty());
}

/// A call to a service the runtime knows no address for panics, as
/// `env::service` does: Encore gives a service every service it has clients
/// of.
async fn unknown_service() {
    use encore::clients::generated::{Settings, http::Call};

    static GHOST: encore::clients::ServiceClient = encore::clients::ServiceClient::new("ghost");
    let joined = tokio::spawn(async {
        let none = Settings::new();
        Call::new(
            &GHOST,
            &none,
            &none,
            encore::clients::reqwest::Method::GET,
            "/x",
        )
        .send()
        .await
        .map(|_| ())
    })
    .await;
    let panic = joined.expect_err("the call panics").into_panic();
    let message = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .unwrap_or_default();
    assert!(message.contains("\"ghost\""), "{message}");
}
