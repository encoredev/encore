//! CLI-owned OTLP server writing valid traces, payload events, and metrics directly.
//!
//! Admission precedes decoding and limits work per receiver and across the daemon.
//! Both limits are shared across signals. Request bodies have a deadline, but
//! admitted writes retain capacity after RPC cancellation. Stop joins them;
//! SQLite work is not preemptible and has no hard shutdown deadline.

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use encore_telemetry::otlp::collector::logs::v1::{
    ExportLogsPartialSuccess, ExportLogsServiceRequest, ExportLogsServiceResponse,
    logs_service_server::{LogsService, LogsServiceServer},
};
use encore_telemetry::otlp::collector::metrics::v1::{
    ExportMetricsServiceRequest, ExportMetricsServiceResponse,
    metrics_service_server::{MetricsService, MetricsServiceServer},
};
use encore_telemetry::otlp::collector::trace::v1::{
    ExportTracePartialSuccess, ExportTraceServiceRequest, ExportTraceServiceResponse,
    trace_service_server::{TraceService, TraceServiceServer},
};
use encore_telemetry::otlp::items::{Item, items_from_logs_request, items_from_request};
use encore_telemetry::otlp::server::{ServeError, bind, serve_otlp_grpc};
use http_body_util::{BodyStream, StreamBody};
use hyper::body::Frame;
use tokio::sync::Semaphore;
use tokio_stream::Stream;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tonic::server::NamedService;
use tonic::service::Routes;
use tonic_health::{ServingStatus, server::HealthReporter};

const MAX_OTLP_REQUESTS: usize = 32;
const MAX_OTLP_REQUESTS_PER_RUN: usize = 16;
const MAX_OTLP_MESSAGE_BYTES: usize = 4 * 1024 * 1024;
const OTLP_BODY_TIMEOUT: Duration = Duration::from_secs(5);

struct TimedBody {
    frames: Option<BodyStream<axum::body::Body>>,
    deadline: Pin<Box<tokio::time::Sleep>>,
}

impl TimedBody {
    fn wrap(body: axum::body::Body) -> axum::body::Body {
        axum::body::Body::new(StreamBody::new(Self {
            frames: Some(BodyStream::new(body)),
            deadline: Box::pin(tokio::time::sleep(OTLP_BODY_TIMEOUT)),
        }))
    }
}

impl Stream for TimedBody {
    type Item = Result<Frame<bytes::Bytes>, axum::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let Some(frames) = &mut this.frames else {
            return Poll::Ready(None);
        };
        if this.deadline.as_mut().poll(cx).is_ready() {
            this.frames = None;
            return Poll::Ready(Some(Err(axum::Error::new(
                tonic::Status::deadline_exceeded("local telemetry request body deadline exceeded"),
            ))));
        }
        let result = Pin::new(frames).poll_next(cx);
        if matches!(result, Poll::Ready(None)) {
            this.frames = None;
        }
        result
    }
}

fn process_budget() -> Arc<Semaphore> {
    static BUDGET: OnceLock<Arc<Semaphore>> = OnceLock::new();
    BUDGET
        .get_or_init(|| Arc::new(Semaphore::new(MAX_OTLP_REQUESTS)))
        .clone()
}

#[derive(Clone)]
struct StoreReceiver {
    store: super::TraceStore,
    workspace: String,
}

impl StoreReceiver {
    async fn insert(&self, items: Vec<Item>) -> Result<(), tonic::Status> {
        let store = self.store.clone();
        let workspace = self.workspace.clone();
        tokio::task::spawn_blocking(move || store.insert_for(&workspace, &items))
            .await
            .map_err(|err| tonic::Status::unavailable(err.to_string()))?
            .map_err(|err| tonic::Status::unavailable(err.to_string()))
    }
}

