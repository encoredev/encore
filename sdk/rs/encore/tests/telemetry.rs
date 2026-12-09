use encore::opentelemetry::Context;
use encore::opentelemetry::trace::{SpanContext, TraceContextExt, Tracer as _};
use tracing_subscriber::layer::SubscriberExt;

#[path = "support/http_routes.rs"]
mod http_routes;

#[test]
fn application_spans_parent_resources_and_restore_context_across_polls() {
    use encore::opentelemetry::trace::{Span as _, SpanId, TraceFlags, TraceId, TraceState};
    use encore_telemetry::otlp::trace::v1::Span as ExportedSpan;
    use tracing::Instrument;
    use tracing_opentelemetry::OpenTelemetrySpanExt as _;

    let rt = tokio::runtime::Runtime::new().unwrap();
    let (receiver, endpoint) = serve_collector(&rt);
    let redis = rt.block_on(encore_miniredis::Miniredis::run()).unwrap();
    // SAFETY: set before anything in this test binary reads the environment.
    unsafe {
        std::env::set_var(
            "ENCORE_RUNTIME_CONFIG",
            runtime_config(&endpoint, &redis.addr().to_string()),
        );
    }
    // Initialize outside the test harness's named thread, as an application.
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

    struct Observe;
    impl<S> tracing_subscriber::Layer<S> for Observe
    where
        S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
    {
        fn on_enter(&self, _: &tracing::span::Id, _: tracing_subscriber::layer::Context<'_, S>) {
            assert!(current().is_valid());
        }
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            if event.metadata().target() == "telemetry_callback" {
                struct Expected(String);
                impl tracing::field::Visit for Expected {
                    fn record_debug(
                        &mut self,
                        field: &tracing::field::Field,
                        value: &dyn std::fmt::Debug,
                    ) {
                        if field.name() == "expected_span" {
                            self.0 = format!("{value:?}");
                        }
                    }
                }
                let mut expected = Expected(String::new());
                event.record(&mut expected);
                assert_eq!(current().span_id().to_string(), expected.0);
            }
        }
    }
    let subscriber = tracing_subscriber::registry()
        .with(encore::telemetry::tracing::traces_layer())
        .with(Observe);
    let dispatch = tracing::Dispatch::new(subscriber);
    let (native, application, nested, explicit, remote_child, task_ids) =
        tracing::dispatcher::with_default(&dispatch, || {
            let tracer = encore::telemetry::tracer("native-test");
            let native = tracer.start("native");
            let native_sc = native.span_context().clone();
            let _native = Context::new().with_span(native).attach();
            let app = tracing::info_span!("application");
            let (application, nested, explicit, remote_child) = app.in_scope(|| {
                let application = current();
                assert_eq!(application, *app.context().span().span_context());
                let nested = tracing::info_span!("nested").in_scope(current);
                let native_inner = tracer.start("native-inner");
                let native_inner_sc = native_inner.span_context().clone();
                {
                    let _inner = Context::current().with_span(native_inner).attach();
                    let below_native = tracing::info_span!("below-native").in_scope(current);
                    assert_eq!(below_native.trace_id(), application.trace_id());
                    assert_ne!(below_native.span_id(), native_inner_sc.span_id());
                }
                assert_eq!(current(), application);
                let explicit = tracing::info_span!(parent: &app, "explicit").in_scope(current);
                let remote = SpanContext::new(
                    TraceId::from_bytes([1; 16]),
                    SpanId::from_bytes([2; 8]),
                    TraceFlags::SAMPLED,
                    true,
                    TraceState::NONE,
                );
                let remote_child = tracing::info_span!("remote-child");
                remote_child
                    .set_parent(Context::new().with_remote_span_context(remote))
                    .unwrap();
                let remote_child = remote_child.in_scope(current);
                let unsampled = tracing::info_span!(parent: None, "unsampled");
                let unsampled_parent = SpanContext::new(
                    TraceId::from_bytes([3; 16]),
                    SpanId::from_bytes([4; 8]),
                    TraceFlags::NOT_SAMPLED,
                    true,
                    TraceState::NONE,
                );
                unsampled
                    .set_parent(Context::new().with_remote_span_context(unsampled_parent))
                    .unwrap();
                unsampled.in_scope(|| {
                    let parent = current();
                    assert!(parent.is_valid());
                    assert!(!parent.is_sampled());
                    let child = tracing::info_span!("unsampled-child").in_scope(current);
                    assert_eq!(child.trace_id(), parent.trace_id());
                    assert!(!child.is_sampled());
                });
                assert_eq!(current(), application);
                rt.block_on(async {
                    RESOURCE.string().set("key", "value").await.unwrap();
                    tracing::error!("console only, not a span event");
                });
                (application, nested, explicit, remote_child)
            });
            assert_eq!(current(), native_sc);
            let spans = [
                tracing::info_span!(parent: None, "task-a"),
                tracing::info_span!(parent: None, "task-b"),
            ];
            let ids = rt.block_on(async {
            let run = |span: tracing::Span| async move {
                let expected = current();
                for _ in 0..20 {
                    tokio::task::yield_now().await;
                    assert_eq!(current(), expected);
                    tracing::info!(target: "telemetry_callback", expected_span = %expected.span_id(), "poll");
                    let inner = tracing::info_span!("task-inner").in_scope(current);
                    assert_eq!(inner.trace_id(), expected.trace_id());
                    assert_eq!(current(), expected);
                }
                expected
            }.instrument(span);
            let (a, b) = tokio::join!(run(spans[0].clone()), run(spans[1].clone()));
            assert_eq!(current(), native_sc);
            use tracing::instrument::WithSubscriber as _;
            let one = tokio::spawn(run(spans[0].clone()).with_subscriber(dispatch.clone()));
            let two = tokio::spawn(run(spans[1].clone()).with_subscriber(dispatch.clone()));
            assert_eq!(one.await.unwrap(), a);
            assert_eq!(two.await.unwrap(), b);
            assert_eq!(current(), native_sc);
            (a, b)
        });
            assert_ne!(ids.0.trace_id(), ids.1.trace_id());
            (native_sc, application, nested, explicit, remote_child, ids)
        });
    assert!(!current().is_valid());
    let request = http::Request::get("/private/rust-e2e-secret?token=rust-e2e-query")
        .header("user-agent", "rust-e2e-agent")
        .header(
            "traceparent",
            "00-01010101010101010101010101010101-0202020202020202-01",
        )
        .body(())
        .unwrap();
    let context = encore::telemetry::http::start_span(&request);
    assert_eq!(request.uri().path(), "/private/rust-e2e-secret");
    assert_eq!(request.headers()["user-agent"], "rust-e2e-agent");
    context.span().end();
    assert_eq!(rt.block_on(encore::shutdown::drained()).code(), 0);
    let spans = receiver.spans.lock().unwrap();
    let find = |name: &str| -> &ExportedSpan {
        spans
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("missing {name}"))
    };
    assert_eq!(
        find("application").parent_span_id,
        native.span_id().to_bytes()
    );
    assert_eq!(
        find("nested").parent_span_id,
        application.span_id().to_bytes()
    );
    assert_eq!(
        find("explicit").parent_span_id,
        application.span_id().to_bytes()
    );
    assert_eq!(
        find("below-native").parent_span_id,
        find("native-inner").span_id
    );
    assert_eq!(find("remote-child").parent_span_id, [2; 8]);
    let server = find("GET /private/{id}");
    assert_eq!(server.parent_span_id, [2; 8]);
    assert_eq!(server.kind, 2);
    assert!(server.attributes.iter().any(|attr| {
        use encore_telemetry::otlp::common::v1::any_value::Value;
        attr.key == "url.path" && matches!(attr.value.as_ref().and_then(|v| v.value.as_ref()), Some(Value::StringValue(path)) if path == "/private/REDACTED")
    }));
    assert!(
        server
            .attributes
            .iter()
            .all(|attr| !matches!(attr.key.as_str(), "url.full"))
    );
    let exported = format!("{spans:?}");
    assert!(
        !["rust-e2e-secret", "rust-e2e-query", "rust-e2e-agent"]
            .iter()
            .any(|value| exported.contains(value))
    );
    assert_eq!(remote_child.trace_id().to_bytes(), [1; 16]);
    assert_ne!(nested.span_id(), explicit.span_id());
    assert_ne!(task_ids.0.span_id(), task_ids.1.span_id());
    assert_eq!(
        find("set telemetry").parent_span_id,
        application.span_id().to_bytes()
    );
    assert!(
        !spans
            .iter()
            .any(|s| s.name == "unsampled" || s.name == "unsampled-child")
    );
    assert!(
        spans.iter().all(|s| s.events.is_empty()),
        "logs must not become OTLP events"
    );
}

