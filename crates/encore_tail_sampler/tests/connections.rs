//! Open streams cannot retain server-owned credentials after shutdown.
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use encore_tail_sampler::otlp::collector::trace::v1::{
    ExportTraceServiceRequest, trace_service_client::TraceServiceClient,
};
use encore_tail_sampler::{
    Admission, AdmissionResolver, ExportPolicy, Rejection, SamplerConfig, TailSampler, TenantId,
};
use tonic_health::pb::{HealthCheckRequest, health_client::HealthClient};

struct Credential {
    _released: tokio::sync::oneshot::Sender<()>,
}
struct Auth {
    calls: Arc<AtomicUsize>,
    credential: std::sync::Mutex<Option<Arc<Credential>>>,
}
#[async_trait::async_trait]
impl AdmissionResolver for Auth {
    async fn resolve(&self, _: &http::HeaderMap) -> Result<Admission, Rejection> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        assert!(self.credential.lock().unwrap().is_some());
        Ok(Admission {
            tenant: TenantId::new("resident"),
            policy: ExportPolicy::default(),
        })
    }
}

#[derive(Clone, Copy)]
enum Shutdown {
    Stop,
    Drop,
    CancelStop,
    CancelUnpolledStop,
}

async fn open_streams(how: Shutdown) {
    let (released, release) = tokio::sync::oneshot::channel();
    let credential = Arc::new(Credential {
        _released: released,
    });
    let credential_weak = Arc::downgrade(&credential);
    let calls = Arc::new(AtomicUsize::new(0));
    let auth = Arc::new(Auth {
        calls: calls.clone(),
        credential: std::sync::Mutex::new(Some(credential)),
    });
    let weak = Arc::downgrade(&auth);
    let sampler = TailSampler::builder(auth)
        .config(SamplerConfig {
            not_serving_delay: Duration::ZERO,
            ..Default::default()
        })
        .spawn()
        .await
        .unwrap();
    let addr = sampler.addr;
    let socket = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (mut client, connection) = h2::client::handshake(socket).await.unwrap();
    let mut connection = tokio::spawn(connection);
    let req = http::Request::post(format!(
        "http://{addr}/opentelemetry.proto.collector.trace.v1.TraceService/Export"
    ))
    .header("content-type", "application/grpc")
    .body(())
    .unwrap();
    let (_response, mut body) = client.send_request(req, false).unwrap();
    body.send_data(bytes::Bytes::from_static(&[0, 0, 0, 0, 8, 1]), false)
        .unwrap();
    // A completed request on the same connection proves the server accepted it.
    let req = http::Request::post(format!("http://{addr}/grpc.health.v1.Health/Check"))
        .header("content-type", "application/grpc")
        .body(())
        .unwrap();
    let (response, mut check) = client.send_request(req, false).unwrap();
    check
        .send_data(bytes::Bytes::from_static(&[0, 0, 0, 0, 0]), true)
        .unwrap();
    assert!(
        response
            .await
            .unwrap()
            .into_body()
            .data()
            .await
            .unwrap()
            .is_ok()
    );
    tokio::time::timeout(Duration::from_secs(1), async {
        while calls.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("authentication runs before the complete body arrives");
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let mut traces = TraceServiceClient::connect(sampler.endpoint())
        .await
        .unwrap();
    traces
        .export(ExportTraceServiceRequest::default())
        .await
        .unwrap();
    drop(traces);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(
        credential_weak.upgrade().is_some(),
        "resolver owns its credential source"
    );
    let mut health = HealthClient::new(
        tonic::transport::Endpoint::from_shared(sampler.endpoint())
            .unwrap()
            .connect()
            .await
            .unwrap(),
    );
    let mut watch = health
        .watch(HealthCheckRequest {
            service: String::new(),
        })
        .await
        .unwrap()
        .into_inner();
    assert!(watch.message().await.unwrap().is_some());
    match how {
        Shutdown::Stop => {
            assert!(sampler.stop().await.drained);
        }
        Shutdown::Drop => drop(sampler),
        Shutdown::CancelUnpolledStop => drop(sampler.stop()),
        Shutdown::CancelStop => {
            assert!(
                tokio::time::timeout(Duration::from_millis(10), sampler.stop())
                    .await
                    .is_err()
            );
        }
    }
    if matches!(how, Shutdown::Stop) {
        assert!(
            weak.upgrade().is_none(),
            "awaited stop releases authenticator immediately"
        );
        assert!(
            credential_weak.upgrade().is_none(),
            "awaited stop releases resident credential immediately"
        );
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        assert!(release.await.is_err(), "resident credential released");
        assert!(credential_weak.upgrade().is_none(), "credential released");
        assert!(weak.upgrade().is_none(), "authenticator released");
        let _ = (&mut connection).await.unwrap();
        while let Ok(Some(_)) = watch.message().await {}
    })
    .await
    .expect("open pre-auth body and health watch must terminate");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "each request authenticated exactly once"
    );
    assert!(tokio::net::TcpStream::connect(addr).await.is_err());
    drop((body, client));
}

#[tokio::test]
async fn stop_owns_open_streams() {
    open_streams(Shutdown::Stop).await;
}
#[tokio::test]
async fn drop_owns_open_streams() {
    open_streams(Shutdown::Drop).await;
}
#[tokio::test]
async fn cancelled_stop_owns_open_streams() {
    open_streams(Shutdown::CancelStop).await;
}
#[tokio::test]
async fn cancelled_unpolled_stop_owns_open_streams() {
    open_streams(Shutdown::CancelUnpolledStop).await;
}

#[tokio::test]
async fn pre_admission_saturation_and_deadline_are_request_refusals() {
    struct SlowAuth(tokio::sync::Notify);
    #[async_trait::async_trait]
    impl AdmissionResolver for SlowAuth {
        async fn resolve(&self, _: &http::HeaderMap) -> Result<Admission, Rejection> {
            self.0.notify_one();
            std::future::pending().await
        }
    }

    let auth = Arc::new(SlowAuth(tokio::sync::Notify::new()));
    let sampler = TailSampler::builder(auth.clone())
        .config(SamplerConfig {
            max_inflight_requests: 1,
            not_serving_delay: Duration::ZERO,
            ..Default::default()
        })
        .spawn()
        .await
        .unwrap();
    let mut client = TraceServiceClient::connect(sampler.endpoint())
        .await
        .unwrap();
    let mut first_client = client.clone();
    let first = tokio::spawn(async move {
        first_client
            .export(ExportTraceServiceRequest::default())
            .await
    });
    tokio::time::timeout(Duration::from_secs(2), auth.0.notified())
        .await
        .unwrap();
    let saturated = client
        .export(ExportTraceServiceRequest::default())
        .await
        .unwrap_err();
    assert_eq!(saturated.code(), tonic::Code::ResourceExhausted);
    let deadline = tokio::time::timeout(Duration::from_secs(5), first)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(deadline.code(), tonic::Code::DeadlineExceeded);

    let text = sampler.metrics().prometheus_text();
    for reason in ["global_inflight", "request_deadline"] {
        assert!(text.contains(&format!(
            "retryable_ingress_refused_requests_total{{service=\"tail-sampler\",reason=\"{reason}\"}} 1\n"
        )), "{text}");
    }
    for metric in ["admitted_items_total", "unexpected_lost_items_total"] {
        let prefix = format!("encore_tail_sampler_{metric}{{");
        assert!(
            text.lines()
                .filter(|line| line.starts_with(&prefix))
                .all(|line| line.ends_with(" 0")),
            "{text}"
        );
    }
    assert!(sampler.stop().await.drained);
}