#[tonic::async_trait]
impl TraceService for StoreReceiver {
    async fn export(
        &self,
        request: tonic::Request<ExportTraceServiceRequest>,
    ) -> Result<tonic::Response<ExportTraceServiceResponse>, tonic::Status> {
        let (items, rejected) = items_from_request(request.into_inner());
        self.insert(items).await?;
        Ok(tonic::Response::new(ExportTraceServiceResponse {
            partial_success: (rejected > 0).then(|| ExportTracePartialSuccess {
                rejected_spans: rejected as i64,
                error_message: "spans with malformed trace or span ids".into(),
            }),
        }))
    }
}

#[tonic::async_trait]
impl LogsService for StoreReceiver {
    async fn export(
        &self,
        request: tonic::Request<ExportLogsServiceRequest>,
    ) -> Result<tonic::Response<ExportLogsServiceResponse>, tonic::Status> {
        let (items, rejected) = items_from_logs_request(request.into_inner());
        self.insert(items).await?;
        Ok(tonic::Response::new(ExportLogsServiceResponse {
            partial_success: (rejected > 0).then(|| ExportLogsPartialSuccess {
                rejected_log_records: rejected as i64,
                error_message: "only payload events with a valid trace id are stored".into(),
            }),
        }))
    }
}

pub(crate) struct MetricsReceiver {
    sink: Arc<super::MetricStoreSink>,
}

#[tonic::async_trait]
impl MetricsService for MetricsReceiver {
    async fn export(
        &self,
        request: tonic::Request<ExportMetricsServiceRequest>,
    ) -> Result<tonic::Response<ExportMetricsServiceResponse>, tonic::Status> {
        self.sink
            .export(request.into_inner())
            .await
            .map_err(tonic::Status::unavailable)?;
        Ok(tonic::Response::new(ExportMetricsServiceResponse {
            partial_success: None,
        }))
    }
}

const SERVICES: [&str; 3] = [
    <TraceServiceServer<StoreReceiver> as NamedService>::NAME,
    <LogsServiceServer<StoreReceiver> as NamedService>::NAME,
    <MetricsServiceServer<MetricsReceiver> as NamedService>::NAME,
];

/// Drop cancels serving; stop joins serving and admitted writes.
pub(crate) struct LocalTelemetryReceiver {
    addr: SocketAddr,
    server: Option<tokio::task::JoinHandle<Result<(), ServeError>>>,
    shutdown: CancellationToken,
    health: HealthReporter,
    exit: tokio::sync::watch::Receiver<Option<String>>,
    requests: TaskTracker,
}

impl LocalTelemetryReceiver {
    #[cfg(test)]
    pub(crate) fn abort_handle(&self) -> tokio::task::AbortHandle {
        self.server.as_ref().unwrap().abort_handle()
    }

    pub(crate) fn endpoint(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub(crate) fn failure(
        &self,
    ) -> impl std::future::Future<Output = String> + Send + 'static + use<> {
        let mut exit = self.exit.clone();
        async move {
            loop {
                if let Some(error) = exit.borrow_and_update().clone() {
                    return error;
                }
                if exit.changed().await.is_err() {
                    return "telemetry receiver task ended without a result".into();
                }
            }
        }
    }

    pub(crate) async fn stop(mut self) {
        for service in std::iter::once("").chain(SERVICES) {
            self.health
                .set_service_status(service, ServingStatus::NotServing)
                .await;
        }
        self.shutdown.cancel();
        if let Some(server) = self.server.as_mut() {
            let _ = server.await;
        }
        self.server.take();
        self.requests.close();
        self.requests.wait().await;
    }
}

impl Drop for LocalTelemetryReceiver {
    fn drop(&mut self) {
        self.shutdown.cancel();
        self.requests.close();
        if let Some(server) = &self.server {
            server.abort();
        }
    }
}

/// Starts the daemon's direct local telemetry receiver.
pub(crate) async fn spawn_local_receiver(
    store: super::TraceStore,
    workspace: String,
) -> Result<LocalTelemetryReceiver, ServeError> {
    spawn_receiver(store, workspace, process_budget()).await
}

