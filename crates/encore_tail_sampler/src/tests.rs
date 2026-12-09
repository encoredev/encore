//! End-to-end: receivers → sampler → destinations.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

type Destination = Arc<dyn export::Destination>;
use crate::item::{Item, items_from_logs_request, items_from_request};
use crate::policy::SamplingPolicy;
use crate::receive::bind;
use crate::sampler::{self, SamplingState};
use crate::test_support::errors_only;
use crate::test_support::{Factory, Fixed, destination};
use crate::{AdmissionResolver, ItemTx, Limits, SamplerConfig, TenantId, TraceId};
use async_trait::async_trait;
use encore_telemetry::otlp::collector::logs::v1::ExportLogsServiceRequest;
use encore_telemetry::otlp::collector::trace::v1::{
    ExportTraceServiceRequest, ExportTraceServiceResponse, trace_service_client::TraceServiceClient,
};
use encore_telemetry::otlp::export::{self, ExportError, OtlpBatch};
use encore_telemetry::otlp::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
use encore_telemetry::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span, Status, status};
use prost::Message;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

const MS: u64 = 1_000_000;

/// Records what it is sent, as items: as an OTLP destination, or, like the
/// daemon's store, in-process.
#[derive(Default)]
struct CollectingDestination {
    batches: Mutex<Vec<Vec<Item>>>,
}

impl CollectingDestination {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn store() -> Arc<Self> {
        Self::new()
    }

    /// The bodies of the log records received, in order.
    fn logs(&self) -> Vec<String> {
        use encore_telemetry::otlp::common::v1::any_value::Value;
        self.items()
            .iter()
            .filter_map(|i| match i {
                Item::Log(l) => match l.record.body.as_ref()?.value.as_ref()? {
                    Value::StringValue(s) => Some(s.clone()),
                    _ => None,
                },
                Item::Span(_) => None,
            })
            .collect()
    }

    fn batch_sizes(&self) -> Vec<usize> {
        let batches = self.batches.lock().unwrap();
        batches.iter().map(|b| b.len()).collect()
    }

    fn items(&self) -> Vec<Item> {
        let batches = self.batches.lock().unwrap();
        batches.iter().flat_map(|b| b.clone()).collect()
    }

    fn trace_ids(&self) -> Vec<TraceId> {
        let mut ids: Vec<TraceId> = self.items().iter().filter_map(Item::trace_id).collect();
        ids.sort();
        ids.dedup();
        ids
    }

    fn count(&self, trace: u8) -> usize {
        self.items()
            .iter()
            .filter(|i| i.trace_id() == Some(TraceId([trace; 16])))
            .count()
    }
}

#[async_trait]
impl export::Destination for CollectingDestination {
    fn name(&self) -> &str {
        "collecting"
    }

    async fn export(&self, batch: &mut OtlpBatch) -> Result<(), ExportError> {
        let batch = std::mem::take(batch);
        let (mut items, _) = items_from_request(batch.traces);
        items.extend(items_from_logs_request(batch.logs).0);
        self.batches.lock().unwrap().push(items);
        Ok(())
    }
}

/// `d` as an OTLP destination.
fn otlp(d: &Arc<CollectingDestination>) -> Destination {
    forward_otlp(d.clone())
}

/// `d` as an in-process destination.
fn in_process(d: &Arc<CollectingDestination>) -> Destination {
    d.clone()
}

fn span(trace: u8, span: u8, start: u64, end: u64, code: status::StatusCode) -> Span {
    Span {
        trace_id: vec![trace; 16],
        span_id: vec![span; 8],
        name: "op".into(),
        start_time_unix_nano: start,
        end_time_unix_nano: end,
        status: Some(Status {
            code: code as i32,
            message: String::new(),
        }),
        ..Default::default()
    }
}

fn ok(trace: u8, id: u8, start: u64, end: u64) -> Span {
    span(trace, id, start, end, status::StatusCode::Ok)
}

fn request(spans: Vec<Span>) -> ExportTraceServiceRequest {
    ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            resource: None,
            scope_spans: vec![ScopeSpans {
                scope: None,
                spans,
                schema_url: String::new(),
            }],
            schema_url: String::new(),
        }],
    }
}

