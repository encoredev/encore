//! The pipeline and the meter provider exporting over OTLP/gRPC to local
//! receivers.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use encore_runtimecfg::pb;
use encore_telemetry::metrics::TemporalityPreference;
use encore_telemetry::opentelemetry::metrics::MeterProvider as _;
use encore_telemetry::opentelemetry::trace::{Span as _, Tracer as _};
use encore_telemetry::opentelemetry::{Context, InstrumentationScope, KeyValue};
use encore_telemetry::otlp::collector::logs::v1::logs_service_server::{
    LogsService, LogsServiceServer,
};
use encore_telemetry::otlp::collector::logs::v1::{
    ExportLogsServiceRequest, ExportLogsServiceResponse,
};
use encore_telemetry::otlp::collector::metrics::v1::metrics_service_server::{
    MetricsService, MetricsServiceServer,
};
use encore_telemetry::otlp::collector::metrics::v1::{
    ExportMetricsServiceRequest, ExportMetricsServiceResponse,
};
use encore_telemetry::otlp::collector::trace::v1::trace_service_server::{
    TraceService, TraceServiceServer,
};
use encore_telemetry::otlp::collector::trace::v1::{
    ExportTraceServiceRequest, ExportTraceServiceResponse,
};
use encore_telemetry::otlp::common::v1::any_value::Value;
use encore_telemetry::otlp::export::DestinationError;
use encore_telemetry::otlp::logs::v1::LogRecord;
use encore_telemetry::otlp::metrics::v1::{AggregationTemporality, metric, number_data_point};
use encore_telemetry::{
    BatchConfig, CollectingExporter, ExportConfig, Exporter as _, Item, Limits, LogItem,
    MeterProvider, MetricsConfig, MetricsExporter as _, NewExporterError, OtlpExporter,
    OtlpMetricsExporter, Pipeline, Resource, ResourceConfig, semconv,
};

#[derive(Default)]
struct Receiver {
    requests: Mutex<Vec<ExportTraceServiceRequest>>,
    logs: Mutex<Vec<ExportLogsServiceRequest>>,
    metrics: Mutex<Vec<ExportMetricsServiceRequest>>,
    hits: AtomicUsize,
    /// Requests answered `Unavailable` before accepting.
    fail_first: usize,
    /// Trace export requests are never answered.
    hang: bool,
    /// Metrics export requests are never answered.
    hang_metrics: bool,
}

struct Service(Arc<Receiver>);

#[tonic::async_trait]
impl TraceService for Service {
    async fn export(
        &self,
        request: tonic::Request<ExportTraceServiceRequest>,
    ) -> Result<tonic::Response<ExportTraceServiceResponse>, tonic::Status> {
        let hit = self.0.hits.fetch_add(1, Ordering::SeqCst);
        if self.0.hang {
            std::future::pending::<()>().await;
        }
        if hit < self.0.fail_first {
            return Err(tonic::Status::unavailable("not yet"));
        }
        self.0.requests.lock().unwrap().push(request.into_inner());
        Ok(tonic::Response::new(ExportTraceServiceResponse::default()))
    }
}

#[tonic::async_trait]
impl LogsService for Service {
    async fn export(
        &self,
        request: tonic::Request<ExportLogsServiceRequest>,
    ) -> Result<tonic::Response<ExportLogsServiceResponse>, tonic::Status> {
        self.0.logs.lock().unwrap().push(request.into_inner());
        Ok(tonic::Response::new(ExportLogsServiceResponse::default()))
    }
}

#[tonic::async_trait]
impl MetricsService for Service {
    async fn export(
        &self,
        request: tonic::Request<ExportMetricsServiceRequest>,
    ) -> Result<tonic::Response<ExportMetricsServiceResponse>, tonic::Status> {
        if self.0.hang_metrics {
            std::future::pending::<()>().await;
        }
        self.0.metrics.lock().unwrap().push(request.into_inner());
        Ok(tonic::Response::new(ExportMetricsServiceResponse::default()))
    }
}

/// A receiver on a free port and its endpoint.
async fn serve(fail_first: usize) -> (Arc<Receiver>, String) {
    serve_receiver(Receiver {
        fail_first,
        ..Default::default()
    })
    .await
}