async fn spawn_receiver(
    store: super::TraceStore,
    workspace: String,
    budget: Arc<Semaphore>,
) -> Result<LocalTelemetryReceiver, ServeError> {
    let listener = bind(SocketAddr::from(([127, 0, 0, 1], 0))).await?;
    let addr = listener.local_addr()?;
    let metrics = MetricsServiceServer::new(MetricsReceiver {
        sink: super::MetricStoreSink::new(store.clone(), workspace.clone()),
    })
    .max_decoding_message_size(MAX_OTLP_MESSAGE_BYTES);
    let receiver = StoreReceiver { store, workspace };
    let routes = Routes::new(
        TraceServiceServer::new(receiver.clone()).max_decoding_message_size(MAX_OTLP_MESSAGE_BYTES),
    )
    .add_service(LogsServiceServer::new(receiver).max_decoding_message_size(MAX_OTLP_MESSAGE_BYTES))
    .add_service(metrics);
    let requests = TaskTracker::new();
    let work = requests.clone();
    let run_budget = Arc::new(Semaphore::new(MAX_OTLP_REQUESTS_PER_RUN));
    let routes = Routes::from(routes.into_axum_router().layer(axum::middleware::from_fn(
        move |request: axum::extract::Request, next: axum::middleware::Next| {
            let budget = budget.clone();
            let run_budget = run_budget.clone();
            let work = work.clone();
            async move {
                let permits = run_budget
                    .try_acquire_owned()
                    .and_then(|run| budget.try_acquire_owned().map(|process| (run, process)));
                let Ok(permits) = permits else {
                    return encore_telemetry::otlp::export::retry_status(
                        tonic::Code::ResourceExhausted,
                        "local telemetry capacity exhausted",
                        Duration::from_millis(100),
                    )
                    .into_http::<tonic::body::Body>()
                    .map(axum::body::Body::new);
                };
                let request = request.map(TimedBody::wrap);
                // The owned handler retains admission through cancelled blocking writes.
                match work
                    .spawn(async move {
                        let _permits = permits;
                        next.run(request).await
                    })
                    .await
                {
                    Ok(response) => response,
                    Err(_) => tonic::Status::internal("local telemetry handler failed")
                        .into_http::<tonic::body::Body>()
                        .map(axum::body::Body::new),
                }
            }
        },
    )));
    let (health, health_service) = tonic_health::server::health_reporter();
    for service in SERVICES {
        health
            .set_service_status(service, ServingStatus::Serving)
            .await;
    }
    let shutdown = CancellationToken::new();
    let (exit_tx, exit) = tokio::sync::watch::channel(None);
    let server_shutdown = shutdown.clone();
    let server_health = health.clone();
    let server = tokio::spawn(async move {
        let result = serve_otlp_grpc(
            listener,
            routes,
            health_service,
            server_shutdown.clone(),
            Duration::from_secs(2),
        )
        .await;
        server_shutdown.cancel();
        for service in std::iter::once("").chain(SERVICES) {
            server_health
                .set_service_status(service, ServingStatus::NotServing)
                .await;
        }
        exit_tx.send_replace(Some(match &result {
            Ok(()) => "telemetry receiver stopped unexpectedly".into(),
            Err(error) => format!("telemetry receiver failed: {error}"),
        }));
        result
    });
    Ok(LocalTelemetryReceiver {
        addr,
        server: Some(server),
        shutdown,
        health,
        exit,
        requests,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use std::time::Duration;

    #[tokio::test]
    async fn overload_precedes_decoding_and_leaves_health_available() {
        let store = super::super::TraceStore::in_memory().await.unwrap();
        let receiver = spawn_receiver(
            store,
            "overload".into(),
            Arc::new(tokio::sync::Semaphore::new(0)),
        )
        .await
        .unwrap();
        let socket = tokio::net::TcpStream::connect(receiver.addr).await.unwrap();
        let (mut sender, connection) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(socket))
                .await
                .unwrap();
        let connection = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(connection));
        let body = StreamBody::new(tokio_stream::pending::<
            Result<Frame<bytes::Bytes>, std::convert::Infallible>,
        >())
        .boxed();
        let request = http::Request::post(format!(
            "{}/opentelemetry.proto.collector.trace.v1.TraceService/Export",
            receiver.endpoint()
        ))
        .header("content-type", "application/grpc")
        .body(body)
        .unwrap();
        let rejected =
            tokio::time::timeout(Duration::from_millis(500), sender.send_request(request)).await;
        let channel = tonic::transport::Endpoint::from_shared(receiver.endpoint())
            .unwrap()
            .connect()
            .await
            .unwrap();
        let mut health = tonic_health::pb::health_client::HealthClient::new(channel);
        let serving = health
            .check(tonic_health::pb::HealthCheckRequest::default())
            .await;
        connection.abort();
        let _ = connection.await;
        receiver.stop().await;
        assert_eq!(serving.unwrap().into_inner().status, 1);
        let response = rejected
            .expect("overload must reject without decoding a request body")
            .unwrap();
        assert_eq!(response.headers()["grpc-status"], "8");
        let status = tonic::Status::from_header_map(response.headers()).unwrap();
        assert!(encore_telemetry::otlp::export::ExportError::Grpc(status).is_retryable());
    }

    #[tokio::test]
    async fn busy_run_does_not_block_another_runs_telemetry() {
        let budget = Arc::new(Semaphore::new(32));
        let busy = spawn_receiver(
            super::super::TraceStore::in_memory().await.unwrap(),
            "busy".into(),
            budget.clone(),
        )
        .await
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("traces.db");
        let store = super::super::TraceStore::open(&path).await.unwrap();
        let other = spawn_receiver(store.clone(), "other".into(), budget.clone())
            .await
            .unwrap();

        let socket = tokio::net::TcpStream::connect(busy.addr).await.unwrap();
        let (mut sender, connection) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(socket))
                .await
                .unwrap();
        let connection = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(connection));
        let stalled_request = || {
            http::Request::post(format!("{}/{}/Export", busy.endpoint(), SERVICES[0]))
                .header("content-type", "application/grpc")
                .body(
                    StreamBody::new(tokio_stream::pending::<
                        Result<Frame<bytes::Bytes>, std::convert::Infallible>,
                    >())
                    .boxed(),
                )
                .unwrap()
        };
        let mut calls = tokio::task::JoinSet::new();
        for _ in 0..16 {
            calls.spawn(sender.send_request(stalled_request()));
        }
        tokio::time::timeout(Duration::from_secs(2), async {
            while budget.available_permits() != 16 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let rejected = tokio::time::timeout(
            Duration::from_secs(1),
            sender.send_request(stalled_request()),
        )
        .await
        .expect("busy run must reject excess work before reading its body")
        .unwrap();
        let status = tonic::Status::from_header_map(rejected.headers()).unwrap();
        assert_eq!(status.code(), tonic::Code::ResourceExhausted);
        assert!(encore_telemetry::otlp::export::ExportError::Grpc(status).is_retryable());

        let (mut probe, probe_connection) = raw_client(other.addr).await;
        for (kind, service) in SERVICES.iter().enumerate() {
            let response = tokio::time::timeout(
                Duration::from_secs(2),
                probe.send_request(export_request(
                    &other.endpoint(),
                    service,
                    stored_request(kind),
                )),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(
                response
                    .into_body()
                    .collect()
                    .await
                    .unwrap()
                    .trailers()
                    .unwrap()["grpc-status"],
                "0"
            );
        }
        let trace = store
            .get_trace(&encore_telemetry::otlp::items::TraceId([1; 16]))
            .unwrap()
            .unwrap();
        assert_eq!(trace.resource_spans.len(), 1);
        assert_eq!(trace.resource_logs.len(), 1);
        assert_eq!(
            store
                .list_metrics(
                    None,
                    &Default::default(),
                    &super::super::Window::last(60_000_000_000, 0)
                )
                .unwrap()
                .len(),
            1
        );
        connection.abort();
        probe_connection.abort();
        drop(calls);
        busy.stop().await;
        other.stop().await;
        assert_eq!(budget.available_permits(), 32);
    }

    #[tokio::test]
    async fn stalled_request_bodies_expire_and_release_admission() {
        let budget = Arc::new(Semaphore::new(MAX_OTLP_REQUESTS_PER_RUN));
        let receiver = spawn_receiver(
            super::super::TraceStore::in_memory().await.unwrap(),
            "stalled".into(),
            budget.clone(),
        )
        .await
        .unwrap();
        let socket = tokio::net::TcpStream::connect(receiver.addr).await.unwrap();
        let (mut sender, connection) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(socket))
                .await
                .unwrap();
        let _connection = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(connection));
        let mut stalled = tokio::task::JoinSet::new();
        for _ in 0..MAX_OTLP_REQUESTS_PER_RUN {
            let body = StreamBody::new(tokio_stream::pending::<
                Result<Frame<bytes::Bytes>, std::convert::Infallible>,
            >())
            .boxed();
            let request =
                http::Request::post(format!("{}/{}/Export", receiver.endpoint(), SERVICES[0]))
                    .header("content-type", "application/grpc")
                    .body(body)
                    .unwrap();
            let response = sender.send_request(request);
            stalled.spawn(async move { grpc_code(response.await.unwrap()).await });
        }
        let (mut probe, _probe_connection) = raw_client(receiver.addr).await;
        let mut probe_status = || {
            let response =
                probe.send_request(export_request(&receiver.endpoint(), SERVICES[1], vec![]));
            async move {
                tokio::time::timeout(Duration::from_secs(2), async {
                    grpc_code(response.await.unwrap()).await
                })
                .await
                .expect("probe must receive a gRPC status")
            }
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            while budget.available_permits() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("stalled uploads must occupy the admission slots");
        assert_eq!(probe_status().await, tonic::Code::ResourceExhausted);

        tokio::time::timeout(Duration::from_secs(7), async {
            while let Some(code) = stalled.join_next().await {
                assert_eq!(code.unwrap(), tonic::Code::DeadlineExceeded);
            }
        })
        .await
        .expect("stalled uploads must expire without client cancellation");
        assert_eq!(budget.available_permits(), MAX_OTLP_REQUESTS_PER_RUN);
        assert_eq!(probe_status().await, tonic::Code::Ok);
        receiver.stop().await;
    }

    async fn grpc_code(response: http::Response<hyper::body::Incoming>) -> tonic::Code {
        if let Some(status) = tonic::Status::from_header_map(response.headers()) {
            return status.code();
        }
        let body = response.into_body().collect().await.unwrap();
        tonic::Status::from_header_map(body.trailers().unwrap())
            .unwrap()
            .code()
    }

    async fn raw_client(
        addr: SocketAddr,
    ) -> (
        hyper::client::conn::http2::SendRequest<http_body_util::Full<bytes::Bytes>>,
        tokio_util::task::AbortOnDropHandle<()>,
    ) {
        let socket = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (sender, connection) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(socket))
                .await
                .unwrap();
        (
            sender,
            tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
                let _ = connection.await;
            })),
        )
    }

    fn export_request(
        endpoint: &str,
        service: &str,
        payload: Vec<u8>,
    ) -> http::Request<http_body_util::Full<bytes::Bytes>> {
        let mut frame = vec![0];
        frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        frame.extend(payload);
        http::Request::post(format!("{endpoint}/{service}/Export"))
            .header("content-type", "application/grpc")
            .body(http_body_util::Full::new(bytes::Bytes::from(frame)))
            .unwrap()
    }

    fn stored_request(kind: usize) -> Vec<u8> {
        use encore_telemetry::otlp::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
        use encore_telemetry::otlp::metrics::v1::{
            Gauge, Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics, metric,
            number_data_point,
        };
        use encore_telemetry::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span};
        use prost::Message;
        match kind {
            0 => ExportTraceServiceRequest {
                resource_spans: vec![ResourceSpans {
                    scope_spans: vec![ScopeSpans {
                        spans: vec![Span {
                            trace_id: vec![1; 16],
                            span_id: vec![2; 8],
                            ..Default::default()
                        }],
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
            }
            .encode_to_vec(),
            1 => ExportLogsServiceRequest {
                resource_logs: vec![ResourceLogs {
                    scope_logs: vec![ScopeLogs {
                        log_records: vec![LogRecord {
                            trace_id: vec![1; 16],
                            event_name: encore_telemetry::semconv::event::ENCORE_PAYLOAD.into(),
                            ..Default::default()
                        }],
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
            }
            .encode_to_vec(),
            2 => ExportMetricsServiceRequest {
                resource_metrics: vec![ResourceMetrics {
                    scope_metrics: vec![ScopeMetrics {
                        metrics: vec![Metric {
                            name: "cancelled_work".into(),
                            data: Some(metric::Data::Gauge(Gauge {
                                data_points: vec![NumberDataPoint {
                                    time_unix_nano: super::super::now_nanos(),
                                    value: Some(number_data_point::Value::AsInt(7)),
                                    ..Default::default()
                                }],
                            })),
                            ..Default::default()
                        }],
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
            }
            .encode_to_vec(),
            _ => unreachable!(),
        }
    }

    #[tokio::test]
    async fn cancelled_writes_keep_shared_capacity_until_storage_completes() {
        use encore_migrate::rusqlite::Connection;
        static BLOCKED: std::sync::Mutex<Option<Arc<tokio::sync::Notify>>> =
            std::sync::Mutex::new(None);
        fn busy(attempt: i32) -> bool {
            BLOCKED.lock().unwrap().as_ref().unwrap().notify_one();
            std::thread::sleep(Duration::from_millis(1));
            attempt < 5000
        }
        for (kind, service) in SERVICES.iter().enumerate() {
            let blocked = Arc::new(tokio::sync::Notify::new());
            *BLOCKED.lock().unwrap() = Some(blocked.clone());
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("traces.db");
            let store = super::super::TraceStore::open(&path).await.unwrap();
            store.conn().busy_handler(Some(busy)).unwrap();
            let blocker = Connection::open(&path).unwrap();
            blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
            let budget = Arc::new(Semaphore::new(1));
            let receiver = spawn_receiver(store.clone(), "cancelled".into(), budget.clone())
                .await
                .unwrap();
            let other = spawn_receiver(
                super::super::TraceStore::in_memory().await.unwrap(),
                "other".into(),
                budget,
            )
            .await
            .unwrap();
            let (mut sender, connection) = raw_client(receiver.addr).await;
            let request = export_request(&receiver.endpoint(), service, stored_request(kind));
            let call = tokio::spawn(sender.send_request(request));
            tokio::time::timeout(Duration::from_secs(2), blocked.notified())
                .await
                .expect("export must reach the blocked SQLite writer");
            call.abort();
            let _ = call.await;
            drop(sender);
            connection.abort();
            let _ = connection.await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            let (mut probe, probe_connection) = raw_client(other.addr).await;
            let mut statuses = Vec::new();
            for service in SERVICES {
                let response = tokio::time::timeout(
                    Duration::from_secs(1),
                    probe.send_request(export_request(&other.endpoint(), service, vec![])),
                )
                .await
                .unwrap()
                .unwrap();
                let header = response.headers().get("grpc-status").cloned();
                let body = response.into_body().collect().await.unwrap();
                statuses.push(header.or_else(|| {
                    body.trailers()
                        .and_then(|trailers| trailers.get("grpc-status").cloned())
                }));
            }
            let mut stopped = tokio::spawn(receiver.stop());
            let stopped_early = tokio::time::timeout(Duration::from_millis(20), &mut stopped)
                .await
                .is_ok();
            blocker.execute_batch("ROLLBACK").unwrap();
            if !stopped_early {
                stopped.await.unwrap();
            }
            assert!(!stopped_early, "stop must join admitted SQLite work");
            for service in SERVICES {
                let response = probe
                    .send_request(export_request(&other.endpoint(), service, vec![]))
                    .await
                    .unwrap();
                let body = response.into_body().collect().await.unwrap();
                assert_eq!(body.trailers().unwrap()["grpc-status"], "0");
            }
            other.stop().await;
            probe_connection.abort();
            assert!(
                statuses
                    .iter()
                    .all(|status| status.as_ref().is_some_and(|status| status == "8")),
                "cancelled {kind} work must retain admission across receivers and signals: {statuses:?}"
            );
            if kind == 2 {
                assert_eq!(
                    store
                        .list_metrics(
                            None,
                            &Default::default(),
                            &super::super::Window::last(60_000_000_000, 0)
                        )
                        .unwrap()
                        .len(),
                    1
                );
            } else {
                let trace = store
                    .get_trace(&encore_telemetry::otlp::items::TraceId([1; 16]))
                    .unwrap()
                    .expect("cancelled exports still finish storing admitted work");
                if kind == 0 {
                    assert_eq!(trace.resource_spans.len(), 1);
                } else {
                    assert_eq!(trace.resource_logs.len(), 1);
                }
            }
        }
    }

    #[tokio::test]
    async fn export_acknowledges_stored_spans_and_rejects_malformed_ids() {
        use encore_telemetry::otlp::collector::trace::v1::{
            ExportTraceServiceRequest, trace_service_client::TraceServiceClient,
        };
        use encore_telemetry::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span};
        let store = super::super::TraceStore::in_memory().await.unwrap();
        let receiver = spawn_local_receiver(store.clone(), "feature".into())
            .await
            .unwrap();
        let mut client = TraceServiceClient::connect(receiver.endpoint())
            .await
            .unwrap();
        let response = client
            .export(ExportTraceServiceRequest {
                resource_spans: vec![ResourceSpans {
                    scope_spans: vec![ScopeSpans {
                        spans: vec![
                            Span {
                                trace_id: vec![1; 16],
                                span_id: vec![2; 8],
                                name: "stored before ack".into(),
                                start_time_unix_nano: 1,
                                end_time_unix_nano: 2,
                                ..Default::default()
                            },
                            Span::default(),
                        ],
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
            })
            .await
            .unwrap()
            .into_inner();
        assert_eq!(response.partial_success.unwrap().rejected_spans, 1);
        assert!(
            store
                .get_trace(&encore_telemetry::otlp::items::TraceId([1; 16]))
                .unwrap()
                .is_some(),
            "successful exports must be readable before acknowledgement"
        );
        receiver.stop().await;
    }

    #[tokio::test]
    async fn payload_acknowledges_storage_with_metadata_and_partial_success() {
        use encore_telemetry::otlp::collector::logs::v1::logs_service_client::LogsServiceClient;
        use encore_telemetry::otlp::common::v1::{
            AnyValue, InstrumentationScope, KeyValue, any_value,
        };
        use encore_telemetry::otlp::items::TraceId;
        use encore_telemetry::otlp::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
        use encore_telemetry::otlp::resource::v1::Resource;
        let store = super::super::TraceStore::in_memory().await.unwrap();
        let receiver = spawn_local_receiver(store.clone(), "feature".into())
            .await
            .unwrap();
        let mut client = LogsServiceClient::connect(receiver.endpoint())
            .await
            .unwrap();
        let payload = LogRecord {
            trace_id: vec![1; 16],
            span_id: vec![0; 8],
            event_name: encore_telemetry::semconv::event::ENCORE_PAYLOAD.into(),
            body: Some(AnyValue {
                value: Some(any_value::Value::StringValue("payload".into())),
            }),
            ..Default::default()
        };
        let expected = ResourceLogs {
            resource: Some(Resource {
                attributes: vec![KeyValue {
                    key: "service.name".into(),
                    value: Some(AnyValue {
                        value: Some(any_value::Value::StringValue("users".into())),
                    }),
                }],
                ..Default::default()
            }),
            schema_url: "resource-schema".into(),
            scope_logs: vec![ScopeLogs {
                scope: Some(InstrumentationScope {
                    name: "payload-scope".into(),
                    version: "1".into(),
                    ..Default::default()
                }),
                schema_url: "scope-schema".into(),
                log_records: vec![payload.clone()],
            }],
        };
        let mut input = expected.clone();
        input.scope_logs[0].log_records.extend([
            LogRecord {
                trace_id: vec![1; 15],
                ..payload.clone()
            },
            LogRecord {
                trace_id: vec![],
                ..payload.clone()
            },
            LogRecord {
                event_name: String::new(),
                ..payload
            },
        ]);
        let response = client
            .export(ExportLogsServiceRequest {
                resource_logs: vec![input],
            })
            .await
            .unwrap()
            .into_inner();
        assert_eq!(response.partial_success.unwrap().rejected_log_records, 3);
        let trace = store.get_trace(&TraceId([1; 16])).unwrap().unwrap();
        assert_eq!(trace.resource_logs, vec![expected]);
        assert!(trace.resource_spans.is_empty());
        receiver.stop().await;
    }

    async fn shutdown_releases_store(cancel_stop: bool) {
        let store = super::super::TraceStore::in_memory().await.unwrap();
        let weak = Arc::downgrade(&store.inner);
        let mut released = store.inner.committed.subscribe();
        let receiver = spawn_local_receiver(store, "feature".into()).await.unwrap();
        let addr = receiver
            .endpoint()
            .strip_prefix("http://")
            .unwrap()
            .to_owned();
        let socket = tokio::net::TcpStream::connect(&addr).await.unwrap();
        let (mut sender, connection) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(socket))
                .await
                .unwrap();
        let connection = tokio::spawn(connection);
        let data = tokio_stream::iter([Ok::<_, std::convert::Infallible>(Frame::data(
            bytes::Bytes::from_static(&[0, 0, 0, 0, 8, 1]),
        ))]);
        use tokio_stream::StreamExt;
        let body = StreamBody::new(data.chain(tokio_stream::pending())).boxed();
        let req = http::Request::post(format!(
            "http://{addr}/opentelemetry.proto.collector.trace.v1.TraceService/Export"
        ))
        .header("content-type", "application/grpc")
        .body(body)
        .unwrap();
        let stalled = tokio::spawn(sender.send_request(req));
        for service in [
            "opentelemetry.proto.collector.trace.v1.TraceService",
            "opentelemetry.proto.collector.metrics.v1.MetricsService",
        ] {
            let body =
                http_body_util::Full::new(bytes::Bytes::from_static(&[0, 0, 0, 0, 0])).boxed();
            let req = http::Request::post(format!("http://{addr}/{service}/Export"))
                .header("content-type", "application/grpc")
                .body(body)
                .unwrap();
            let response = sender.send_request(req).await.unwrap();
            assert_eq!(response.status(), http::StatusCode::OK);
            let body = response.into_body().collect().await.unwrap();
            assert_eq!(body.trailers().unwrap()["grpc-status"], "0");
        }
        if cancel_stop {
            assert!(
                tokio::time::timeout(Duration::from_millis(10), receiver.stop())
                    .await
                    .is_err()
            );
        } else {
            drop(receiver);
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            while released.changed().await.is_ok() {}
            assert!(weak.upgrade().is_none(), "all routes release the store");
            let _ = stalled.await.unwrap();
            let _ = connection.await.unwrap();
        })
        .await
        .expect("local server must close its connections and release the store");
        assert!(tokio::net::TcpStream::connect(addr).await.is_err());
    }

    #[tokio::test]
    async fn drop_releases_connections_and_store() {
        shutdown_releases_store(false).await;
    }
    #[tokio::test]
    async fn cancelled_stop_releases_connections_and_store() {
        shutdown_releases_store(true).await;
    }
}
