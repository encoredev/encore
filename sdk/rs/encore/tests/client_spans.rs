use std::convert::Infallible;
use std::future::{Future as _, IntoFuture};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, SystemTime};

use axum::body::Body;
use encore::clients::generated::{Settings, http as generated};
use encore::clients::{self, ServerStreaming, Unary};
use encore::opentelemetry::Context;
use encore::opentelemetry::trace::{FutureExt, Span as _, TraceContextExt, Tracer as _};
use encore::reqctx::Field;
use encore_runtimecfg::pb;
use encore_telemetry::otlp::collector::trace::v1::trace_service_server::{
    TraceService, TraceServiceServer,
};
use encore_telemetry::otlp::collector::trace::v1::{
    ExportTraceServiceRequest, ExportTraceServiceResponse,
};
use encore_telemetry::otlp::trace::v1::{Span, span::SpanKind, status::StatusCode};
use encore_telemetry::testing::{i64_attr, span_id, str_attr, trace_id};
use http::{HeaderMap, Method, Response};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};
use tower_layer::Layer;
use tower_service::Service;

#[tokio::test]
async fn service_clients_export_caller_owned_spans() {
    tokio::time::timeout(Duration::from_secs(10), exercise_clients())
        .await
        .unwrap();
}

async fn exercise_clients() {
    let (collector, endpoint) = collector().await;
    let (upstream, mut seen) = peer().await;
    let (external, mut external_seen) = peer().await;
    configure(&endpoint, &upstream);

    static PEER: clients::ServiceClient = clients::ServiceClient::new("catalog");
    const INBOUND: &str = "00-11111111111111111111111111111111-2222222222222222-01";
    const EXPLICIT: &str = "00-33333333333333333333333333333333-4444444444444444-01";
    const UNSAMPLED: &str = "00-55555555555555555555555555555555-6666666666666666-00";
    const STATE: &str = "encore=rc,vendor=1";
    let settings = Settings::new();
    let parent = encore::telemetry::parse_traceparent(INBOUND, Some(STATE)).unwrap();
    let caller = encore::telemetry::tracer("caller").start_with_context(
        "calling service",
        &Context::new().with_remote_span_context(parent),
    );
    let caller_id = caller.span_context().span_id();
    static PLAN: Field<String> = Field::new("plan");
    let cx = PLAN
        .context_in(&Context::new().with_span(caller), &"pro".to_string())
        .unwrap();
    let unsampled = encore::telemetry::parse_traceparent(UNSAMPLED, Some(STATE)).unwrap();
    PEER.get("/")
        .send()
        .with_context(Context::new().with_remote_span_context(unsampled))
        .await
        .unwrap();
    assert_eq!(seen.recv().await.unwrap().0["traceparent"], UNSAMPLED);
    PEER.get("/").send().await.unwrap();
    assert!(!seen.recv().await.unwrap().0.contains_key("traceparent"));

    let (expected, stream, still_open) = async {
        let mut expected = Vec::new();

        PEER.get("/redirect").send().await.unwrap();
        let sent = seen.recv().await.unwrap().0;
        let final_hop = seen.recv().await.unwrap().0;
        assert_eq!(sent["traceparent"], final_hop["traceparent"]);
        expected.push((sent, "GET", Some(200), false));

        let error = generated::Call::new(
            &PEER,
            &settings,
            &settings,
            Method::GET,
            "/missing?private=1",
        )
        .header("x-private", "synthetic-header")
        .send()
        .await
        .unwrap_err();
        assert_eq!(error.status, 404);
        expected.push((seen.recv().await.unwrap().0, "GET", Some(404), true));

        let response = PEER.get("/invalid-status").send().await.unwrap();
        assert_eq!(response.status().as_u16(), 600);
        expected.push((seen.recv().await.unwrap().0, "GET", None, false));

        let result: i32 = generated::graphql(
            &PEER,
            &settings,
            &settings,
            "/graphql",
            "{ result }",
            generated::Variables::new(),
            "result",
        )
        .await
        .unwrap();
        assert_eq!(result, 42);
        expected.push((seen.recv().await.unwrap().0, "POST", Some(200), false));

        let failed = PEER
            .get("/slow")
            .timeout(Duration::from_millis(200))
            .send()
            .await
            .unwrap_err();
        assert!(failed.is_timeout());
        expected.push((seen.recv().await.unwrap().0, "GET", None, true));

        let billing = encore::env::service("billing").url.as_str();
        let mut http = clients::PropagateLayer.layer(axum::Router::new().fallback(
            |request: http::Request<Body>| async move {
                let mut response = Response::new(Body::empty());
                *response.headers_mut() = request.headers().clone();
                response
            },
        ));
        for override_service in [false, true] {
            let mut request = http::Request::builder().uri(format!("{billing}/invoices"));
            if override_service {
                request = request.header("x-encore-service", "catalog");
            }
            let response = http
                .call(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            if override_service {
                assert_eq!(response.headers()["x-encore-service"], "catalog");
            }
            expected.push((response.headers().clone(), "GET", Some(200), false));
        }

        PEER.get(&external).send().await.unwrap();
        assert!(
            !external_seen
                .recv()
                .await
                .unwrap()
                .0
                .contains_key("traceparent")
        );
        PEER.get("/")
            .header("traceparent", EXPLICIT)
            .header("tracestate", "vendor=2")
            .send()
            .await
            .unwrap();
        let explicit = seen.recv().await.unwrap().0;
        assert_eq!(explicit["traceparent"], EXPLICIT);
        assert_eq!(explicit["tracestate"], "vendor=2");

        // A manually layered channel reports HTTP 200 despite the gRPC error.
        let channel = tonic::transport::Endpoint::from_shared(billing.to_owned())
            .unwrap()
            .connect_lazy();
        let mut grpc = tonic::client::Grpc::with_origin(
            clients::PropagateLayer.layer(channel),
            billing.parse().unwrap(),
        );
        grpc.ready().await.unwrap();
        let failed = grpc
            .unary(
                tonic::Request::new(()),
                http::uri::PathAndQuery::from_static("/test.Catalog/Denied"),
                tonic_prost::ProstCodec::<(), ()>::default(),
            )
            .await
            .unwrap_err();
        assert_eq!(failed.code(), tonic::Code::PermissionDenied);
        expected.push((seen.recv().await.unwrap().0, "POST", Some(200), false));

        let unary = |path| Unary::<(), ()>::new(&PEER, &settings, path, ());
        let failed = unary("/test.Catalog/Denied").await.unwrap_err();
        assert_eq!(failed.code, encore::ErrCode::PermissionDenied);
        let sent = seen.recv().await.unwrap().0;
        assert_eq!(sent["x-encore-meta-ctx-plan"], "InBybyI");
        expected.push((sent, "test.Catalog/Denied", Some(7), true));
        let override_settings = Settings::new().base_url(billing);
        let failed = Unary::<(), ()>::new(&PEER, &override_settings, "/test.Catalog/Denied", ())
            .await
            .unwrap_err();
        assert_eq!(failed.code, encore::ErrCode::PermissionDenied);
        expected.push((
            seen.recv().await.unwrap().0,
            "test.Catalog/Denied",
            Some(7),
            true,
        ));

        let malformed = unary("/test.Catalog/Malformed").await.unwrap_err();
        assert_eq!(malformed.code, encore::ErrCode::Unknown);
        expected.push((
            seen.recv().await.unwrap().0,
            "test.Catalog/Malformed",
            None,
            true,
        ));
        unary("/test.Catalog/Denied")
            .header("traceparent", EXPLICIT)
            .await
            .unwrap_err();
        assert_eq!(seen.recv().await.unwrap().0["traceparent"], EXPLICIT);
        let external_settings = Settings::new().base_url(&external);
        Unary::<(), ()>::new(&PEER, &external_settings, "/test.Catalog/Denied", ())
            .await
            .unwrap_err();
        assert!(
            !external_seen
                .recv()
                .await
                .unwrap()
                .0
                .contains_key("traceparent")
        );

        let request = unary("/slow");
        let mut pending = Box::pin(request.into_future());
        let sent = tokio::select! {
            result = &mut pending => panic!("expected a pending call, got {result:?}"),
            request = seen.recv() => request.unwrap().0,
        };
        drop(pending);
        expected.push((sent, "gRPC", None, false));

        let empty = ServerStreaming::<(), ()>::new(&PEER, &settings, "/test.Catalog/Empty", ());
        drop(empty.await.unwrap());
        expected.push((
            seen.recv().await.unwrap().0,
            "test.Catalog/Empty",
            Some(0),
            false,
        ));

        let streaming =
            || ServerStreaming::<(), ()>::new(&PEER, &settings, "/test.Catalog/Watch", ());
        let mut stream = streaming().await.unwrap();
        let (sent, trailers) = seen.recv().await.unwrap();
        assert_eq!(stream.message().await.unwrap(), Some(()));
        // Leave the stream open after headers and a message. Its end must be later.
        tokio::time::sleep(Duration::from_millis(20)).await;
        let still_open = unix_nanos();
        trailers.unwrap().send(()).unwrap();
        assert_eq!(stream.message().await.unwrap(), None);
        expected.push((sent, "test.Catalog/Watch", Some(0), false));

        let mut cancelled = streaming().timeout(Duration::from_secs(60)).await.unwrap();
        let (sent, _trailers) = seen.recv().await.unwrap();
        assert_eq!(cancelled.message().await.unwrap(), Some(()));
        drop(cancelled);
        expected.push((sent, "test.Catalog/Watch", None, false));

        let timeout = Duration::from_secs(1);
        let mut expired = streaming().timeout(timeout).await.unwrap();
        let (sent, _trailers) = seen.recv().await.unwrap();
        assert_eq!(expired.message().await.unwrap(), Some(()));
        // The deadline began before the first message; leave the stream unpolled past it.
        tokio::time::sleep(timeout).await;
        drop(expired);
        expected.push((sent, "test.Catalog/Watch", None, true));
        (expected, stream, still_open)
    }
    .with_context(cx.clone())
    .await;

    cx.span().end();
    assert_eq!(encore::shutdown::drained().await.code(), 0);
    // Keep the exhausted stream alive until after the export.
    drop(stream);
    let exported = collector.0.lock().unwrap();
    let spans: Vec<_> = exported
        .iter()
        .filter(|(_, s)| s.kind == SpanKind::Client as i32)
        .collect();
    // The wire span for each call accounts for every exported client span.
    assert_eq!(spans.len(), expected.len(), "{exported:#?}");
    assert!(
        exported
            .iter()
            .any(|(_, span)| span.name == "calling service" && span_id(span) == caller_id)
    );
    for (headers, name, status, failed) in expected {
        assert_eq!(headers["tracestate"], STATE);
        let wire =
            encore::telemetry::parse_traceparent(headers["traceparent"].to_str().unwrap(), None)
                .unwrap();
        let (scope, span) = spans
            .iter()
            .copied()
            .find(|(_, span)| span_id(span) == wire.span_id())
            .unwrap_or_else(|| panic!("no span for {name} with wire context {wire:?}"));
        assert_eq!(scope, "encore.sdk");
        assert_eq!(span.parent_span_id, caller_id.to_bytes());
        assert_eq!(trace_id(span), wire.trace_id());
        assert_eq!(span.name, name);
        let outcome = if failed {
            StatusCode::Error
        } else {
            StatusCode::Unset
        };
        assert_eq!(
            span.status
                .as_ref()
                .map_or(StatusCode::Unset as i32, |s| s.code),
            outcome as i32,
            "{name}"
        );
        assert!(span.events.is_empty());
        if matches!(name, "GET" | "POST") {
            assert_eq!(str_attr(span, "http.request.method"), Some(name));
            assert_eq!(i64_attr(span, "http.response.status_code"), status);
            assert_eq!(
                span.attributes.len(),
                1 + usize::from(status.is_some()),
                "{span:?}"
            );
        } else {
            assert_eq!(i64_attr(span, "encore.grpc.status_code"), status, "{name}");
            assert_eq!(
                span.attributes.len(),
                usize::from(status.is_some()),
                "{span:?}"
            );
        }
        if name == "test.Catalog/Watch" && status == Some(0) {
            assert!(span.end_time_unix_nano >= still_open);
        }
    }
}

fn unix_nanos() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap()
        .as_nanos()
        .try_into()
        .unwrap()
}