/// A log record with body `body`, in trace `trace` (0: none).
fn log(trace: u8, body: &str) -> LogRecord {
    use encore_telemetry::otlp::common::v1::{AnyValue, any_value};
    LogRecord {
        trace_id: if trace == 0 { vec![] } else { vec![trace; 16] },
        span_id: if trace == 0 { vec![] } else { vec![1; 8] },
        body: Some(AnyValue {
            value: Some(any_value::Value::StringValue(body.into())),
        }),
        ..Default::default()
    }
}

/// A payload event with body `body`, in trace `trace`.
fn payload(trace: u8, body: &str) -> LogRecord {
    LogRecord {
        event_name: encore_telemetry::semconv::event::ENCORE_PAYLOAD.into(),
        ..log(trace, body)
    }
}

fn logs_request(log_records: Vec<LogRecord>) -> ExportLogsServiceRequest {
    ExportLogsServiceRequest {
        resource_logs: vec![ResourceLogs {
            resource: None,
            scope_logs: vec![ScopeLogs {
                scope: None,
                log_records,
                schema_url: String::new(),
            }],
            schema_url: String::new(),
        }],
    }
}

async fn send_items(running: &Running, items: Vec<Item>) {
    for item in items {
        running
            .tx
            .send(crate::test_support::queued(
                running.entry.clone(),
                TenantId::default(),
                item,
            ))
            .await
            .unwrap();
    }
}

async fn send_logs(running: &Running, records: Vec<LogRecord>) {
    let (items, rejected) = items_from_logs_request(logs_request(records));
    assert_eq!(rejected, 0);
    send_items(running, items).await;
}

async fn send(running: &Running, spans: Vec<Span>) {
    let (items, rejected) = items_from_request(request(spans));
    assert_eq!(rejected, 0);
    send_items(running, items).await;
}

/// Each trace decided `wait` after its first item.
fn limits(wait: Duration) -> Limits {
    Limits {
        trace_idle_timeout: wait,
        decision_timeout: wait,
        span_limit: 10_000,
        cache_capacity: 1000,
        max_alloc: 1 << 20,
        decision_cache: 1000,
        decision_ttl: Duration::from_secs(60),
    }
}

/// Stops without reporting NOT_SERVING first.
fn prompt_stop() -> SamplerConfig {
    SamplerConfig {
        not_serving_delay: Duration::ZERO,
        ..Default::default()
    }
}

struct Running {
    /// Pins the admitted policy for direct ingest.
    entry: Arc<crate::registry::Entry>,
    tx: ItemTx,
    shutdown: CancellationToken,
    handle: JoinHandle<()>,
    metrics: Arc<crate::Metrics>,
}

/// Receivers admitting every request.
fn accept_all() -> Arc<dyn AdmissionResolver> {
    Arc::new(Fixed(crate::Admission {
        tenant: TenantId::default(),
        policy: crate::ExportPolicy {
            destinations: vec![destination("0")],
            ..Default::default()
        },
    }))
}

impl Running {
    async fn stop(self) {
        drop(self.tx);
        self.shutdown.cancel();
        self.handle.await.unwrap();
    }
}

/// Decides traces by `policy` `wait` after their first item.
fn start(policy: SamplingPolicy, wait: Duration, destinations: Vec<Destination>) -> Running {
    start_with(SamplerConfig::default(), limits(wait), policy, destinations)
}

fn start_with(
    config: SamplerConfig,
    limits: Limits,
    policy: SamplingPolicy,
    destinations: Vec<Destination>,
) -> Running {
    let (tx, rx) = tokio::sync::mpsc::channel(1024);
    let shutdown = CancellationToken::new();
    let configs = (0..destinations.len())
        .map(|i| destination(&i.to_string()))
        .collect();
    let (registry, routes) =
        crate::test_support::registry_with(config.clone(), Some(Arc::new(Factory(destinations))));
    let admission = crate::Admission {
        tenant: TenantId::default(),
        policy: crate::ExportPolicy {
            revision: 0,
            sampling: policy,
            destinations: configs,
        },
    };
    let entry = registry.admit(&admission).unwrap();
    let metrics = routes.metrics.clone();
    let handle = tokio::spawn(sampler::run(
        SamplingState::new(
            limits,
            config.max_buffered_bytes,
            config.max_cached_decisions,
            metrics.clone(),
        ),
        rx,
        routes,
        shutdown.clone(),
    ));
    Running {
        entry,
        tx,
        shutdown,
        handle,
        metrics,
    }
}