async fn serve_receiver(r: Receiver) -> (Arc<Receiver>, String) {
    let r = Arc::new(r);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let incoming = tonic::transport::server::TcpIncoming::from(listener).with_nodelay(Some(true));
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(TraceServiceServer::new(Service(r.clone())))
            .add_service(LogsServiceServer::new(Service(r.clone())))
            .add_service(MetricsServiceServer::new(Service(r.clone())))
            .serve_with_incoming(incoming),
    );
    (r, endpoint)
}

fn resource() -> Resource {
    Resource::with_otel_resource_attributes(
        &ResourceConfig {
            service_name: "svc".into(),
            ..Default::default()
        },
        None,
    )
}

/// An exporter to each of `endpoints` over OTLP/gRPC.
fn exporter(endpoints: &[&str]) -> OtlpExporter {
    use pb::OtlpGrpc;
    use pb::telemetry_destination::Kind as K;
    let destinations: Vec<_> = endpoints
        .iter()
        .map(|endpoint| pb::TelemetryDestination {
            rid: "test".into(),
            kind: Some(K::OtlpGrpc(OtlpGrpc {
                auth: None,
                endpoint: endpoint.to_string(),
                ..Default::default()
            })),
        })
        .collect();
    OtlpExporter::from_proto(
        &destinations,
        ExportConfig::default(),
        &tokio::runtime::Handle::current(),
        |err| panic!("{err}"),
    )
    .unwrap()
}

/// Records one span, started then ended, and shuts the pipeline down.
async fn record(endpoint: String) -> Arc<OtlpExporter> {
    let resource = resource();
    let exporter = Arc::new(exporter(&[&endpoint]));
    let p = Pipeline::start(
        resource,
        exporter.clone(),
        &tokio::runtime::Handle::current(),
        Limits::default(),
        1.0,
        BatchConfig::default(),
        BatchConfig::default(),
    );
    p.tracer().start_with_context("op", &Context::new()).end();
    p.shutdown().await;
    exporter
}

/// Every span `r` received.
fn spans(r: &Receiver) -> Vec<encore_telemetry::otlp::trace::v1::Span> {
    let reqs = r.requests.lock().unwrap();
    reqs.iter()
        .flat_map(|r| &r.resource_spans)
        .flat_map(|rs| &rs.scope_spans)
        .flat_map(|ss| ss.spans.clone())
        .collect()
}

/// Every log record `r` received.
fn records(r: &Receiver) -> Vec<LogRecord> {
    let reqs = r.logs.lock().unwrap();
    reqs.iter()
        .flat_map(|r| &r.resource_logs)
        .flat_map(|rl| &rl.scope_logs)
        .flat_map(|sl| sl.log_records.clone())
        .collect()
}

#[tokio::test]
async fn exports_the_finished_span() {
    let (r, endpoint) = serve(0).await;
    let exporter = record(endpoint).await;
    assert_eq!(exporter.failed_exports(), 0);

    let reqs = r.requests.lock().unwrap();
    let resource_spans: Vec<_> = reqs.iter().flat_map(|r| &r.resource_spans).collect();
    assert_eq!(resource_spans.len(), 1);
    let rs = resource_spans[0];
    let service_name = rs
        .resource
        .as_ref()
        .unwrap()
        .attributes
        .iter()
        .find(|kv| kv.key == "service.name")
        .and_then(|kv| kv.value.as_ref()?.value.as_ref());
    assert_eq!(service_name, Some(&Value::StringValue("svc".into())));

    assert_eq!(rs.scope_spans.len(), 1);
    let ss = &rs.scope_spans[0];
    assert_eq!(ss.scope.as_ref().unwrap().name, "encore.sdk");
    let [ended] = ss.spans.as_slice() else {
        panic!("want one span, got {}", ss.spans.len());
    };
    assert!(ended.end_time_unix_nano > 0);
}

#[tokio::test]
async fn retries_unavailable() {
    let (r, endpoint) = serve(2).await;
    let exporter = record(endpoint).await;
    assert_eq!(r.hits.load(Ordering::SeqCst), 3);
    assert_eq!(r.requests.lock().unwrap().len(), 1);
    assert_eq!(exporter.failed_exports(), 0);
}

