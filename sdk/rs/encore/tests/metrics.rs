//! An app's metrics reach its metrics destination: Encore metrics under the
//! meter `encore`, a service's own named `<service>.<name>`, the OTel API's
//! under their own once the app installs Encore's meter provider as the
//! global. The test re-runs this binary as the app, exporting to an
//! in-process OTLP receiver, and stops it with SIGTERM, which exports what it
//! recorded.

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use encore::metrics::{Counter, Gauge, HistogramGroup, Labels, UpDownCounter};
use encore_runtimecfg::pb;
use encore_telemetry::otlp::collector::metrics::v1::metrics_service_server::{
    MetricsService, MetricsServiceServer,
};
use encore_telemetry::otlp::collector::metrics::v1::{
    ExportMetricsServiceRequest, ExportMetricsServiceResponse,
};
use encore_telemetry::otlp::common::v1::KeyValue;
use encore_telemetry::otlp::common::v1::any_value::Value;
use encore_telemetry::otlp::metrics::v1::metric::Data;
use encore_telemetry::otlp::metrics::v1::number_data_point;

/// Set in the app process.
const APP_ENV: &str = "ENCORE_METRICS_TEST_APP";

#[derive(Labels)]
struct Outcome {
    method: &'static str,
    status: u16,
}

/// Orders placed.
static ORDERS: Counter = Counter::new("orders_placed").unit("{order}");

static IN_FLIGHT: UpDownCounter = UpDownCounter::new("requests_in_flight").shared();

static JOBS: Gauge = Gauge::new("jobs_queued").global();

static LATENCY: HistogramGroup<Outcome> = HistogramGroup::new("request_latency")
    .unit("s")
    .buckets(&[0.1, 1.0]);

/// What the receiver was sent.
#[derive(Default, Clone)]
struct Receiver {
    requests: Arc<Mutex<Vec<ExportMetricsServiceRequest>>>,
}

#[tonic::async_trait]
impl MetricsService for Receiver {
    async fn export(
        &self,
        request: tonic::Request<ExportMetricsServiceRequest>,
    ) -> Result<tonic::Response<ExportMetricsServiceResponse>, tonic::Status> {
        self.requests.lock().unwrap().push(request.into_inner());
        Ok(tonic::Response::new(ExportMetricsServiceResponse::default()))
    }
}