static RESOURCE: encore::storage::redis::Database =
    encore::storage::redis::Database::new("telemetry");

use encore_runtimecfg::pb;
use encore_telemetry::otlp::collector::trace::v1::trace_service_server::{
    TraceService, TraceServiceServer,
};
use encore_telemetry::otlp::collector::trace::v1::{
    ExportTraceServiceRequest, ExportTraceServiceResponse,
};
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct Receiver {
    spans: Arc<Mutex<Vec<encore_telemetry::otlp::trace::v1::Span>>>,
}

#[tonic::async_trait]
impl TraceService for Receiver {
    async fn export(
        &self,
        request: tonic::Request<ExportTraceServiceRequest>,
    ) -> Result<tonic::Response<ExportTraceServiceResponse>, tonic::Status> {
        self.spans.lock().unwrap().extend(
            request
                .into_inner()
                .resource_spans
                .into_iter()
                .flat_map(|r| r.scope_spans)
                .flat_map(|s| s.spans),
        );
        Ok(tonic::Response::new(ExportTraceServiceResponse::default()))
    }
}

fn serve_collector(rt: &tokio::runtime::Runtime) -> (Receiver, String) {
    let receiver = Receiver::default();
    let listener = rt
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let _guard = rt.enter();
    let incoming = tonic::transport::server::TcpIncoming::from(listener).with_nodelay(Some(true));
    rt.spawn(
        tonic::transport::Server::builder()
            .add_service(TraceServiceServer::new(receiver.clone()))
            .serve_with_incoming(incoming),
    );
    (receiver, endpoint)
}