fn errors_or_slow() -> SamplingPolicy {
    use crate::{Comparison, Filter, Operator, SamplingRule, Value};
    SamplingPolicy::new(vec![
        SamplingRule::new(
            Some(Filter::Or(vec![
                Filter::Comparison(Comparison::new(
                    "trace.is_error",
                    Operator::Eq,
                    Value::Bool(true),
                )),
                Filter::Comparison(Comparison::new(
                    "trace.duration",
                    Operator::Gte,
                    Value::Float(0.1),
                )),
            ])),
            1.0,
        ),
        SamplingRule::new(None, 0.0),
    ])
    .unwrap()
}

#[tokio::test]
async fn tail_keeps_errors_and_slow_drops_others() {
    let destination = CollectingDestination::new();
    let running = start(
        errors_or_slow(),
        Duration::from_millis(200),
        vec![otlp(&destination)],
    );

    // 1: fast, ok → dropped. 2: error → kept. 3: slow → kept.
    send(&running, vec![ok(1, 1, 0, 10 * MS), ok(1, 2, 0, 5 * MS)]).await;
    send(
        &running,
        vec![span(2, 1, 0, 5 * MS, status::StatusCode::Error)],
    )
    .await;
    send(
        &running,
        vec![ok(3, 1, 0, 50 * MS), ok(3, 2, 100 * MS, 150 * MS)],
    )
    .await;

    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        destination.trace_ids(),
        vec![TraceId([2; 16]), TraceId([3; 16])]
    );
    assert_eq!(destination.count(3), 2);
    running.stop().await;
}

#[tokio::test]
async fn batches_flush_at_batch_items() {
    let destination = CollectingDestination::new();
    let config = SamplerConfig {
        batch_items: 2,
        flush_interval: Duration::from_secs(3600),
        ..Default::default()
    };
    let running = start_with(
        config,
        Limits {
            span_limit: 5,
            ..limits(Duration::from_secs(60))
        },
        SamplingPolicy::keep_all(),
        vec![otlp(&destination)],
    );
    send(&running, (1..=5).map(|id| ok(1, id, 0, MS)).collect()).await;

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(destination.batch_sizes(), [2, 2]);
    running.stop().await;
    assert_eq!(destination.batch_sizes(), [2, 2, 1], "the rest on shutdown");
}

#[tokio::test]
async fn a_drain_larger_than_the_queue_goes_in_batches() {
    let destination = CollectingDestination::new();
    let config = SamplerConfig {
        batch_items: 2,
        destination_queue: 2,
        flush_interval: Duration::from_secs(3600),
        ..Default::default()
    };
    let running = start_with(
        config,
        limits(Duration::from_secs(60)),
        SamplingPolicy::keep_all(),
        vec![
            otlp(&destination),
            in_process(&CollectingDestination::store()),
        ],
    );
    send(&running, (1..=10).map(|id| ok(1, id, 0, MS)).collect()).await;
    running.stop().await;
    assert_eq!(destination.batch_sizes(), [2, 2, 2, 2, 2]);
}

#[tokio::test(start_paused = true)]
async fn ingest_closes_once_the_drain_begins() {
    let destination = CollectingDestination::new();
    let slow = Arc::new(SlowDestination {
        inner: destination.clone(),
        delay: Duration::from_secs(1),
    });
    let running = start(
        SamplingPolicy::keep_all(),
        Duration::from_secs(60),
        vec![forward_otlp(slow)],
    );
    send(&running, vec![ok(1, 1, 0, MS)]).await;
    running.shutdown.cancel();
    tokio::time::sleep(Duration::from_millis(10)).await;

    let (late, _) = items_from_request(request(vec![ok(2, 1, 0, MS)]));
    let refused = running
        .tx
        .send(crate::test_support::queued(
            running.entry.clone(),
            TenantId::default(),
            late.into_iter().next().unwrap(),
        ))
        .await;
    assert!(refused.is_err(), "refused, not lost");
    running.stop().await;
    assert_eq!(destination.trace_ids(), vec![TraceId([1; 16])]);
}