async fn peer() -> (
    String,
    mpsc::UnboundedReceiver<(HeaderMap, Option<oneshot::Sender<()>>)>,
) {
    let (record, seen) = mpsc::unbounded_channel();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let router = axum::Router::new().fallback(move |request: http::Request<Body>| {
        let record = record.clone();
        async move {
            let (trailers, rx) = oneshot::channel();
            let path = request.uri().path();
            let path = path
                .strip_prefix("/catalog")
                .or_else(|| path.strip_prefix("/billing"))
                .unwrap_or(path);
            record
                .send((
                    request.headers().clone(),
                    (path == "/test.Catalog/Watch").then_some(trailers),
                ))
                .unwrap();
            match path {
                "/redirect" => Response::builder()
                    .status(307)
                    .header("location", "/catalog/landed")
                    .body(Body::empty())
                    .unwrap(),
                "/missing" => Response::builder().status(404).body(Body::empty()).unwrap(),
                "/invalid-status" => Response::builder().status(600).body(Body::empty()).unwrap(),
                "/graphql" => Response::new(Body::from(r#"{"data":{"result":42}}"#)),
                "/slow" => std::future::pending().await,
                "/test.Catalog/Denied" | "/test.Catalog/Malformed" => Response::builder()
                    .header("content-type", "application/grpc")
                    .header(
                        "grpc-status",
                        if path.ends_with("Denied") { "7" } else { "99" },
                    )
                    .body(Body::empty())
                    .unwrap(),
                "/test.Catalog/Empty" => Response::builder()
                    .header("content-type", "application/grpc")
                    .header("grpc-status", "0")
                    .body(Body::empty())
                    .unwrap(),
                "/test.Catalog/Watch" => Response::builder()
                    .header("content-type", "application/grpc")
                    .body(Body::new(Reply {
                        first: true,
                        trailers: Some(rx),
                    }))
                    .unwrap(),
                _ => Response::new(Body::empty()),
            }
        }
    });
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (url, seen)
}

struct Reply {
    first: bool,
    trailers: Option<oneshot::Receiver<()>>,
}

impl http_body::Body for Reply {
    type Data = bytes::Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        if std::mem::take(&mut self.first) {
            // One empty protobuf message, framed by gRPC.
            return Poll::Ready(Some(Ok(http_body::Frame::data(bytes::Bytes::from_static(
                &[0; 5],
            )))));
        }
        if let Some(rx) = &mut self.trailers {
            let released = std::task::ready!(Pin::new(rx).poll(cx));
            self.trailers = None;
            if released.is_err() {
                return Poll::Ready(None);
            }
            let mut trailers = HeaderMap::new();
            trailers.insert("grpc-status", "0".parse().unwrap());
            return Poll::Ready(Some(Ok(http_body::Frame::trailers(trailers))));
        }
        Poll::Ready(None)
    }
}

#[derive(Clone, Default)]
struct Collector(Arc<Mutex<Vec<(String, Span)>>>);

#[tonic::async_trait]
impl TraceService for Collector {
    async fn export(
        &self,
        req: tonic::Request<ExportTraceServiceRequest>,
    ) -> Result<tonic::Response<ExportTraceServiceResponse>, tonic::Status> {
        for scope in req
            .into_inner()
            .resource_spans
            .into_iter()
            .flat_map(|r| r.scope_spans)
        {
            let name = scope.scope.unwrap().name;
            self.0
                .lock()
                .unwrap()
                .extend(scope.spans.into_iter().map(|span| (name.clone(), span)));
        }
        Ok(tonic::Response::new(ExportTraceServiceResponse::default()))
    }
}

async fn collector() -> (Collector, String) {
    let sink = Collector::default();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let incoming = tonic::transport::server::TcpIncoming::from(listener);
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(TraceServiceServer::new(sink.clone()))
            .serve_with_incoming(incoming),
    );
    (sink, endpoint)
}