fn runtime_config(endpoint: &str, redis: &str) -> String {
    encore_runtimecfg::encoding::encode_env_value(&runtime_config_proto(endpoint, redis))
}

#[allow(deprecated)]
fn runtime_config_proto(endpoint: &str, redis: &str) -> pb::RuntimeConfig {
    pb::RuntimeConfig {
        environment: Some(pb::Environment {
            app_id: "app".into(),
            env_name: "local".into(),
            ..Default::default()
        }),
        deployment: Some(pb::Deployment {
            hosted_services: vec![pb::HostedService {
                name: "svc".into(),
                routes: vec![pb::hosted_service::Route {
                    path: "/private/{id}".into(),
                    methods: vec!["GET".into()],
                    endpoint: Some(pb::Endpoint {
                        name: "private".into(),
                        recording: Some(pb::endpoint::Recording::Redaction(pb::Redaction {
                            path_params: vec!["id".into()],
                            query: vec!["token".into()],
                            request_headers: vec!["user-agent".into()],
                            ..Default::default()
                        })),
                        ..Default::default()
                    }),
                }],
                ..Default::default()
            }],
            observability: Some(pb::Observability {
                tracing: if endpoint.is_empty() {
                    vec![]
                } else {
                    vec![pb::TracingProvider::from(pb::TelemetryDestination {
                        rid: "traces".into(),
                        kind: Some(pb::telemetry_destination::Kind::OtlpGrpc(pb::OtlpGrpc {
                            endpoint: endpoint.into(),
                            auth: None,
                            ..Default::default()
                        })),
                    })]
                },
                ..Default::default()
            }),
            ..Default::default()
        }),
        infra: Some(pb::Infrastructure {
            resources: Some(pb::infrastructure::Resources {
                redis_clusters: if redis.is_empty() {
                    vec![]
                } else {
                    vec![pb::RedisCluster {
                        rid: "cluster".into(),
                        in_memory: false,
                        servers: vec![pb::RedisServer {
                            rid: "server".into(),
                            host: redis.into(),
                            kind: pb::ServerKind::Primary as i32,
                            tls_config: None,
                        }],
                        databases: vec![pb::RedisDatabase {
                            rid: "db".into(),
                            encore_name: "telemetry".into(),
                            database_idx: 0,
                            key_prefix: None,
                            conn_pools: vec![pb::RedisConnectionPool {
                                role_rid: "role".into(),
                                is_readonly: false,
                                min_connections: 0,
                                max_connections: 1,
                            }],
                        }],
                    }]
                },
                ..Default::default()
            }),
            credentials: Some(pb::infrastructure::Credentials {
                redis_roles: vec![pb::RedisRole {
                    rid: "role".into(),
                    client_cert_rid: None,
                    auth: None,
                }],
                ..Default::default()
            }),
        }),
        ..Default::default()
    }
}