#[tokio::test]
async fn drops_after_retry_budget() {
    let (r, endpoint) = serve(usize::MAX).await;
    let exporter = tokio::time::timeout(Duration::from_secs(10), record(endpoint))
        .await
        .expect("worker stuck");
    assert_eq!(r.hits.load(Ordering::SeqCst), 5);
    assert_eq!(exporter.failed_exports(), 1);
}

#[tokio::test]
async fn every_destination_gets_every_span_and_a_failing_or_hanging_one_holds_up_none() {
    let (a, a_endpoint) = serve(0).await;
    let (b, b_endpoint) = serve(0).await;
    let (failing, failing_endpoint) = serve(usize::MAX).await;
    let (hanging, hanging_endpoint) = serve_receiver(Receiver {
        hang: true,
        ..Default::default()
    })
    .await;
    let exporter = Arc::new(exporter(&[
        &a_endpoint,
        &failing_endpoint,
        &hanging_endpoint,
        &b_endpoint,
    ]));
    let p = Pipeline::start(
        resource(),
        exporter.clone(),
        &tokio::runtime::Handle::current(),
        Limits::default(),
        1.0,
        BatchConfig {
            max_batch_items: 1,
            ..BatchConfig::default()
        },
        BatchConfig::default(),
    );
    for _ in 0..3 {
        p.tracer().start_with_context("op", &Context::new()).end();
    }

    let received = async {
        while spans(&a).len() < 3 || spans(&b).len() < 3 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), received)
        .await
        .expect("the healthy destinations got every span");
    assert!(failing.hits.load(Ordering::SeqCst) >= 1);
    assert!(spans(&failing).is_empty());
    assert!(hanging.hits.load(Ordering::SeqCst) >= 1);
    assert!(spans(&hanging).is_empty());
}