#[allow(deprecated)]
fn configure(endpoint: &str, upstream: &str) {
    let config = pb::RuntimeConfig {
        environment: Some(pb::Environment {
            app_id: "app".into(),
            env_name: "local".into(),
            ..Default::default()
        }),
        deployment: Some(pb::Deployment {
            hosted_services: vec![pb::HostedService {
                name: "caller".into(),
                ..Default::default()
            }],
            service_discovery: Some(pb::ServiceDiscovery {
                services: ["catalog", "billing"]
                    .map(|name| {
                        (
                            name.into(),
                            pb::service_discovery::Location {
                                base_url: format!("{upstream}/{name}"),
                                ..Default::default()
                            },
                        )
                    })
                    .into(),
                ..Default::default()
            }),
            observability: Some(pb::Observability {
                tracing: vec![pb::TracingProvider::from(pb::TelemetryDestination {
                    rid: "traces".into(),
                    kind: Some(pb::telemetry_destination::Kind::OtlpGrpc(pb::OtlpGrpc {
                        endpoint: endpoint.into(),
                        ..Default::default()
                    })),
                })],
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    // SAFETY: the only test in this binary sets config before initialization.
    unsafe {
        std::env::set_var(
            "ENCORE_RUNTIME_CONFIG",
            encore_runtimecfg::encoding::encode_env_value(&config),
        )
    };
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
}