fn current() -> SpanContext {
    Context::current().span().span_context().clone()
}

const CHILD: &str = "ENCORE_TELEMETRY_TEST_CHILD";

#[test]
fn app() {
    let Ok(mode) = std::env::var(CHILD) else {
        return;
    };
    match mode.as_str() {
        "direct" | "direct-flush" => {
            use encore::log;
            let logger = encore::telemetry::log::logger();
            assert_eq!(log::max_level(), log::LevelFilter::Off);
            log::info!("before install");
            log::set_logger(logger).unwrap();
            log::set_max_level(log::LevelFilter::Trace);
            let remote = encore::telemetry::parse_traceparent(
                "00-01010101010101010101010101010101-0202020202020202-01",
                None,
            )
            .unwrap();
            let _native = Context::new().with_remote_span_context(remote).attach();
            log::info!(target: "application", count = 3u64, ok = true, ratio = 0.5; "direct event");
            log::debug!(target: "application", "app debug");
            log::trace!(target: "encore_sdk_core::postgres", "runtime trace");
            log::debug!(target: "encore_sdk_core::postgres", "runtime debug");
            log::warn!(target: "encore::shutdown", "runtime warning");
            log::set_max_level(log::LevelFilter::Warn);
            log::info!("max level suppressed");
            log::warn!("max level allowed");
            log::set_max_level(log::LevelFilter::Off);
            log::error!("off suppressed");
            tracing::error!("internal tracing excluded");
            // No subscriber was installed, even by emission.
            tracing::subscriber::set_global_default(tracing_subscriber::registry()).unwrap();
            if mode == "direct-flush" {
                logger.flush();
            } else {
                encore::telemetry::log::flush();
            }
        }
        "direct-query" | "direct-conflict" => {
            use encore::opentelemetry::{global, trace::Span as _};
            let sentinel = SpyMeters(Arc::new(std::sync::atomic::AtomicUsize::new(0)));
            global::set_meter_provider(sentinel.clone());
            if mode == "direct-conflict" {
                install_app_globals();
            }
            let logger = encore::telemetry::log::logger();
            assert!(logger.enabled(&log::Metadata::builder().level(log::Level::Info).build()));
            logger.flush();
            encore::telemetry::log::flush();
            assert!(
                !global::tracer("unclaimed")
                    .start("noop")
                    .span_context()
                    .is_valid()
            );
            global::meter("unclaimed");
            assert_eq!(sentinel.0.load(std::sync::atomic::Ordering::Relaxed), 1);
            if mode == "direct-query" {
                assert_eq!(log::max_level(), log::LevelFilter::Off);
                install_app_globals();
            }
            assert!(log::set_logger(logger).is_err());
            log::info!("app logger preserved");
            assert_eq!(APP_LOGS.load(std::sync::atomic::Ordering::Relaxed), 1);
        }
        "logs" | "combined" | "separate" | "traces" => {
            let subscriber = tracing_subscriber::registry();
            let dispatch = match mode.as_str() {
                "logs" => tracing::Dispatch::new(
                    subscriber.with(encore::telemetry::tracing::logs_layer()),
                ),
                "combined" => {
                    tracing::Dispatch::new(subscriber.with(encore::telemetry::tracing::layer()))
                }
                "separate" => tracing::Dispatch::new(
                    subscriber
                        .with(encore::telemetry::tracing::logs_layer())
                        .with(encore::telemetry::tracing::traces_layer()),
                ),
                _ => tracing::Dispatch::new(
                    subscriber.with(encore::telemetry::tracing::traces_layer()),
                ),
            };
            tracing::dispatcher::set_global_default(dispatch).unwrap();
            tracing_log::LogTracer::init().unwrap();
            let remote = encore::telemetry::parse_traceparent(
                "00-01010101010101010101010101010101-0202020202020202-01",
                None,
            )
            .unwrap();
            let _native = Context::new().with_remote_span_context(remote).attach();
            tracing::info!(target: "application", count = 3u64, ok = true, ratio = 0.5, "native event");
            tracing::debug!(target: "application", "app debug");
            tracing::trace!(target: "encore_sdk_core::postgres", "runtime trace");
            tracing::debug!(target: "encore_sdk_core::postgres", "runtime debug");
            tracing::debug!(target: "encore::shutdown", "sdk runtime debug");
            tracing::warn!(target: "encore::shutdown", "runtime warning");
            log::info!(target: "dependency", "bridged once");
            log::debug!(target: "encore_sdk_core::postgres", "bridged runtime debug");
            log::debug!(target: "dependency", "bridged app debug");
            let span = tracing::info_span!("application span");
            span.in_scope(|| {
                let sc = current();
                tracing::error!(target: "application", expected_trace = %sc.trace_id(), expected_span = %sc.span_id(), "app correlated");
            });
            if mode != "logs" {
                assert_eq!(
                    tokio::runtime::Runtime::new()
                        .unwrap()
                        .block_on(encore::shutdown::drained())
                        .code(),
                    0
                );
            }
            // The standalone console has no runtime shutdown watcher.
            encore::telemetry::log::flush();
        }
        "bridge-filtered" => {
            use tracing_log::NormalizeEvent as _;
            use tracing_subscriber::{Layer as _, filter::Targets};

            #[derive(Debug, PartialEq)]
            struct Source {
                message: String,
                target: String,
                module: String,
                file: String,
                line: u32,
            }
            struct Capture(Arc<Mutex<Vec<Source>>>);
            impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Capture {
                fn on_event(
                    &self,
                    event: &tracing::Event<'_>,
                    _: tracing_subscriber::layer::Context<'_, S>,
                ) {
                    struct Message(String);
                    impl tracing::field::Visit for Message {
                        fn record_debug(
                            &mut self,
                            field: &tracing::field::Field,
                            value: &dyn std::fmt::Debug,
                        ) {
                            if field.name() == "message" {
                                self.0 = format!("{value:?}");
                            }
                        }
                    }
                    let mut message = Message(String::new());
                    event.record(&mut message);
                    let metadata = event.normalized_metadata().expect("upstream log event");
                    self.0.lock().unwrap().push(Source {
                        message: message.0,
                        target: metadata.target().into(),
                        module: metadata.module_path().unwrap().into(),
                        file: metadata.file().unwrap().into(),
                        line: metadata.line().unwrap(),
                    });
                }
            }
            let allowed = Arc::new(Mutex::new(Vec::new()));
            let denied = Arc::new(Mutex::new(Vec::new()));
            tracing::subscriber::set_global_default(
                tracing_subscriber::registry()
                    .with(encore::telemetry::tracing::logs_layer())
                    .with(Capture(allowed.clone()).with_filter(
                        Targets::new().with_target("dependency", tracing::Level::INFO),
                    ))
                    .with(
                        Capture(denied.clone()).with_filter(
                            Targets::new().with_target(
                                "dependency",
                                tracing::level_filters::LevelFilter::OFF,
                            ),
                        ),
                    ),
            )
            .unwrap();
            tracing_log::LogTracer::init().unwrap();
            let line = line!() + 1;
            log::info!(target: "dependency", "bridged dependency");
            log::info!(target: "other", "bridged other");
            assert_eq!(
                *allowed.lock().unwrap(),
                [Source {
                    message: "bridged dependency".into(),
                    target: "dependency".into(),
                    module: module_path!().into(),
                    file: file!().into(),
                    line,
                }]
            );
            assert!(denied.lock().unwrap().is_empty());
            encore::telemetry::log::flush();
        }
        "app-tracing-policy" => {
            use encore_sdk_core::log::LogFromRust as _;
            use std::sync::atomic::Ordering::Relaxed;

            log::set_logger(&APP_LOGGER).unwrap();
            log::set_max_level(log::LevelFilter::Trace);
            let logger = encore_sdk_core::log::Logger::new(log::LevelFilter::Trace);
            for with_subscriber in [false, true] {
                if with_subscriber {
                    // SDK logging leaves the subscriber slot for the app.
                    tracing::subscriber::set_global_default(tracing_subscriber::registry())
                        .unwrap();
                }
                let before = APP_LOGS.load(Relaxed);
                tracing::warn!("application tracing policy probe");
                let after_app = APP_LOGS.load(Relaxed);
                let app_increment = after_app - before;
                assert!(app_increment <= 1, "duplicate app log delivery");
                logger.warn("SDK tracing policy probe", None);
                assert_eq!(
                    APP_LOGS.load(Relaxed) - after_app,
                    app_increment,
                    "SDK logging must follow app tracing policy (subscriber: {with_subscriber})"
                );
                let before = APP_LOGS.load(Relaxed);
                log::info!("app still owns its logger");
                assert_eq!(APP_LOGS.load(Relaxed) - before, 1);
            }
        }
        "bridge-conflict" => {
            log::set_logger(&APP_LOGGER).unwrap();
            log::set_max_level(log::LevelFilter::Trace);
            assert!(tracing_log::LogTracer::init().is_err());
            log::info!("still the app logger");
            assert_eq!(APP_LOGS.load(std::sync::atomic::Ordering::Relaxed), 1);
        }
        "globals-empty" | "globals-existing" => {
            use encore::opentelemetry::{global, metrics::MeterProvider as _};
            let sentinel = SpyMeters(Arc::new(std::sync::atomic::AtomicUsize::new(0)));
            global::set_meter_provider(sentinel.clone());
            if mode == "globals-existing" {
                install_app_globals();
                log::info!(target: "telemetry_startup", "before initialization");
            }
            // Layer construction and resource initialization cannot claim globals.
            let _layer = encore::telemetry::tracing::layer::<tracing_subscriber::Registry>();
            encore::builder()
                .without_logging()
                .without_tracing()
                .start()
                .unwrap();
            if mode == "globals-existing" {
                log::info!(target: "telemetry_startup", "after initialization");
            }
            let _provider = encore::metrics::meter_provider();
            use encore::opentelemetry::trace::Span as _;
            assert!(
                !global::tracer("app-owned-global")
                    .start("noop")
                    .span_context()
                    .is_valid()
            );
            if mode == "globals-empty" {
                install_app_globals();
            }
            let before = sentinel.0.load(std::sync::atomic::Ordering::Relaxed);
            global::meter("after-runtime");
            assert_eq!(
                sentinel.0.load(std::sync::atomic::Ordering::Relaxed),
                before + 1
            );
            // Explicit use does not replace the app's provider either.
            encore::metrics::meter_provider().meter("explicit");
            global::meter("after-explicit-provider");
            assert_eq!(
                sentinel.0.load(std::sync::atomic::Ordering::Relaxed),
                before + 2
            );
            log::info!(target: APP_LOG_MARKER, "app owns logging");
            assert_eq!(
                APP_MARKER_LOGS.load(std::sync::atomic::Ordering::Relaxed),
                1
            );
            assert!(tracing_log::LogTracer::init().is_err());
        }
        _ => panic!("unknown scenario {mode}"),
    }
}