#[tokio::test]
async fn max_alloc_forces_early_decision() {
    let destination = CollectingDestination::new();
    let req = request(vec![ok(1, 1, 0, MS)]);
    let one = items_from_request(req).0[0].bytes();
    let limits = Limits {
        max_alloc: one * 2,
        ..limits(Duration::from_secs(60))
    };
    let running = start_with(
        SamplerConfig::default(),
        limits,
        SamplingPolicy::keep_all(),
        vec![otlp(&destination)],
    );

    send(&running, vec![ok(1, 1, 0, MS)]).await;
    send(&running, vec![ok(2, 1, 0, MS)]).await;
    send(&running, vec![ok(3, 1, 0, MS)]).await;

    tokio::time::sleep(Duration::from_millis(250)).await;
    // The earliest trace was decided long before its minute-long wait.
    assert_eq!(destination.trace_ids(), vec![TraceId([1; 16])]);
    running.stop().await;
}

#[tokio::test]
async fn sampler_serves_traces() {
    use crate::runtime::TailSampler;

    let destination = CollectingDestination::new();
    let sampler = TailSampler::builder(accept_all())
        .config(prompt_stop())
        .destination_factory(Arc::new(Factory(vec![otlp(&destination)])))
        .spawn()
        .await
        .unwrap();

    let mut bad = ok(5, 2, 0, MS);
    bad.span_id = vec![0; 8];
    let mut client = TraceServiceClient::connect(sampler.endpoint())
        .await
        .unwrap();
    let resp = client
        .export(request(vec![ok(5, 1, 0, MS), bad]))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(resp.partial_success.unwrap().rejected_spans, 1);
    drop(client);

    sampler.stop().await;
    assert_eq!(destination.trace_ids(), vec![TraceId([5; 16])]);
    assert_eq!(destination.count(5), 1);
}

const HEALTH_SERVICES: [&str; 3] = [
    "",
    "opentelemetry.proto.collector.trace.v1.TraceService",
    "opentelemetry.proto.collector.logs.v1.LogsService",
];

struct RefuseAuth;

#[async_trait]
impl AdmissionResolver for RefuseAuth {
    async fn resolve(&self, _: &http::HeaderMap) -> Result<crate::Admission, crate::Rejection> {
        Err(crate::Rejection::Unauthenticated(
            "credentials required".into(),
        ))
    }
}

/// A sampler refusing unauthenticated exports.
async fn sampler_with_auth() -> crate::TailSampler {
    let auth = RefuseAuth;
    crate::TailSampler::builder(Arc::new(auth))
        .config(prompt_stop())
        .spawn()
        .await
        .unwrap()
}

async fn health_client(
    endpoint: String,
) -> tonic_health::pb::health_client::HealthClient<tonic::transport::Channel> {
    let channel = tonic::transport::Endpoint::from_shared(endpoint)
        .unwrap()
        .connect()
        .await
        .unwrap();
    tonic_health::pb::health_client::HealthClient::new(channel)
}

#[tokio::test]
async fn health_serves_without_auth() {
    use tonic_health::pb::HealthCheckRequest;
    use tonic_health::pb::health_check_response::ServingStatus;

    let sampler = sampler_with_auth().await;
    let mut traces = TraceServiceClient::connect(sampler.endpoint())
        .await
        .unwrap();
    let err = traces.export(request(vec![])).await.unwrap_err();
    assert_eq!(err.code(), tonic::Code::Unauthenticated);

    let mut health = health_client(sampler.endpoint()).await;
    for service in HEALTH_SERVICES {
        let resp = health
            .check(HealthCheckRequest {
                service: service.into(),
            })
            .await
            .unwrap_or_else(|err| panic!("{service:?}: {err}"));
        assert_eq!(
            resp.into_inner().status(),
            ServingStatus::Serving,
            "{service:?}"
        );
    }
    drop((traces, health));
    sampler.stop().await;
}