#[tokio::test]
async fn a_full_destination_queue_counts_as_pipeline_drops() {
    use pb::OtlpGrpc;
    use pb::telemetry_destination::Kind as K;
    let (hanging, endpoint) = serve_receiver(Receiver {
        hang: true,
        ..Default::default()
    })
    .await;
    let destination = pb::TelemetryDestination {
        rid: "test".into(),
        kind: Some(K::OtlpGrpc(OtlpGrpc {
            auth: None,
            endpoint,
            ..Default::default()
        })),
    };
    let exporter = OtlpExporter::from_proto(
        &[destination],
        ExportConfig {
            queue_items: 1,
            ..ExportConfig::default()
        },
        &tokio::runtime::Handle::current(),
        |err| panic!("{err}"),
    )
    .unwrap();
    let p = Pipeline::start(
        resource(),
        Arc::new(exporter),
        &tokio::runtime::Handle::current(),
        Limits::default(),
        1.0,
        BatchConfig {
            max_batch_items: 1,
            ..BatchConfig::default()
        },
        BatchConfig::default(),
    );
    let hung = async {
        while hanging.hits.load(Ordering::SeqCst) == 0 {
            p.tracer().start_with_context("op", &Context::new()).end();
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(5), hung)
        .await
        .expect("the destination got an export");
    // One in flight, one queued: the rest do not fit.
    for _ in 0..3 {
        p.tracer().start_with_context("op", &Context::new()).end();
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(p.dropped() >= 2, "dropped {}", p.dropped());
}

/// The items of eight root spans, each its own trace, started and ended.
async fn items() -> Vec<Item> {
    let collected = CollectingExporter::default();
    let p = Pipeline::start(
        resource(),
        Arc::new(collected.clone()),
        &tokio::runtime::Handle::current(),
        Limits::default(),
        1.0,
        BatchConfig::default(),
        BatchConfig::default(),
    );
    for _ in 0..8 {
        p.tracer().start_with_context("op", &Context::new()).end();
    }
    p.shutdown().await;
    collected.items()
}

/// Exports `items` to `endpoint`.
async fn exporter_for_items(endpoint: &str, items: Vec<Item>) {
    let exporter = exporter(&[endpoint]);
    exporter.export(&resource(), items);
    exporter.flush().await;
    assert_eq!(exporter.failed_exports(), 0);
}

/// `items` and a payload event in the trace of each of their spans, then
/// one without a trace; and the payload events' trace ids.
fn payload_events(items: &[Item]) -> (Vec<Item>, Vec<Vec<u8>>) {
    let scope = Arc::new(InstrumentationScope::builder("encore").build());
    let event = |trace_id: Vec<u8>, span_id: Vec<u8>| {
        Item::Log(LogItem {
            scope: scope.clone(),
            record: LogRecord {
                event_name: semconv::event::ENCORE_PAYLOAD.into(),
                trace_id,
                span_id,
                ..Default::default()
            },
        })
    };
    let mut out = items.to_vec();
    let mut traces = Vec::new();
    for item in items {
        let span = &item.span().unwrap().span;
        out.push(event(span.trace_id.clone(), span.span_id.clone()));
        traces.push(span.trace_id.clone());
    }
    out.push(event(Vec::new(), Vec::new()));
    traces.push(Vec::new());
    (out, traces)
}

#[tokio::test]
async fn a_destination_gets_every_item() {
    let (r, endpoint) = serve(0).await;
    let items = items().await;
    let spans_sent = items.len();
    let (items, traces) = payload_events(&items);
    exporter_for_items(&endpoint, items).await;

    assert_eq!(spans(&r).len(), spans_sent);
    let got: Vec<_> = records(&r).into_iter().map(|e| e.trace_id).collect();
    assert_eq!(got, traces);
}

#[tokio::test]
async fn an_unusable_destination_is_skipped() {
    use pb::telemetry_destination::Kind as K;
    use pb::{OtlpGrpc, OtlpHttp};
    let dest = |kind| pb::TelemetryDestination {
        rid: "d".into(),
        kind,
    };
    let unset = pb::SecretData {
        source: Some(pb::secret_data::Source::Env(
            "ENCORE_TELEMETRY_UNSET_HEADER".into(),
        )),
        ..Default::default()
    };
    let unresolved = Some(K::OtlpHttp(OtlpHttp {
        auth: Some(pb::RequestAuth {
            method: Some(pb::request_auth::Method::Header(pb::HeaderAuth {
                headers: [("authorization".to_string(), unset)].into(),
                ..Default::default()
            })),
        }),
        endpoint: "https://localhost:4318".into(),
        ..Default::default()
    }));
    let (r, endpoint) = serve(0).await;
    let usable = Some(K::OtlpGrpc(OtlpGrpc {
        auth: None,
        endpoint,
        ..Default::default()
    }));

    let mut skipped = Vec::new();
    let exporter = OtlpExporter::from_proto(
        &[dest(None), dest(unresolved), dest(usable)],
        ExportConfig::default(),
        &tokio::runtime::Handle::current(),
        |err| skipped.push(err),
    )
    .expect("the usable destination");
    assert!(
        matches!(
            skipped.as_slice(),
            [
                NewExporterError::Destination(DestinationError::NoKind { .. }),
                NewExporterError::Destination(DestinationError::Config { .. })
            ]
        ),
        "{skipped:?}"
    );

    let items = items().await;
    let sent = items.len();
    exporter.export(&resource(), items);
    exporter.flush().await;
    assert_eq!(spans(&r).len(), sent);

    let none = OtlpExporter::from_proto(
        &[dest(None)],
        ExportConfig::default(),
        &tokio::runtime::Handle::current(),
        |_| {},
    );
    assert!(none.is_none(), "no usable destination");
}

/// A metrics exporter to each of `destinations`, an endpoint and its
/// temporality, over OTLP/gRPC.
fn metrics_exporter(
    destinations: &[(&str, TemporalityPreference)],
    config: &MetricsConfig,
) -> OtlpMetricsExporter {
    use pb::OtlpGrpc;
    use pb::metrics_provider::Temporality as T;
    use pb::telemetry_destination::Kind as K;
    let destinations: Vec<_> = (destinations.iter())
        .map(|(endpoint, temporality)| pb::MetricsProvider {
            collection_interval: None,

            temporality: match temporality {
                TemporalityPreference::Cumulative => T::Cumulative,
                TemporalityPreference::Delta => T::Delta,
            }
            .into(),
            ..encore_runtimecfg::pb::MetricsProvider::from(pb::TelemetryDestination {
                rid: "metrics".into(),
                kind: Some(K::OtlpGrpc(OtlpGrpc {
                    auth: None,
                    endpoint: endpoint.to_string(),
                    ..Default::default()
                })),
            })
        })
        .collect();
    OtlpMetricsExporter::from_proto(
        &destinations,
        config,
        ExportConfig::default(),
        &tokio::runtime::Handle::current(),
        |err| panic!("{err}"),
    )
    .unwrap()
}

/// A meter provider exporting to `endpoint` over OTLP/gRPC every `interval`.
fn meter_provider(
    endpoint: &str,
    temporality: TemporalityPreference,
    interval: Duration,
) -> MeterProvider {
    let config = MetricsConfig {
        interval,
        ..Default::default()
    };
    MeterProvider::start(
        config,
        resource(),
        Arc::new(metrics_exporter(&[(endpoint, temporality)], &config)),
        &tokio::runtime::Handle::current(),
    )
}

/// Every metric `r` received named `name`, in order.
fn received(r: &Receiver, name: &str) -> Vec<encore_telemetry::otlp::metrics::v1::Metric> {
    let reqs = r.metrics.lock().unwrap();
    reqs.iter()
        .flat_map(|r| &r.resource_metrics)
        .flat_map(|rm| &rm.scope_metrics)
        .flat_map(|sm| &sm.metrics)
        .filter(|m| m.name == name)
        .cloned()
        .collect()
}

/// A sum's single point's integer value and the sum's temporality.
fn sum_point(m: &encore_telemetry::otlp::metrics::v1::Metric) -> (i64, i32) {
    let Some(metric::Data::Sum(sum)) = &m.data else {
        panic!("not a sum: {m:?}");
    };
    assert!(sum.is_monotonic);
    let Some(number_data_point::Value::AsInt(v)) = sum.data_points[0].value else {
        panic!("not an int: {sum:?}");
    };
    (v, sum.aggregation_temporality)
}

#[tokio::test]
async fn exports_a_counter_and_a_histogram() {
    let (r, endpoint) = serve(0).await;
    let provider = meter_provider(
        &endpoint,
        TemporalityPreference::Cumulative,
        Duration::from_secs(3600),
    );
    let meter = provider.meter_with_scope(
        InstrumentationScope::builder("lib")
            .with_version("1.0")
            .build(),
    );
    let counter = meter.u64_counter("requests").with_unit("{request}").build();
    let histogram = meter
        .f64_histogram("latency")
        .with_unit("s")
        .with_boundaries(vec![0.1, 1.0])
        .build();
    counter.add(2, &[KeyValue::new("route", "/a")]);
    histogram.record(0.5, &[KeyValue::new("route", "/a")]);
    histogram.record(2.0, &[KeyValue::new("route", "/a")]);
    provider.shutdown().await;

    let reqs = r.metrics.lock().unwrap().clone();
    assert_eq!(reqs.len(), 1, "one export, at shutdown");
    let rm = &reqs[0].resource_metrics[0];
    let service = rm
        .resource
        .as_ref()
        .unwrap()
        .attributes
        .iter()
        .find(|a| a.key == "service.name");
    assert!(service.is_some(), "the resource names the service");
    let sm = &rm.scope_metrics[0];
    assert_eq!(sm.scope.as_ref().unwrap().name, "lib");
    assert_eq!(sm.scope.as_ref().unwrap().version, "1.0");

    let requests = &received(&r, "requests")[0];
    assert_eq!(requests.unit, "{request}");
    assert_eq!(
        sum_point(requests),
        (2, AggregationTemporality::Cumulative as i32)
    );
    let latency = &received(&r, "latency")[0];
    let Some(metric::Data::Histogram(h)) = &latency.data else {
        panic!("not a histogram: {latency:?}");
    };
    let p = &h.data_points[0];
    assert_eq!(p.explicit_bounds, [0.1, 1.0]);
    assert_eq!(p.bucket_counts, [0, 1, 1]);
    assert_eq!(
        (p.count, p.sum, p.min, p.max),
        (2, Some(2.5), Some(0.5), Some(2.0))
    );
    assert_eq!(p.attributes[0].key, "route");
    assert!(p.start_time_unix_nano > 0 && p.time_unix_nano >= p.start_time_unix_nano);
}

/// Adds 1, then 2, exporting after each to a destination per temporality
/// in `temporalities`, then shuts down: the values each received.
async fn two_collections(
    temporalities: &[TemporalityPreference],
    overridden: Option<TemporalityPreference>,
) -> Vec<Vec<(i64, i32)>> {
    let mut receivers = Vec::new();
    for _ in temporalities {
        receivers.push(serve(0).await);
    }
    let destinations: Vec<_> = (receivers.iter().zip(temporalities))
        .map(|((_, endpoint), t)| (endpoint.as_str(), *t))
        .collect();
    let config = MetricsConfig {
        temporality: overridden,
        interval: Duration::from_millis(200),
        ..Default::default()
    };
    let provider = MeterProvider::start(
        config,
        resource(),
        Arc::new(metrics_exporter(&destinations, &config)),
        &tokio::runtime::Handle::current(),
    );
    let counter = provider.meter("m").u64_counter("c").build();
    counter.add(1, &[]);
    // One collection per interval; wait for each to arrive everywhere.
    let arrived = |n: usize| {
        let receivers: Vec<_> = receivers.iter().map(|(r, _)| r.clone()).collect();
        async move {
            while receivers.iter().any(|r| received(r, "c").len() < n) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(5), arrived(1))
        .await
        .unwrap();
    counter.add(2, &[]);
    tokio::time::timeout(Duration::from_secs(5), arrived(2))
        .await
        .unwrap();
    provider.shutdown().await;
    (receivers.iter())
        .map(|(r, _)| received(r, "c").iter().take(2).map(sum_point).collect())
        .collect()
}

#[tokio::test]
async fn each_destination_gets_its_temporality() {
    use TemporalityPreference::{Cumulative, Delta};
    let cumulative = AggregationTemporality::Cumulative as i32;
    let delta = AggregationTemporality::Delta as i32;
    assert_eq!(
        two_collections(&[Cumulative, Delta, Cumulative], None).await,
        [
            [(1, cumulative), (3, cumulative)],
            [(1, delta), (2, delta)],
            [(1, cumulative), (3, cumulative)],
        ]
    );
}

#[tokio::test]
async fn an_overriding_temporality_applies_to_every_destination() {
    use TemporalityPreference::{Cumulative, Delta};
    let delta = AggregationTemporality::Delta as i32;
    assert_eq!(
        two_collections(&[Cumulative, Delta], Some(Delta)).await,
        [[(1, delta), (2, delta)], [(1, delta), (2, delta)]]
    );
}

#[tokio::test]
async fn a_slow_destination_delays_neither_another_nor_collections_and_drops_after_the_timeout() {
    use TemporalityPreference::Cumulative;
    let (fast, fast_endpoint) = serve(0).await;
    let (slow, slow_endpoint) = serve_receiver(Receiver {
        hang_metrics: true,
        ..Default::default()
    })
    .await;
    let config = MetricsConfig {
        interval: Duration::from_millis(50),
        export_timeout: Duration::from_secs(1),
        ..Default::default()
    };
    let exporter = Arc::new(metrics_exporter(
        &[(&fast_endpoint, Cumulative), (&slow_endpoint, Cumulative)],
        &config,
    ));
    assert_eq!(exporter.temporalities(), [Cumulative], "one conversion");
    let start = tokio::time::Instant::now();
    let provider = MeterProvider::start(
        config,
        resource(),
        exporter.clone(),
        &tokio::runtime::Handle::current(),
    );
    provider.meter("m").u64_counter("c").build().add(1, &[]);
    // Waiting on the slow one, five collections would take five seconds.
    tokio::time::timeout(Duration::from_millis(900), async {
        while received(&fast, "c").len() < 5 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("collections and the fast destination wait on the slow one");
    assert_eq!(exporter.stats().failures, 0, "not yet timed out");

    tokio::time::timeout(Duration::from_secs(5), async {
        while exporter.stats().failures == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the slow destination drops what is late");
    assert!(start.elapsed() >= Duration::from_secs(1));
    assert!(received(&slow, "c").is_empty());

    let shutdown = tokio::time::Instant::now();
    provider.shutdown().await;
    assert!(
        shutdown.elapsed() <= Duration::from_millis(1500),
        "the last export waits up to the timeout: {:?}",
        shutdown.elapsed()
    );
}

#[tokio::test]
async fn shutdown_exports_what_was_measured_since_the_last_collection() {
    let (r, endpoint) = serve(0).await;
    let provider = meter_provider(
        &endpoint,
        TemporalityPreference::Delta,
        Duration::from_secs(3600),
    );
    let counter = provider.meter("m").u64_counter("c").build();
    counter.add(5, &[]);
    provider.shutdown().await;
    counter.add(7, &[]);
    provider.shutdown().await;
    let values: Vec<_> = received(&r, "c").iter().map(sum_point).collect();
    assert_eq!(
        values,
        [(5, AggregationTemporality::Delta as i32)],
        "nothing after shutdown"
    );
}

#[tokio::test]
async fn a_provider_with_nothing_measured_exports_nothing() {
    let (r, endpoint) = serve(0).await;
    let provider = meter_provider(
        &endpoint,
        TemporalityPreference::Cumulative,
        Duration::from_millis(20),
    );
    provider.meter("m").u64_counter("c").build();
    tokio::time::sleep(Duration::from_millis(100)).await;
    provider.shutdown().await;
    assert!(r.metrics.lock().unwrap().is_empty());
}

#[tokio::test]
async fn destinations_export_at_independent_intervals_without_losing_deltas() {
    use pb::OtlpGrpc;
    use pb::telemetry_destination::Kind;
    let (fast, fast_endpoint) = serve(0).await;
    let (slow, slow_endpoint) = serve(0).await;
    let destinations: Vec<_> = [(fast_endpoint, 50), (slow_endpoint, 500)]
        .into_iter()
        .map(|(endpoint, millis)| pb::MetricsProvider {
            temporality: pb::metrics_provider::Temporality::Delta.into(),

            collection_interval: Some(Duration::from_millis(millis).try_into().unwrap()),
            ..encore_runtimecfg::pb::MetricsProvider::from(pb::TelemetryDestination {
                rid: endpoint.clone(),
                kind: Some(Kind::OtlpGrpc(OtlpGrpc {
                    auth: None,
                    endpoint,
                    ..Default::default()
                })),
            })
        })
        .collect();
    let config = MetricsConfig::default();
    let exporter = Arc::new(
        OtlpMetricsExporter::from_proto(
            &destinations,
            &config,
            ExportConfig::default(),
            &tokio::runtime::Handle::current(),
            |e| panic!("{e}"),
        )
        .unwrap(),
    );
    let provider = MeterProvider::start(
        config,
        resource(),
        exporter,
        &tokio::runtime::Handle::current(),
    );
    let meter = provider.meter("m");
    let counter = meter.u64_counter("c").build();
    let histogram = meter.f64_histogram("h").build();
    let observations = Arc::new(AtomicUsize::new(0));
    let observed = observations.clone();
    let _observable = meter
        .u64_observable_counter("observed")
        .with_callback(move |o| {
            o.observe(observed.fetch_add(1, Ordering::SeqCst) as u64 + 1, &[]);
        })
        .build();
    counter.add(1, &[]);
    histogram.record(1.0, &[]);
    tokio::time::timeout(Duration::from_secs(5), async {
        while received(&fast, "observed").len() < 3 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(received(&slow, "observed").is_empty());
    counter.add(2, &[]);
    histogram.record(2.0, &[]);
    tokio::time::timeout(Duration::from_secs(5), async {
        while received(&slow, "observed").is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert!(received(&fast, "observed").len() > received(&slow, "observed").len());
    counter.add(4, &[]);
    histogram.record(4.0, &[]);
    provider.shutdown().await;
    for receiver in [&fast, &slow] {
        assert_eq!(
            received(receiver, "c")
                .iter()
                .map(|m| sum_point(m).0)
                .sum::<i64>(),
            7
        );
        assert_eq!(
            received(receiver, "observed")
                .iter()
                .map(|m| sum_point(m).0)
                .sum::<i64>(),
            observations.load(Ordering::SeqCst) as i64
        );
        let count: u64 = received(receiver, "h")
            .iter()
            .map(|m| match &m.data {
                Some(metric::Data::Histogram(h)) => {
                    h.data_points.iter().map(|p| p.count).sum::<u64>()
                }
                _ => panic!("not a histogram"),
            })
            .sum();
        assert_eq!(count, 3);
    }
}
