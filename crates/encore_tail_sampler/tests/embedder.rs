mod common;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use encore_tail_sampler::otlp::collector::trace::v1::ExportTraceServiceRequest;
use encore_tail_sampler::otlp::collector::trace::v1::trace_service_client::TraceServiceClient;
use encore_tail_sampler::otlp::export::{self, ExportError};
use encore_tail_sampler::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span};
use encore_tail_sampler::{
    Admission, AdmissionResolver, ExportPolicy, Rejection, SamplerConfig, TailSampler, TenantId,
};

/// Tenants by bearer token.
struct Tokens;

#[async_trait]
impl AdmissionResolver for Tokens {
    async fn resolve(&self, request: &http::HeaderMap) -> Result<Admission, Rejection> {
        let token = request.get("authorization");
        match token.and_then(|t| t.to_str().ok()) {
            Some("Bearer env-1") => Ok(Admission {
                tenant: TenantId::new("env-1"),
                policy: ExportPolicy {
                    destinations: vec![common::destination("app-1")],
                    ..Default::default()
                },
            }),
            _ => Err(Rejection::Unauthenticated("unknown token".into())),
        }
    }
}

/// Each batch's app and number of items.
#[derive(Default)]
struct Store(Mutex<Vec<(String, usize)>>);

#[async_trait]
impl export::Destination for Store {
    fn name(&self) -> &str {
        "store"
    }

    async fn export(&self, batch: &mut export::OtlpBatch) -> Result<(), ExportError> {
        use export::Batch as _;
        let kept = ("app-1".into(), batch.len());
        *batch = Default::default();
        self.0.lock().unwrap().push(kept);
        Ok(())
    }
}

fn request(token: Option<&str>) -> tonic::Request<ExportTraceServiceRequest> {
    let span = Span {
        trace_id: vec![1; 16],
        span_id: vec![1; 8],
        name: "op".into(),
        ..Default::default()
    };
    let mut req = tonic::Request::new(ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            scope_spans: vec![ScopeSpans {
                spans: vec![span],
                ..Default::default()
            }],
            ..Default::default()
        }],
    });
    if let Some(token) = token {
        req.metadata_mut()
            .insert("authorization", token.parse().unwrap());
    }
    req
}

#[tokio::test]
async fn kept_traces_reach_the_embedder_by_tenant() {
    let store = Arc::new(Store::default());
    let sampler = TailSampler::builder(Arc::new(Tokens))
        .config(SamplerConfig {
            not_serving_delay: Duration::ZERO,
            ..Default::default()
        })
        .destination_factory(Arc::new(Factory(store.clone())))
        .spawn()
        .await
        .unwrap();
    let mut client = TraceServiceClient::connect(sampler.endpoint())
        .await
        .unwrap();

    client.export(request(Some("Bearer env-1"))).await.unwrap();
    let err = client.export(request(None)).await.unwrap_err();
    assert_eq!(err.code(), tonic::Code::Unauthenticated);
    let metrics = sampler.metrics();
    drop(client);
    assert!(sampler.stop().await.drained);

    assert_eq!(*store.0.lock().unwrap(), [("app-1".to_string(), 1)]);
    let text = metrics.prometheus_text();
    assert!(text.contains(
        "encore_tail_sampler_admitted_items_total{service=\"tail-sampler\",signal=\"traces\"} 1\n"
    ));
    assert!(text.contains(
        "encore_tail_sampler_downstream_accepted_items_total{service=\"tail-sampler\"} 1\n"
    ));
    assert!(!text.contains("env-1") && !text.contains("app-1"));
}

#[tokio::test]
async fn embedded_routes_reject_missing_credentials_before_reading_body() {
    let (pipeline, routes) = TailSampler::builder(Arc::new(Tokens))
        .spawn_services()
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_routes(routes)
            .serve_with_incoming(futures_util::stream::unfold(
                listener,
                |listener| async move {
                    let connection = listener.accept().await.map(|(stream, _)| stream);
                    Some((connection, listener))
                },
            ))
            .await
            .unwrap();
    }));
    let socket = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (mut sender, connection) = h2::client::handshake(socket).await.unwrap();
    let driver = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(connection));
    let (response, _body) = sender
        .send_request(
            http::Request::post(format!(
                "http://{addr}/opentelemetry.proto.collector.trace.v1.TraceService/Export"
            ))
            .header("content-type", "application/grpc")
            .body(())
            .unwrap(),
            false,
        )
        .unwrap();
    let response = tokio::time::timeout(Duration::from_secs(1), response)
        .await
        .expect("authentication must not wait for a body")
        .unwrap();
    let status = tonic::Status::from_header_map(response.headers()).unwrap();
    assert_eq!(status.code(), tonic::Code::Unauthenticated);
    driver.abort();
    server.abort();
    server.await.unwrap_err();
    assert!(pipeline.stop().await.drained);
}

#[tokio::test]
async fn rejected_records_consume_tenant_ingress_allowance() {
    let sampler = TailSampler::builder(Arc::new(Tokens))
        .config(SamplerConfig {
            max_tenant_ingress_requests_per_second: 3,
            not_serving_delay: Duration::ZERO,
            ..Default::default()
        })
        .destination_factory(Arc::new(Factory(Arc::new(Store::default()))))
        .spawn()
        .await
        .unwrap();
    let mut client = TraceServiceClient::connect(sampler.endpoint())
        .await
        .unwrap();
    let malformed = || {
        let mut req = request(Some("Bearer env-1"));
        req.get_mut().resource_spans[0].scope_spans[0].spans[0]
            .trace_id
            .clear();
        req
    };
    for _ in 0..3 {
        let response = client.export(malformed()).await.unwrap().into_inner();
        assert_eq!(response.partial_success.unwrap().rejected_spans, 1);
    }
    let error = client.export(malformed()).await.unwrap_err();
    assert_eq!(error.code(), tonic::Code::ResourceExhausted);
    assert!(ExportError::Grpc(error).is_retryable());
    tokio::time::sleep(Duration::from_secs(1)).await;
    client.export(request(Some("Bearer env-1"))).await.unwrap();
    drop(client);
    assert!(sampler.stop().await.drained);
}

struct Factory(Arc<dyn encore_tail_sampler::otlp::export::Destination>);
impl encore_tail_sampler::DestinationFactory for Factory {
    fn build(
        &self,
        _tenant: &encore_tail_sampler::TenantId,
        _: &encore_runtimecfg::pb::TelemetryDestination,
    ) -> Result<Arc<dyn encore_tail_sampler::otlp::export::Destination>, Rejection> {
        Ok(self.0.clone())
    }
}