#[tokio::test]
async fn health_not_serving_once_stop_begins() {
    use tonic_health::pb::HealthCheckRequest;
    use tonic_health::pb::health_check_response::ServingStatus;

    let sampler = sampler_with_auth().await;
    let health = health_client(sampler.endpoint()).await;
    let mut watches = Vec::new();
    for service in HEALTH_SERVICES {
        let mut watch = health
            .clone()
            .watch(HealthCheckRequest {
                service: service.into(),
            })
            .await
            .unwrap_or_else(|err| panic!("{service:?}: {err}"))
            .into_inner();
        let first = watch.message().await.unwrap().unwrap();
        assert_eq!(first.status(), ServingStatus::Serving, "{service:?}");
        watches.push((service, watch));
    }

    let stop = tokio::spawn(sampler.stop());
    for (service, mut watch) in watches {
        // Watch may repeat a status.
        let next = loop {
            let next = watch.message().await.unwrap().unwrap().status();
            if next != ServingStatus::Serving {
                break next;
            }
        };
        assert_eq!(next, ServingStatus::NotServing, "{service:?}");
    }
    drop(health);
    stop.await.unwrap();
}

#[tokio::test]
async fn health_reports_not_serving_while_still_listening() {
    use crate::runtime::TailSampler;
    use tonic_health::pb::HealthCheckRequest;
    use tonic_health::pb::health_check_response::ServingStatus;

    let sampler = TailSampler::builder(accept_all())
        .config(SamplerConfig {
            not_serving_delay: Duration::from_millis(500),
            ..Default::default()
        })
        .spawn()
        .await
        .unwrap();
    let endpoint = sampler.endpoint();
    let stop = tokio::spawn(sampler.stop());
    tokio::time::sleep(Duration::from_millis(100)).await;

    // A probe connecting after stop began.
    let mut health = health_client(endpoint).await;
    let resp = health
        .check(HealthCheckRequest {
            service: String::new(),
        })
        .await
        .unwrap();
    assert_eq!(resp.into_inner().status(), ServingStatus::NotServing);
    drop(health);
    stop.await.unwrap();
}

/// Takes `delay` per export.
struct SlowDestination {
    inner: Arc<CollectingDestination>,
    delay: Duration,
}

#[async_trait]
impl export::Destination for SlowDestination {
    fn name(&self) -> &str {
        "slow"
    }

    async fn export(&self, batch: &mut OtlpBatch) -> Result<(), ExportError> {
        tokio::time::sleep(self.delay).await;
        export::Destination::<OtlpBatch>::export(self.inner.as_ref(), batch).await
    }
}

#[tokio::test]
async fn stop_waits_for_drain_timeout() {
    use crate::runtime::TailSampler;

    let destination = CollectingDestination::new();
    let slow = Arc::new(SlowDestination {
        inner: destination.clone(),
        delay: Duration::from_secs(1),
    });
    let sampler = TailSampler::builder(accept_all())
        .config(SamplerConfig {
            batch_items: 1,
            drain_timeout: Duration::from_millis(3500),
            ..prompt_stop()
        })
        .destination_factory(Arc::new(Factory(vec![forward_otlp(slow)])))
        .spawn()
        .await
        .unwrap();

    let mut client = TraceServiceClient::connect(sampler.endpoint())
        .await
        .unwrap();
    // One export each, a second apart.
    for trace in 1..=4 {
        client
            .export(request(vec![ok(trace, 1, 0, MS)]))
            .await
            .unwrap();
    }
    drop(client);

    let start = tokio::time::Instant::now();
    sampler.stop().await;
    let waited = start.elapsed();
    assert!(waited >= Duration::from_secs(3), "waited {waited:?}");
    assert!(waited < Duration::from_secs(4), "waited {waited:?}");
    assert_eq!(
        destination.trace_ids(),
        vec![TraceId([1; 16]), TraceId([2; 16]), TraceId([3; 16])],
        "the exports done within the drain timeout"
    );
}

/// Admits every request; ones carrying `x-slow` after `delay`.
struct SlowAuth {
    delay: Duration,
}