fn runtime_config(destination: String) -> String {
    let cfg = pb::RuntimeConfig {
        environment: Some(pb::Environment {
            app_id: "app".into(),
            env_name: "test".into(),
            ..Default::default()
        }),
        deployment: Some(pb::Deployment {
            hosted_services: vec![pb::HostedService {
                name: "svc".into(),
                ..Default::default()
            }],
            observability: Some(pb::Observability {
                metrics: vec![pb::MetricsProvider {
                    ..encore_runtimecfg::pb::MetricsProvider::from(pb::TelemetryDestination {
                        rid: "metrics".into(),
                        kind: Some(pb::telemetry_destination::Kind::OtlpGrpc(pb::OtlpGrpc {
                            auth: None,
                            endpoint: destination,
                            ..Default::default()
                        })),
                    })
                }],

                telemetry: Some(pb::Telemetry {
                    ..Default::default()
                }),

                ..Default::default()
            }),
            graceful_shutdown: Some(pb::GracefulShutdown {
                total: Some(Duration::from_secs(5).try_into().unwrap()),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    encore_runtimecfg::encoding::encode_env_value(&cfg)
}

/// The app: records, then serves until it is stopped.
#[test]
fn app() {
    if std::env::var_os(APP_ENV).is_none() {
        return;
    }
    encore::builder()
        .without_logging()
        .without_tracing()
        .start()
        .unwrap();
    ORDERS.increment();
    ORDERS.add(2);
    IN_FLIGHT.increment();
    IN_FLIGHT.increment();
    IN_FLIGHT.decrement();
    JOBS.set(7.0);
    let ok = LATENCY.with(&Outcome {
        method: "GET",
        status: 200,
    });
    ok.record(0.05);
    ok.record(0.5);
    // Not exported: the runtime installs no global meter provider.
    encore::opentelemetry::global::meter("app")
        .u64_counter("before_install")
        .build()
        .add(1, &[]);
    encore::opentelemetry::global::set_meter_provider(encore::metrics::meter_provider());
    let calls = encore::opentelemetry::global::meter("app")
        .u64_counter("calls")
        .build();
    calls.add(
        4,
        &[encore::opentelemetry::KeyValue::new("route", "/users")],
    );

    // Before it says it is ready: the stop signal begins Encore's shutdown,
    // which exports what was recorded and exits.
    encore::shutdown::watch_signals();
    use std::io::Write;
    let mut out = std::io::stdout();
    writeln!(out, "\nready").unwrap();
    out.flush().unwrap();
    loop {
        std::thread::park();
    }
}

#[test]
fn metrics_reach_the_metrics_provider() {
    if std::env::var_os(APP_ENV).is_some() {
        return;
    }
    let rt = tokio::runtime::Runtime::new().unwrap();
    let receiver = Receiver::default();
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    {
        let _guard = rt.enter();
        let incoming =
            tonic::transport::server::TcpIncoming::from(listener).with_nodelay(Some(true));
        rt.spawn(
            tonic::transport::Server::builder()
                .add_service(MetricsServiceServer::new(receiver.clone()))
                .serve_with_incoming(incoming),
        );
    }

    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["app", "--exact", "--nocapture", "--test-threads=1"])
        .env(APP_ENV, "1")
        .env("ENCORE_RUNTIME_CONFIG", runtime_config(endpoint))
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    loop {
        match lines.next() {
            Some(Ok(line)) if line.trim() == "ready" => break,
            Some(Ok(_)) => continue,
            _ => panic!("app exited before it was ready: {:?}", child.wait()),
        }
    }
    let killed = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    std::thread::spawn(move || lines.for_each(drop));
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if std::time::Instant::now() > deadline {
            child.kill().unwrap();
            panic!("app did not exit after SIGTERM");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(status.success(), "app exited with {status}");
    drop(rt);

    let requests = receiver.requests.lock().unwrap();
    let resource_metrics: Vec<_> = requests.iter().flat_map(|r| &r.resource_metrics).collect();
    assert!(!resource_metrics.is_empty(), "nothing exported");
    let service = resource_metrics[0]
        .resource
        .as_ref()
        .unwrap()
        .attributes
        .iter()
        .find(|kv| kv.key == "service.name")
        .and_then(|kv| kv.value.as_ref()?.value.clone());
    assert_eq!(service, Some(Value::StringValue("svc".into())));

    let metric = |scope: &str, name: &str| {
        resource_metrics
            .iter()
            .flat_map(|rm| &rm.scope_metrics)
            .filter(|sm| sm.scope.as_ref().is_some_and(|s| s.name == scope))
            .flat_map(|sm| &sm.metrics)
            .find(|m| m.name == name)
            .unwrap_or_else(|| panic!("{scope} exported no {name}"))
            .clone()
    };
    let encore_scope = resource_metrics
        .iter()
        .flat_map(|rm| &rm.scope_metrics)
        .find_map(|sm| sm.scope.as_ref().filter(|s| s.name == "encore.sdk"))
        .expect("the encore meter");
    assert_eq!(encore_scope.version, env!("CARGO_PKG_VERSION"));

    let number = |data: &Option<Data>| -> (Vec<KeyValue>, number_data_point::Value) {
        let points = match data {
            Some(Data::Sum(sum)) => &sum.data_points,
            Some(Data::Gauge(gauge)) => &gauge.data_points,
            other => panic!("not a sum or gauge: {other:?}"),
        };
        let [point] = &points[..] else {
            panic!("one point: {points:?}");
        };
        (point.attributes.clone(), point.value.unwrap())
    };

    let orders = metric("encore.sdk", "svc.orders_placed");
    assert_eq!(orders.unit, "{order}");
    assert!(matches!(&orders.data, Some(Data::Sum(s)) if s.is_monotonic));
    assert_eq!(
        number(&orders.data),
        (vec![], number_data_point::Value::AsInt(3))
    );

    let in_flight = metric("encore.sdk", "requests_in_flight");
    assert!(matches!(&in_flight.data, Some(Data::Sum(s)) if !s.is_monotonic));
    assert_eq!(
        number(&in_flight.data).1,
        number_data_point::Value::AsInt(1)
    );

    let jobs = metric("encore.sdk", "jobs_queued");
    assert!(matches!(jobs.data, Some(Data::Gauge(_))));
    assert_eq!(
        number(&jobs.data).1,
        number_data_point::Value::AsDouble(7.0)
    );

    let latency = metric("encore.sdk", "svc.request_latency");
    assert_eq!(latency.unit, "s");
    let Some(Data::Histogram(histogram)) = &latency.data else {
        panic!("not a histogram: {latency:?}");
    };
    let point = &histogram.data_points[0];
    assert_eq!(point.explicit_bounds, [0.1, 1.0]);
    assert_eq!(point.bucket_counts, [1, 1, 0]);
    let attributes: Vec<(String, Option<Value>)> = point
        .attributes
        .iter()
        .map(|kv| {
            (
                kv.key.clone(),
                kv.value.as_ref().and_then(|v| v.value.clone()),
            )
        })
        .collect();
    assert_eq!(
        attributes,
        [
            ("method".into(), Some(Value::StringValue("GET".into()))),
            ("status".into(), Some(Value::IntValue(200))),
        ]
    );

    let calls = metric("app", "calls");
    let (attributes, value) = number(&calls.data);
    assert_eq!(attributes[0].key, "route");
    assert_eq!(value, number_data_point::Value::AsInt(4));
    assert!(
        !resource_metrics
            .iter()
            .flat_map(|rm| &rm.scope_metrics)
            .flat_map(|sm| &sm.metrics)
            .any(|m| m.name == "before_install"),
        "recorded through a global the runtime installed"
    );
}
