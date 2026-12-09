use crate::runtime::*;
use crate::{test_support::*, *};
use otlp::{
    collector::trace::v1::{ExportTraceServiceRequest, trace_service_client::TraceServiceClient},
    export::{Destination, ExportError, OtlpBatch},
    trace::v1::{ResourceSpans, ScopeSpans, Span},
};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
    time::Duration,
};

fn request() -> ExportTraceServiceRequest {
    ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            scope_spans: vec![ScopeSpans {
                spans: (1..=4)
                    .map(|id| Span {
                        trace_id: vec![id; 16],
                        span_id: vec![1; 8],
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
}
#[tokio::test]
async fn successful_stop_reports_completed_drain() {
    let sampler = TailSampler::builder(Arc::new(Fixed(admission(
        "default",
        0,
        SamplingPolicy::keep_all(),
    ))))
    .config(config())
    .spawn()
    .await
    .unwrap();
    let report = sampler.stop().await;
    assert!(report.drained && !report.deadline_exceeded && report.failure.is_none());
    assert_eq!(report.outstanding_copy_permits_at_deadline, 0);
}
struct GatedDestination {
    started: tokio::sync::Notify,
    room: tokio::sync::Semaphore,
}

#[async_trait::async_trait]
impl Destination for GatedDestination {
    fn name(&self) -> &str {
        "gated"
    }

    async fn export(&self, _: &mut OtlpBatch) -> Result<(), ExportError> {
        self.started.notify_one();
        self.room.acquire().await.unwrap().forget();
        Ok(())
    }
}

async fn acknowledged_items_wait_for_output(
    destination_queue: usize,
    tenant_items: usize,
    reason: &str,
) {
    let sink = Arc::new(GatedDestination {
        started: tokio::sync::Notify::new(),
        room: tokio::sync::Semaphore::new(0),
    });
    let mut a = admission("a", 0, SamplingPolicy::keep_all());
    a.policy.destinations = vec![destination("0")];
    let sampler = TailSampler::builder(Arc::new(Fixed(a)))
        .destination_factory(Arc::new(Factory(vec![sink.clone()])))
        .config(SamplerConfig {
            ingest_queue: 4,
            batch_items: 1,
            destination_queue,
            max_tenant_output_items: tenant_items,
            tenant_limits: Limits {
                span_limit: 1,
                ..DEFAULT_LIMITS
            },
            ..config()
        })
        .spawn()
        .await
        .unwrap();
    let metrics = sampler.metrics();
    let mut client = TraceServiceClient::connect(sampler.endpoint())
        .await
        .unwrap();
    let ack = client.export(request()).await.unwrap();
    assert!(ack.into_inner().partial_success.is_none());
    tokio::time::timeout(Duration::from_secs(2), sink.started.notified())
        .await
        .unwrap();

    // Four more spans cannot reserve the whole queue while output stalls the sampler.
    let pressure = client.export(request()).await;
    let text = metrics.prometheus_text();
    assert!(
        text.contains(&format!("reason=\"{reason}\"}} 0\n")),
        "{text}"
    );
    let pressure = pressure.unwrap_err();
    assert_eq!(pressure.code(), tonic::Code::Unavailable);
    assert_eq!(
        ExportError::Grpc(pressure).retry_after(),
        Some(Duration::from_secs(3))
    );
    assert!(text.contains("admitted_items_total{service=\"tail-sampler\",signal=\"traces\"} 4\n"));
    assert!(text.contains("retryable_ingress_refused_requests_total{service=\"tail-sampler\",reason=\"ingest_queue_full\"} 1\n"), "{text}");

    sink.room.add_permits(8);
    let wait_for_delivery = |items| {
        let metrics = metrics.clone();
        async move {
            tokio::time::timeout(Duration::from_secs(2), async {
                let expected = format!(
                    "downstream_accepted_items_total{{service=\"tail-sampler\"}} {items}\n"
                );
                while !metrics.prometheus_text().contains(&expected) {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("expected {items} exports: {}", metrics.prometheus_text()));
        }
    };
    wait_for_delivery(4).await;
    let ack = client.export(request()).await.unwrap();
    assert!(ack.into_inner().partial_success.is_none());
    wait_for_delivery(8).await;
    let text = metrics.prometheus_text();
    assert!(
        text.contains("ingest_queued_items{service=\"tail-sampler\"} 0\n"),
        "{text}"
    );
    assert!(
        text.contains("ingest_oldest_pending_age_seconds{service=\"tail-sampler\"} 0\n"),
        "{text}"
    );
    drop(client);
    assert!(sampler.stop().await.drained);
}

#[tokio::test]
async fn acknowledged_items_wait_for_output_queue_room() {
    acknowledged_items_wait_for_output(1, 8, "export_queue_full").await;
}

#[tokio::test]
async fn acknowledged_items_wait_for_tenant_output_budget() {
    acknowledged_items_wait_for_output(8, 1, "tenant_output_budget").await;
}

#[derive(Default)]
struct DropGate {
    state: Mutex<(bool, bool)>,
    changed: std::sync::Condvar,
}
struct Active {
    count: Arc<AtomicUsize>,
    gate: Option<Arc<DropGate>>,
}
impl Drop for Active {
    fn drop(&mut self) {
        if let Some(gate) = &self.gate {
            let mut state = gate.state.lock().unwrap();
            state.0 = true;
            gate.changed.notify_all();
            let (s, timeout) = gate
                .changed
                .wait_timeout_while(state, Duration::from_secs(5), |s| !s.1)
                .unwrap();
            assert!(s.1 && !timeout.timed_out());
        }
        self.count.fetch_sub(1, SeqCst);
    }
}
struct Blocked {
    active: Arc<AtomicUsize>,
    calls: Arc<AtomicUsize>,
    started: Arc<tokio::sync::Notify>,
    gate: Option<Arc<DropGate>>,
    _credential: Arc<()>,
}
#[async_trait::async_trait]
impl Destination for Blocked {
    fn name(&self) -> &str {
        "blocked"
    }
    async fn export(&self, _: &mut OtlpBatch) -> Result<(), ExportError> {
        self.calls.fetch_add(1, SeqCst);
        self.active.fetch_add(1, SeqCst);
        let _active = Active {
            count: self.active.clone(),
            gate: self.gate.clone(),
        };
        self.started.notify_one();
        std::future::pending().await
    }
}
#[derive(Clone, Copy)]
enum How {
    Stop,
    StopWaitingForRoom,
    Drop,
    CancelStop,
    CancelUnpolled,
    AbortSampler,
}
async fn blocked(buffered: bool, gated: bool, how: How) {
    let gate = gated.then(|| Arc::new(DropGate::default()));
    let active = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let started = Arc::new(tokio::sync::Notify::new());
    let credential = Arc::new(());
    let weak = Arc::downgrade(&credential);
    let sink = Arc::new(Blocked {
        active: active.clone(),
        calls: calls.clone(),
        started: started.clone(),
        gate: gate.clone(),
        _credential: credential,
    });
    let destination_weak = Arc::downgrade(&sink);
    let waiting = matches!(how, How::StopWaitingForRoom);
    let mut a = admission("a", 0, SamplingPolicy::keep_all());
    a.policy.destinations = vec![destination("0")];
    let sampler = TailSampler::builder(Arc::new(Fixed(a)))
        .destination_factory(Arc::new(Factory(vec![sink])))
        .config(SamplerConfig {
            batch_items: 1,
            tenant_limits: Limits {
                span_limit: if waiting {
                    4
                } else if buffered {
                    DEFAULT_LIMITS.span_limit
                } else {
                    1
                },
                ..DEFAULT_LIMITS
            },
            destination_queue: if waiting { 1 } else { 8 },
            drain_timeout: if matches!(how, How::CancelStop) {
                Duration::from_secs(60)
            } else {
                Duration::from_millis(20)
            },
            ..config()
        })
        .spawn()
        .await
        .unwrap();
    let metrics = sampler.metrics();
    let mut client = TraceServiceClient::connect(sampler.endpoint())
        .await
        .unwrap();
    let mut req = request();
    if waiting {
        // Decide all four items together, leaving copies in the sampler's send.
        for (i, span) in req.resource_spans[0].scope_spans[0]
            .spans
            .iter_mut()
            .enumerate()
        {
            span.trace_id.fill(1);
            span.span_id.fill(i as u8 + 1);
        }
    }
    client.export(req).await.unwrap();
    drop(client);
    if !buffered {
        started.notified().await;
    }
    let (returned, observed) = std::sync::mpsc::channel();
    let controller = gate.map(|gate| {
        std::thread::spawn(move || {
            let state = gate.state.lock().unwrap();
            let (state, timeout) = gate
                .changed
                .wait_timeout_while(state, Duration::from_secs(5), |s| !s.0)
                .unwrap();
            assert!(state.0 && !timeout.timed_out());
            drop(state);
            let early = observed.recv_timeout(Duration::from_millis(50)).is_ok();
            let mut state = gate.state.lock().unwrap();
            state.1 = true;
            gate.changed.notify_all();
            early
        })
    });
    match how {
        How::Stop | How::StopWaitingForRoom => {
            let report = sampler.stop().await;
            assert!(!report.drained && report.deadline_exceeded);
            assert!(report.outstanding_copy_permits_at_deadline > 0);
            if waiting {
                // One active, one queued, one waiting for queue room.
                assert_eq!(report.outstanding_copy_permits_at_deadline, 3);
            }
        }
        How::Drop => drop(sampler),
        How::CancelUnpolled => drop(sampler.stop()),
        How::CancelStop => assert!(
            tokio::time::timeout(Duration::from_millis(5), sampler.stop())
                .await
                .is_err()
        ),
        How::AbortSampler => {
            sampler.pipeline.task.as_ref().unwrap().abort();
            let report = sampler.stop().await;
            assert!(!report.drained && report.failure.is_some());
        }
    }
    if !matches!(how, How::Stop | How::StopWaitingForRoom | How::AbortSampler) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while weak.upgrade().is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }
    let _ = returned.send(());
    if let Some(controller) = controller {
        assert!(
            !controller.join().unwrap(),
            "stop returned before destination destruction"
        );
    }
    assert_eq!(active.load(SeqCst), 0);
    assert!(weak.upgrade().is_none());
    assert!(destination_weak.upgrade().is_none());
    if !buffered {
        assert_eq!(calls.load(SeqCst), 1);
    }
    if matches!(how, How::Stop | How::StopWaitingForRoom) {
        let text = metrics.prometheus_text();
        assert!(text.contains("encore_tail_sampler_unexpected_lost_items_total{service=\"tail-sampler\",reason=\"export_cancelled\"} 4\n"));
        assert!(text.contains(
            "encore_tail_sampler_downstream_accepted_items_total{service=\"tail-sampler\"} 0\n"
        ));
    }
}
#[tokio::test]
async fn deadline_cancels_active_export_during_finish() {
    blocked(false, false, How::Stop).await;
}
#[tokio::test]
async fn deadline_cancels_normal_output_waiting_for_queue_room() {
    blocked(false, false, How::StopWaitingForRoom).await;
}
#[tokio::test]
async fn deadline_cancels_active_export_and_queued_batches_before_finish() {
    blocked(true, false, How::Stop).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stop_joins_export_destruction_during_finish() {
    blocked(false, true, How::Stop).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stop_joins_export_destruction_before_finish() {
    blocked(true, true, How::Stop).await;
}
#[tokio::test]
async fn dropping_pipeline_cancels_active_and_queued_exports() {
    blocked(false, false, How::Drop).await;
}
#[tokio::test]
async fn cancelling_stop_cancels_active_and_queued_exports() {
    blocked(false, false, How::CancelStop).await;
}
#[tokio::test]
async fn cancelling_unpolled_stop_cancels_active_and_queued_exports() {
    blocked(false, false, How::CancelUnpolled).await;
}
#[tokio::test]
async fn aborting_owned_sampler_releases_active_and_queued_exports() {
    blocked(false, false, How::AbortSampler).await;
}

use tonic_health::pb::{
    HealthCheckRequest, health_check_response::ServingStatus as Status, health_client::HealthClient,
};
async fn status(endpoint: String) -> Status {
    let channel = tonic::transport::Endpoint::from_shared(endpoint)
        .unwrap()
        .connect()
        .await
        .unwrap();
    let mut health = HealthClient::new(channel);
    let request = HealthCheckRequest {
        service: String::new(),
    };
    health.check(request).await.unwrap().into_inner().status()
}

#[tokio::test]
async fn a_dead_pipeline_is_a_failure_and_not_serving() {
    let auth = Arc::new(Fixed(admission("default", 0, SamplingPolicy::keep_all())));
    let mut sampler = TailSampler::builder(auth)
        .config(SamplerConfig {
            not_serving_delay: Duration::ZERO,
            ..Default::default()
        })
        .spawn()
        .await
        .unwrap();
    assert_eq!(status(sampler.endpoint()).await, Status::Serving);
    let ok = tokio::time::timeout(Duration::from_millis(100), sampler.failure()).await;
    assert!(ok.is_err(), "pending while it runs");

    sampler.pipeline.task.as_ref().unwrap().abort();
    let why = sampler.failure().await;
    assert!(why.contains("pipeline"), "{why}");
    assert_eq!(status(sampler.endpoint()).await, Status::NotServing);
    sampler.stop().await;
}

#[tokio::test(start_paused = true)]
async fn stopping_after_a_failure_skips_the_not_serving_delay() {
    let auth = Arc::new(Fixed(admission("default", 0, SamplingPolicy::keep_all())));
    let delay = Duration::from_secs(60);
    let mut sampler = TailSampler::builder(auth)
        .config(SamplerConfig {
            not_serving_delay: delay,
            ..Default::default()
        })
        .spawn()
        .await
        .unwrap();
    sampler.pipeline.task.as_ref().unwrap().abort();
    sampler.failure().await;
    let start = tokio::time::Instant::now();
    sampler.stop().await;
    assert!(
        start.elapsed() < delay,
        "stopped after {:?}",
        start.elapsed()
    );
}

struct Panicking;
#[async_trait::async_trait]
impl Destination for Panicking {
    fn name(&self) -> &str {
        "panics"
    }
    async fn export(&self, _: &mut OtlpBatch) -> Result<(), ExportError> {
        panic!("destination panic")
    }
}
#[tokio::test]
async fn destination_worker_failure_is_reported_and_leaves_no_pending_copies() {
    let mut a = admission("a", 0, SamplingPolicy::keep_all());
    a.policy.destinations = vec![destination("0")];
    let mut sampler = TailSampler::builder(Arc::new(Fixed(a)))
        .destination_factory(Arc::new(Factory(vec![Arc::new(Panicking)])))
        .config(SamplerConfig {
            batch_items: 1,
            tenant_limits: Limits {
                span_limit: 1,
                ..DEFAULT_LIMITS
            },
            ..config()
        })
        .spawn()
        .await
        .unwrap();
    let mut client = TraceServiceClient::connect(sampler.endpoint())
        .await
        .unwrap();
    client.export(request()).await.unwrap();
    drop(client);
    let why = tokio::time::timeout(Duration::from_secs(5), sampler.failure())
        .await
        .unwrap();
    assert!(why.contains("destination worker"));
    let report = sampler.stop().await;
    assert!(!report.drained && report.failure.is_some() && !report.deadline_exceeded);
}

#[test]
fn invalid_operator_fields_fail_before_spawning() {
    macro_rules! check {
        ($($field:ident $(.$nested:ident)?),* $(,)?) => {$(
            for value in [0, usize::MAX] {
                let mut config = SamplerConfig::default();
                config.$field $(.$nested)? = value;
                let field = stringify!($field $(.$nested)?).replace(' ', "");
                let error = config.validate().unwrap_err();
                let StartError::Config { field: actual, reason } = error else { panic!("{field}") };
                assert_eq!(actual, field);
                assert!(!reason.is_empty());
                assert_eq!(error.to_string(), format!("invalid sampler configuration: {field}: {reason}"));
                // No runtime: spawning a worker here would panic.
                assert!(matches!(TailSampler::builder(Arc::new(Fixed(admission("default", 0, SamplingPolicy::keep_all()))))
                    .config(config).spawn_services(), Err(StartError::Config { .. })));
            }
        )*};
    }
    check!(
        ingest_queue,
        destination_queue,
        batch_items,
        max_tenants,
        max_active_destinations,
        max_cached_decisions,
        max_destinations_per_policy,
        max_destination_config_bytes,
        max_output_items,
        max_output_bytes,
        max_tenant_output_items,
        max_tenant_output_bytes,
        max_buffered_bytes,
        tenant_limits.span_limit,
        tenant_limits.cache_capacity,
        tenant_limits.max_alloc,
        tenant_limits.decision_cache
    );
}

#[tokio::test]
async fn invalid_config_precedes_bind_and_factory() {
    struct NoBuild;
    impl DestinationFactory for NoBuild {
        fn build(
            &self,
            _: &TenantId,
            _: &encore_runtimecfg::pb::TelemetryDestination,
        ) -> Result<Arc<dyn Destination>, Rejection> {
            panic!("invalid configuration cannot build clients")
        }
    }
    let occupied = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let result = TailSampler::builder(Arc::new(Fixed(admission(
        "default",
        0,
        SamplingPolicy::keep_all(),
    ))))
    .listen(occupied.local_addr().unwrap())
    .destination_factory(Arc::new(NoBuild))
    .config(SamplerConfig {
        ingest_queue: 0,
        ..Default::default()
    })
    .spawn()
    .await;
    assert!(matches!(
        result,
        Err(StartError::Config {
            field: "ingest_queue",
            ..
        })
    ));
}