#[async_trait]
impl AdmissionResolver for SlowAuth {
    async fn resolve(
        &self,
        request: &http::HeaderMap,
    ) -> Result<crate::Admission, crate::Rejection> {
        if request.contains_key("x-slow") {
            tokio::time::sleep(self.delay).await;
        }
        Ok(crate::Admission {
            tenant: TenantId::default(),
            policy: crate::ExportPolicy {
                destinations: vec![destination("0")],
                ..Default::default()
            },
        })
    }
}

#[tokio::test]
async fn a_request_outliving_the_grace_is_cut_off_before_the_drain() {
    use crate::runtime::{STOP_GRACE, TailSampler};

    let destination = CollectingDestination::new();
    let slow = Arc::new(SlowDestination {
        inner: destination.clone(),
        delay: STOP_GRACE * 2,
    });
    let auth = Arc::new(SlowAuth {
        delay: STOP_GRACE + Duration::from_millis(800),
    });
    let sampler = TailSampler::builder(auth)
        .config(prompt_stop())
        .destination_factory(Arc::new(Factory(vec![forward_otlp(slow)])))
        .spawn()
        .await
        .unwrap();
    let mut client = TraceServiceClient::connect(sampler.endpoint())
        .await
        .unwrap();
    // Keeps the drain busy past the grace.
    client.export(request(vec![ok(1, 1, 0, MS)])).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;

    let mut late = tonic::Request::new(request(vec![ok(2, 1, 0, MS)]));
    late.metadata_mut().insert("x-slow", "1".parse().unwrap());
    let late = tokio::spawn(async move { client.export(late).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    let stop = tokio::spawn(sampler.stop());

    // Force-closing a connection need not deliver a gRPC status.
    late.await.unwrap().expect_err("cut off after the grace");
    stop.await.unwrap();
    assert_eq!(destination.trace_ids(), vec![TraceId([1; 16])]);
}

#[tokio::test]
async fn sampler_services_serve_on_an_embedders_server() {
    use crate::runtime::TailSampler;

    let destination = CollectingDestination::new();
    let (pipeline, routes) = TailSampler::builder(accept_all())
        .destination_factory(Arc::new(Factory(vec![otlp(&destination)])))
        .spawn_services()
        .unwrap();
    let listener = bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let incoming = tonic::transport::server::TcpIncoming::from(listener).with_nodelay(Some(true));
    let server_shutdown = CancellationToken::new();
    let shutdown = server_shutdown.clone();
    let server = tokio::spawn(
        tonic::transport::Server::builder()
            .add_routes(routes)
            .serve_with_incoming_shutdown(incoming, async move { shutdown.cancelled().await }),
    );

    let mut client = TraceServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap();
    client.export(request(vec![ok(7, 1, 0, MS)])).await.unwrap();
    drop(client);

    server_shutdown.cancel();
    server.await.unwrap().unwrap();
    pipeline.stop().await;
    assert_eq!(destination.trace_ids(), vec![TraceId([7; 16])]);
}

#[tokio::test(start_paused = true)]
async fn an_encore_receiver_sees_a_trace_once_kept() {
    let store = CollectingDestination::store();
    let running = start(
        errors_only(),
        Duration::from_secs(5),
        vec![in_process(&store)],
    );

    send(&running, vec![ok(1, 1, 0, MS)]).await;
    send(&running, vec![span(2, 1, 0, MS, status::StatusCode::Error)]).await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(store.items().is_empty(), "undecided");

    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(store.trace_ids(), vec![TraceId([2; 16])]);
    running.stop().await;
}

#[tokio::test(start_paused = true)]
async fn filtered_rule_keeps_whole_trace_including_payloads() {
    use crate::{Comparison, Filter, Operator, SamplingRule, Value};
    use encore_telemetry::otlp::trace::v1::span::SpanKind as OtlpKind;

    let policy = SamplingPolicy::new(vec![
        SamplingRule::new(
            Some(Filter::And(vec![
                Filter::Comparison(Comparison::new("span.kind", Operator::Eq, Value::Int(2))),
                Filter::Comparison(Comparison::new(
                    "trace.is_error",
                    Operator::Eq,
                    Value::Bool(true),
                )),
            ])),
            1.0,
        ),
        SamplingRule::new(None, 0.0),
    ])
    .unwrap();
    let store = CollectingDestination::store();
    let running = start(policy, Duration::from_secs(5), vec![in_process(&store)]);

    // The error can occur outside the filter.
    let mut server = ok(1, 1, 0, MS);
    server.kind = OtlpKind::Server as i32;
    send(
        &running,
        vec![server, span(1, 2, 0, MS, status::StatusCode::Error)],
    )
    .await;
    send_logs(&running, vec![payload(1, "keep"), payload(2, "drop")]).await;
    send(&running, vec![span(2, 1, 0, MS, status::StatusCode::Error)]).await;
    running.stop().await;

    assert_eq!(store.trace_ids(), vec![TraceId([1; 16])]);
    assert_eq!(store.logs(), ["keep"]);
    let mut span_ids: Vec<_> = store
        .items()
        .into_iter()
        .filter_map(|item| match item {
            Item::Span(item) => Some(item.span.span_id),
            Item::Log(_) => None,
        })
        .collect();
    span_ids.sort();
    assert_eq!(span_ids, [vec![1; 8], vec![2; 8]]);
}

#[tokio::test]
async fn otlp_destinations_receive_kept_traces() {
    use axum::routing::post;
    use encore_telemetry::otlp::export::{OtlpHttpDestination, Signal};

    let received: Arc<Mutex<Vec<Span>>> = Arc::default();
    let router = axum::Router::new().route(
        "/v1/traces",
        post({
            let received = received.clone();
            move |body: bytes::Bytes| async move {
                let req = ExportTraceServiceRequest::decode(body).unwrap();
                let mut received = received.lock().unwrap();
                for rs in req.resource_spans {
                    for ss in rs.scope_spans {
                        received.extend(ss.spans);
                    }
                }
                ExportTraceServiceResponse::default().encode_to_vec()
            }
        }),
    );
    let listener = bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let http = OtlpHttpDestination::new(&format!("http://{addr}"), [], Signal::Traces);
    let running = start(
        errors_only(),
        Duration::from_millis(100),
        vec![
            forward_otlp(Arc::new(http.unwrap())),
            in_process(&CollectingDestination::store()),
        ],
    );
    // 1 is dropped, 2 kept.
    send(&running, vec![ok(1, 1, 0, MS)]).await;
    send(&running, vec![span(2, 1, 0, MS, status::StatusCode::Error)]).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    running.stop().await;

    let received = received.lock().unwrap();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].trace_id, vec![2; 16]);
    assert!(received[0].end_time_unix_nano > 0);
}

