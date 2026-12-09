mod common;
use async_trait::async_trait;
use encore_tail_sampler::otlp::{
    collector::trace::v1::{ExportTraceServiceRequest, trace_service_client::TraceServiceClient},
    export::{Destination, ExportError},
    trace::v1::{ResourceSpans, ScopeSpans, Span},
};
use encore_tail_sampler::{
    Admission, AdmissionResolver, ExportPolicy, Rejection, SamplerConfig, SamplingPolicy,
    TailSampler, TenantId,
};
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct Auth(Mutex<ExportPolicy>);
#[async_trait]
impl AdmissionResolver for Auth {
    async fn resolve(&self, _: &http::HeaderMap) -> Result<Admission, Rejection> {
        Ok(Admission {
            tenant: TenantId::default(),
            policy: self.0.lock().unwrap().clone(),
        })
    }
}
#[derive(Default)]
struct Store(Mutex<Vec<encore_tail_sampler::otlp::export::OtlpBatch>>);
#[async_trait]
impl Destination for Store {
    fn name(&self) -> &str {
        "store"
    }
    async fn export(
        &self,
        batch: &mut encore_tail_sampler::otlp::export::OtlpBatch,
    ) -> Result<(), ExportError> {
        self.0.lock().unwrap().push(std::mem::take(batch));
        Ok(())
    }
}
fn request(id: u8) -> ExportTraceServiceRequest {
    ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            scope_spans: vec![ScopeSpans {
                spans: vec![Span {
                    trace_id: vec![id; 16],
                    span_id: vec![1; 8],
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
}
#[tokio::test]
async fn conflicts_reject_without_advancing_and_stale_revisions_do_not_downgrade() {
    let auth = Arc::new(Auth(Mutex::new(ExportPolicy {
        destinations: vec![common::destination("store")],
        revision: 2,
        sampling: SamplingPolicy::keep_all(),
    })));
    let store = Arc::new(Store::default());
    let sampler = TailSampler::builder(auth.clone())
        .destination_factory(Arc::new(Factory(store.clone())))
        .config(SamplerConfig {
            not_serving_delay: Duration::ZERO,
            ..Default::default()
        })
        .spawn()
        .await
        .unwrap();
    let mut client = TraceServiceClient::connect(sampler.endpoint())
        .await
        .unwrap();
    client.export(request(1)).await.unwrap();
    auth.0.lock().unwrap().sampling = SamplingPolicy::rate(0.0).unwrap();
    assert_eq!(
        client.export(request(2)).await.unwrap_err().code(),
        tonic::Code::PermissionDenied
    );
    *auth.0.lock().unwrap() = ExportPolicy {
        revision: 3,
        destinations: vec![Default::default()],
        sampling: SamplingPolicy::keep_all(),
    };
    assert_eq!(
        client.export(request(3)).await.unwrap_err().code(),
        tonic::Code::PermissionDenied
    );
    *auth.0.lock().unwrap() = ExportPolicy {
        destinations: vec![common::destination("store")],
        revision: 1,
        sampling: SamplingPolicy::rate(0.0).unwrap(),
    };
    client.export(request(4)).await.unwrap();
    auth.0.lock().unwrap().destinations = vec![Default::default()];
    assert_eq!(
        client.export(request(5)).await.unwrap_err().code(),
        tonic::Code::PermissionDenied
    );
    *auth.0.lock().unwrap() = ExportPolicy {
        destinations: vec![common::destination("store")],
        revision: 3,
        sampling: SamplingPolicy::rate(0.0).unwrap(),
    };
    client.export(request(6)).await.unwrap();
    drop(client);
    sampler.stop().await;
    let ids: Vec<_> = store
        .0
        .lock()
        .unwrap()
        .iter()
        .flat_map(|b| {
            encore_tail_sampler::otlp::items::items_from_request(b.traces.clone())
                .0
                .into_iter()
                .map(|i| i.trace_id().unwrap().0[0])
        })
        .collect();
    assert_eq!(ids, [1, 4]);
}

struct RoutingFactory {
    old: Arc<Store>,
    new: Arc<Store>,
    builds: std::sync::atomic::AtomicUsize,
}
impl encore_tail_sampler::DestinationFactory for RoutingFactory {
    fn build(
        &self,
        _tenant: &encore_tail_sampler::TenantId,
        config: &encore_runtimecfg::pb::TelemetryDestination,
    ) -> Result<Arc<dyn Destination>, Rejection> {
        self.builds
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(if config.rid == "old" {
            self.old.clone()
        } else {
            self.new.clone()
        })
    }
}
fn ids(store: &Store) -> Vec<u8> {
    store
        .0
        .lock()
        .unwrap()
        .iter()
        .flat_map(|b| {
            encore_tail_sampler::otlp::items::items_from_request(b.traces.clone())
                .0
                .into_iter()
                .map(|i| i.trace_id().unwrap().0[0])
        })
        .collect()
}
#[tokio::test]
async fn whole_revision_routing_late_keep_empty_fanout() {
    let auth = Arc::new(Auth(Mutex::new(ExportPolicy {
        revision: 1,
        sampling: SamplingPolicy::keep_all(),
        destinations: vec![common::destination("old")],
    })));
    let old = Arc::new(Store::default());
    let new = Arc::new(Store::default());
    let factory = Arc::new(RoutingFactory {
        old: old.clone(),
        new: new.clone(),
        builds: 0.into(),
    });
    let sampler = TailSampler::builder(auth.clone())
        .destination_factory(factory.clone())
        .config(SamplerConfig {
            not_serving_delay: Duration::ZERO,
            batch_items: 1,
            tenant_limits: encore_tail_sampler::Limits {
                span_limit: 1,
                ..Default::default()
            },
            ..Default::default()
        })
        .spawn()
        .await
        .unwrap();
    let mut client = TraceServiceClient::connect(sampler.endpoint())
        .await
        .unwrap();
    client.export(request(1)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while ids(&old).is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    auth.0.lock().unwrap().destinations = vec![common::destination("new")];
    assert_eq!(
        client.export(request(2)).await.unwrap_err().code(),
        tonic::Code::PermissionDenied
    );
    auth.0.lock().unwrap().revision = 2;
    client.export(request(2)).await.unwrap();
    client.export(request(1)).await.unwrap();
    auth.0.lock().unwrap().revision = 0;
    auth.0.lock().unwrap().destinations = vec![common::destination("old")];
    client.export(request(3)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while ids(&new).len() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    *auth.0.lock().unwrap() = ExportPolicy {
        revision: 3,
        ..Default::default()
    };
    client.export(request(4)).await.unwrap();
    drop(client);
    let report = sampler.stop().await;
    assert!(report.drained);
    assert_eq!(ids(&old), [1, 1]);
    assert_eq!(ids(&new), [2, 3]);
    assert_eq!(factory.builds.load(std::sync::atomic::Ordering::SeqCst), 2);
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