const APP_LOG_MARKER: &str = "encore.telemetry.test-marker";
static APP_MARKER_LOGS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static APP_LOGS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static APP_LOGGER: AppLogger = AppLogger;
struct AppLogger;
impl log::Log for AppLogger {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }
    fn log(&self, record: &log::Record<'_>) {
        APP_LOGS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if record.target() == APP_LOG_MARKER {
            APP_MARKER_LOGS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
    fn flush(&self) {}
}

fn install_app_globals() {
    tracing::subscriber::set_global_default(tracing_subscriber::registry()).unwrap();
    log::set_logger(&APP_LOGGER).unwrap();
    log::set_max_level(log::LevelFilter::Trace);
    // The app also owns the OTel tracer global.
    encore::opentelemetry::global::set_tracer_provider(
        encore::opentelemetry::trace::noop::NoopTracerProvider::new(),
    );
}

#[derive(Clone, Debug)]
struct SpyMeters(Arc<std::sync::atomic::AtomicUsize>);
impl encore::opentelemetry::metrics::MeterProvider for SpyMeters {
    fn meter_with_scope(
        &self,
        _: encore::opentelemetry::InstrumentationScope,
    ) -> encore::opentelemetry::metrics::Meter {
        self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        struct Empty;
        impl encore::opentelemetry::metrics::InstrumentProvider for Empty {}
        encore::opentelemetry::metrics::Meter::new(Arc::new(Empty))
    }
}

fn run(mode: &str, rust_log: Option<&str>) -> Vec<serde_json::Value> {
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args(["app", "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD, mode)
        .env_remove("ENCORE_LOG_FORMAT")
        .env_remove("ENCORE_NOLOG")
        .env_remove("RUST_LOG")
        .env_remove("ENCORE_RUNTIME_LOG");
    if mode == "logs" || mode.starts_with("direct") {
        cmd.env_remove("ENCORE_RUNTIME_CONFIG");
    } else {
        cmd.env("ENCORE_RUNTIME_CONFIG", runtime_config("", ""));
    }
    if let Some(filter) = rust_log {
        cmd.env("RUST_LOG", filter);
    }
    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "{mode}: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stderr)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn logs_only_work_without_runtime_and_preserve_types_locations_and_native_context() {
    let lines = run("logs", None);
    let find = |message: &str| {
        lines
            .iter()
            .find(|line| line["message"] == message)
            .unwrap()
    };
    let line = find("native event");
    assert_eq!(line["count"], 3);
    assert_eq!(line["ok"], true);
    assert_eq!(line["ratio"], 0.5);
    assert_eq!(line["level"], "info");
    assert_eq!(line["logger"], "application");
    assert_eq!(line["trace_id"], "01010101010101010101010101010101");
    assert_eq!(line["span_id"], "0202020202020202");
    assert!(
        line["code.file.path"]
            .as_str()
            .unwrap()
            .ends_with("tests/telemetry.rs")
    );
    assert!(line["code.line.number"].as_u64().unwrap() > 0);
    assert_eq!(find("runtime debug")["logger"], "encore.sdk");
    assert_eq!(find("bridged runtime debug")["logger"], "encore.sdk");
    assert!(
        !lines
            .iter()
            .any(|line| line["message"] == "bridged app debug")
    );
    assert_eq!(
        find("runtime debug")["encore.runtime.target"],
        "encore_sdk_core::postgres"
    );
    assert_eq!(
        find("runtime warning")["encore.runtime.target"],
        "encore::shutdown"
    );
    assert_eq!(find("sdk runtime debug")["logger"], "encore.sdk");
    assert!(
        !lines
            .iter()
            .any(|line| line["message"] == "app debug" || line["message"] == "runtime trace")
    );
    assert_eq!(
        lines
            .iter()
            .filter(|line| line["message"] == "bridged once")
            .count(),
        1
    );
}

#[test]
fn runtime_filter_does_not_suppress_application_info() {
    let lines = run("logs", Some("error"));
    assert!(lines.iter().any(|line| line["message"] == "native event"));
    assert!(!lines.iter().any(|line| line["message"] == "runtime debug"));
    let lines = run("logs", Some("trace"));
    assert!(lines.iter().any(|line| line["message"] == "runtime trace"));
    assert!(lines.iter().any(|line| line["message"] == "app debug"));
}

#[test]
fn combined_and_separate_layers_correlate_application_events() {
    for mode in ["combined", "separate"] {
        let lines = run(mode, None);
        let line = lines
            .iter()
            .find(|line| line["message"] == "app correlated")
            .unwrap();
        assert_eq!(line["trace_id"], line["expected_trace"]);
        assert_eq!(line["span_id"], line["expected_span"]);
        assert_ne!(line["span_id"], "0202020202020202");
        assert_eq!(
            lines
                .iter()
                .filter(|line| line["message"] == "bridged once")
                .count(),
            1
        );
    }
}

#[test]
fn trace_layer_does_not_write_console_events() {
    assert!(run("traces", None).is_empty());
}
#[test]
fn bridge_reports_conflicts_without_replacing_the_app_logger() {
    run("bridge-conflict", None);
}
#[test]
fn runtime_leaves_empty_global_slots_for_the_app() {
    run("globals-empty", None);
}
#[test]
fn runtime_preserves_existing_globals() {
    run("globals-existing", None);
}

#[test]
fn sdk_logging_follows_application_tracing_policy() {
    run("app-tracing-policy", None);
}

#[test]
fn sdk_default_features_do_not_enable_tracing_log_fallback() {
    // Resolve SDK defaults independently of the test binary's unified features.
    let output = std::process::Command::new(env!("CARGO"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args([
            "tree",
            "--offline",
            "--locked",
            "--manifest-path",
            concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"),
            "-p",
            "encore-dev",
            "--edges",
            "normal,build",
            "--invert",
            "tracing",
            "--depth",
            "0",
            "--format",
            "{f}",
            "--color",
            "never",
        ])
        .output()
        .expect("query SDK default feature graph");
    assert!(
        output.status.success(),
        "cargo tree failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("UTF-8 feature list");
    let features: Vec<_> = stdout
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|feature| !feature.is_empty())
        .collect();
    assert!(!features.is_empty(), "missing tracing features: {stdout:?}");
    for forbidden in ["log", "log-always"] {
        assert!(
            !features.contains(&forbidden),
            "SDK defaults enable tracing/{forbidden}: {features:?}"
        );
    }
}

#[test]
fn log_tracer_preserves_target_filtered_events_and_origin() {
    let lines = run("bridge-filtered", None);
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["message"], "bridged dependency");
    assert_eq!(lines[0]["logger"], "dependency");
    assert_eq!(lines[1]["message"], "bridged other");
    assert_eq!(lines[1]["logger"], "other");
    assert!(
        lines[0]["code.file.path"]
            .as_str()
            .unwrap()
            .ends_with("tests/telemetry.rs")
    );
    assert!(lines[0]["code.line.number"].as_u64().unwrap() > 0);
}

#[test]
fn direct_logger_preserves_types_origin_and_native_context_without_a_subscriber() {
    for mode in ["direct", "direct-flush"] {
        let lines = run(mode, None);
        assert_eq!(lines.len(), 4, "{lines:?}");
        let line = &lines[0];
        assert_eq!(line["message"], "direct event");
        assert_eq!(line["count"], 3);
        assert_eq!(line["ok"], true);
        assert_eq!(line["ratio"], 0.5);
        assert_eq!(line["level"], "info");
        assert_eq!(line["logger"], "application");
        assert_eq!(line["trace_id"], "01010101010101010101010101010101");
        assert_eq!(line["span_id"], "0202020202020202");
        assert!(
            line["code.file.path"]
                .as_str()
                .unwrap()
                .ends_with("tests/telemetry.rs")
        );
        assert!(line["code.line.number"].as_u64().unwrap() > 0);
        assert_eq!(line["code.namespace"], module_path!());
        assert_eq!(lines[1]["logger"], "encore.sdk");
        assert_eq!(
            lines[1]["encore.runtime.target"],
            "encore_sdk_core::postgres"
        );
        assert_eq!(lines[2]["logger"], "encore.sdk");
        assert_eq!(lines[2]["encore.runtime.target"], "encore::shutdown");
        assert_eq!(lines[3]["message"], "max level allowed");
    }
}

#[test]
fn direct_logger_uses_console_filters_and_user_max_level() {
    let lines = run("direct", Some("trace"));
    assert!(lines.iter().any(|l| l["message"] == "app debug"));
    assert!(lines.iter().any(|l| l["message"] == "runtime trace"));
    assert!(
        !lines
            .iter()
            .any(|l| l["message"] == "max level suppressed" || l["message"] == "off suppressed")
    );
    let lines = run("direct", Some("error"));
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0]["message"], "direct event");
}

#[test]
fn querying_direct_logger_leaves_runtime_and_globals_unclaimed() {
    assert!(run("direct-query", None).is_empty());
    assert!(run("direct-conflict", None).is_empty());
}