#[tokio::test]
async fn otlp_http_sends_payload_events_without_a_path() {
    use axum::routing::post;
    use encore_telemetry::otlp::export::{OtlpHttpDestination, Signal};

    let paths: Arc<Mutex<Vec<String>>> = Arc::default();
    let record = |path: &'static str| {
        let paths = paths.clone();
        post(move || async move {
            paths.lock().unwrap().push(path.to_string());
            Vec::<u8>::new()
        })
    };
    let router = axum::Router::new()
        .route("/v1/traces", record("/v1/traces"))
        .route("/v1/logs", record("/v1/logs"))
        .route("/custom", record("/custom"));
    let listener = bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    for (endpoint, want) in [
        (format!("http://{addr}"), vec!["/v1/traces", "/v1/logs"]),
        (format!("http://{addr}/custom"), vec!["/custom"]),
    ] {
        paths.lock().unwrap().clear();
        let http = OtlpHttpDestination::new(&endpoint, [], Signal::Traces).unwrap();
        let running = start(
            SamplingPolicy::keep_all(),
            Duration::from_secs(60),
            vec![forward_otlp(Arc::new(http))],
        );
        send(&running, vec![ok(1, 1, 0, MS)]).await;
        send_logs(&running, vec![payload(1, "payload")]).await;
        running.stop().await;
        assert_eq!(*paths.lock().unwrap(), want, "{endpoint}");
    }
}

#[tokio::test(start_paused = true)]
async fn payload_events_follow_their_trace() {
    let store = CollectingDestination::store();
    let otlp_dest = CollectingDestination::new();
    let running = start(
        errors_only(),
        Duration::from_secs(5),
        vec![in_process(&store), otlp(&otlp_dest)],
    );

    send_logs(&running, vec![payload(1, "dropped"), payload(2, "kept")]).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(store.logs().is_empty(), "they wait for the decision");

    send(&running, vec![ok(1, 1, 0, MS)]).await;
    send(&running, vec![span(2, 1, 0, MS, status::StatusCode::Error)]).await;
    tokio::time::sleep(Duration::from_secs(6)).await;
    send_logs(
        &running,
        vec![payload(1, "late dropped"), payload(2, "late kept")],
    )
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    assert_eq!(store.logs(), ["kept", "late kept"]);
    assert_eq!(otlp_dest.logs(), ["kept", "late kept"]);
    assert_eq!(otlp_dest.trace_ids(), vec![TraceId([2; 16])]);
    let metrics = running.metrics.clone();
    running.stop().await;
    let text = metrics.prometheus_text();
    assert!(text.contains("encore_tail_sampler_sampled_out_items_total{service=\"tail-sampler\",signal=\"traces\"} 1\n"));
    assert!(text.contains(
        "encore_tail_sampler_sampled_out_items_total{service=\"tail-sampler\",signal=\"logs\"} 2\n"
    ));
    assert!(text.contains(
        "encore_tail_sampler_downstream_accepted_items_total{service=\"tail-sampler\"} 6\n"
    ));
}

#[tokio::test(start_paused = true)]
async fn downstream_counters_track_partial_acknowledgment_across_a_retry() {
    struct Partial;

    #[async_trait]
    impl export::Destination for Partial {
        fn name(&self) -> &str {
            "partial"
        }

        async fn export(&self, _: &mut OtlpBatch) -> Result<(), ExportError> {
            unreachable!("worker reports partial losses")
        }

        async fn export_with_loss(
            &self,
            batch: &mut OtlpBatch,
            loss: &mut export::ExportLoss,
        ) -> Result<(), ExportError> {
            assert_eq!(batch.log_records(), 1);
            if batch.spans() == 0 {
                return Ok(());
            }
            use encore_telemetry::otlp::metrics::v1::{
                Gauge, Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics, metric,
            };
            assert_eq!(batch.spans(), 2);
            if batch.data_points() == 0 {
                batch.metrics.resource_metrics.push(ResourceMetrics {
                    scope_metrics: vec![ScopeMetrics {
                        metrics: vec![Metric {
                            data: Some(metric::Data::Gauge(Gauge {
                                data_points: vec![NumberDataPoint::default()],
                            })),
                            ..Default::default()
                        }],
                        ..Default::default()
                    }],
                    ..Default::default()
                });
                return Err(tonic::Status::unavailable("retry with the added point").into());
            }
            loss.spans = 1;
            loss.data_points = 1;
            batch.traces.resource_spans.clear();
            batch.metrics.resource_metrics.clear();
            Err(tonic::Status::unavailable("retry the remaining log").into())
        }
    }

    let running = start(
        SamplingPolicy::keep_all(),
        Duration::from_secs(5),
        vec![Arc::new(Partial)],
    );
    send_logs(&running, vec![payload(1, "kept")]).await;
    send(&running, vec![ok(1, 1, 0, MS), ok(1, 2, 0, MS)]).await;
    let metrics = running.metrics.clone();
    running.stop().await;
    let text = metrics.prometheus_text();
    assert!(text.contains(
        "encore_tail_sampler_downstream_accepted_items_total{service=\"tail-sampler\"} 2\n"
    ));
    assert!(text.contains("encore_tail_sampler_unexpected_lost_items_total{service=\"tail-sampler\",reason=\"downstream_rejected\"} 2\n"));
    assert!(text.contains("encore_tail_sampler_unexpected_lost_items_total{service=\"tail-sampler\",reason=\"export_failed\"} 0\n"));
}

fn forward_otlp(destination: Arc<dyn export::Destination>) -> Destination {
    destination
}
