use super::*;
use crate::otlp::{
    collector::{logs::v1 as logs, metrics::v1 as metrics, trace::v1 as traces},
    logs::v1::{LogRecord, ResourceLogs, ScopeLogs},
    metrics::v1::{Gauge, Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics, metric},
    trace::v1::{ResourceSpans, ScopeSpans, Span},
};
use prost::Message;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

fn batch() -> OtlpBatch {
    OtlpBatch {
        traces: traces::ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans: vec![Span::default(); 3],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        },
        logs: logs::ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                scope_logs: vec![ScopeLogs {
                    log_records: vec![LogRecord::default(); 3],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        },
        metrics: metrics::ExportMetricsServiceRequest {
            resource_metrics: vec![ResourceMetrics {
                scope_metrics: vec![ScopeMetrics {
                    metrics: vec![Metric {
                        data: Some(metric::Data::Gauge(Gauge {
                            data_points: vec![NumberDataPoint::default(); 3],
                        })),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        },
    }
}

async fn check(destination: Arc<dyn Destination>, calls: Arc<AtomicUsize>, dropped: u64) {
    let exporter = Exporter::spawn(destination, ExportConfig::default(), Arc::default());
    assert!(exporter.send(batch()));
    exporter.flush().await;
    let stats = exporter.stats();
    assert_eq!(
        (stats.items, stats.dropped, stats.retries, stats.failures),
        (9 - dropped, dropped, 0, 0)
    );
    assert_eq!(
        (
            stats.downstream_rejected_spans,
            stats.downstream_rejected_log_records,
            stats.downstream_rejected_data_points
        ),
        (dropped / 3, dropped / 3, dropped / 3)
    );
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    exporter.finish().await;
}

#[tokio::test]
async fn http_partial_success_is_loss_not_retry() {
    for rejected in [0, 1, -1, 99] {
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let app = axum::Router::new().route(
            "/{*path}",
            axum::routing::post(move || {
                let calls = counted.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    // All three partial-success messages have the same wire layout.
                    traces::ExportTraceServiceResponse {
                        partial_success: Some(traces::ExportTracePartialSuccess {
                            rejected_spans: rejected,
                            error_message: "receiver warning".into(),
                        }),
                    }
                    .encode_to_vec()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut destination =
            super::http::OtlpHttpDestination::new(&url, [], Signal::Traces).unwrap();
        destination.test_all_signals(&url);
        check(
            Arc::new(destination),
            calls,
            rejected.clamp(0, 3) as u64 * 3,
        )
        .await;
        task.abort();
    }
}

#[tokio::test]
async fn http_partial_loss_survives_later_retry_failure_and_timeout() {
    use axum::{http::StatusCode, response::IntoResponse};
    use std::time::Duration;
    for mode in [0, 1, 2] {
        let traces = Arc::new(AtomicUsize::new(0));
        let logs = Arc::new(AtomicUsize::new(0));
        let trace_calls = traces.clone();
        let log_calls = logs.clone();
        let app = axum::Router::new()
            .route(
                "/v1/traces",
                axum::routing::post(move || {
                    let calls = trace_calls.clone();
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        traces::ExportTraceServiceResponse {
                            partial_success: Some(traces::ExportTracePartialSuccess {
                                rejected_spans: 1,
                                error_message: String::new(),
                            }),
                        }
                        .encode_to_vec()
                    }
                }),
            )
            .route(
                "/v1/logs",
                axum::routing::post(move || {
                    let calls = log_calls.clone();
                    async move {
                        let attempt = calls.fetch_add(1, Ordering::SeqCst);
                        if mode == 2 {
                            std::future::pending::<()>().await;
                        }
                        if mode == 1 {
                            return StatusCode::BAD_REQUEST.into_response();
                        }
                        if attempt == 0 {
                            return StatusCode::SERVICE_UNAVAILABLE.into_response();
                        }
                        Vec::<u8>::new().into_response()
                    }
                }),
            )
            .route(
                "/v1/metrics",
                axum::routing::post(|| async { Vec::<u8>::new() }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut destination = OtlpHttpDestination::new(&url, [], Signal::Traces).unwrap();
        destination.test_all_signals(&url);
        let config = ExportConfig {
            retries: if mode == 2 { 0 } else { 1 },
            timeout: Duration::from_millis(200),
            initial_backoff: Duration::ZERO,
            ..Default::default()
        };
        let exporter = Exporter::spawn(Arc::new(destination), config, Arc::default());
        exporter.send(batch());
        exporter.flush().await;
        let stats = exporter.stats();
        assert_eq!(stats.downstream_rejected_spans, 1);
        assert_eq!(
            stats.downstream_rejected_log_records + stats.downstream_rejected_data_points,
            0
        );
        assert_eq!(
            (stats.items, stats.dropped, stats.retries, stats.failures),
            if mode == 0 {
                (8, 1, 1, 0)
            } else {
                (2, 7, 0, 1)
            }
        );
        assert_eq!(traces.load(Ordering::SeqCst), 1);
        assert_eq!(logs.load(Ordering::SeqCst), if mode == 0 { 2 } else { 1 });
        exporter.finish().await;
        task.abort();
    }
}

#[tokio::test]
async fn http_malformed_success_is_not_delivery_or_retry() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();
    let app = axum::Router::new().route(
        "/{*path}",
        axum::routing::post(move || {
            let calls = counted.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                vec![0xffu8]
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let exporter = Exporter::spawn(
        Arc::new(OtlpHttpDestination::new(&url, [], Signal::Traces).unwrap()),
        ExportConfig::default(),
        Arc::default(),
    );
    exporter.send(batch());
    exporter.flush().await;
    let stats = exporter.stats();
    assert_eq!(
        (stats.items, stats.dropped, stats.retries, stats.failures),
        (0, 9, 0, 1)
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    exporter.finish().await;
    task.abort();
}

#[derive(Clone)]
struct Receiver {
    calls: Arc<AtomicUsize>,
    rejected: i64,
}
macro_rules! receiver {
    ($service:path, $request:ty, $response:ty, $partial:ty, $field:ident) => {
        #[tonic::async_trait]
        impl $service for Receiver {
            async fn export(
                &self,
                _: tonic::Request<$request>,
            ) -> Result<tonic::Response<$response>, tonic::Status> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                let mut partial = <$partial>::default();
                partial.$field = self.rejected;
                partial.error_message = "receiver warning".into();
                let mut response = <$response>::default();
                response.partial_success = Some(partial);
                Ok(tonic::Response::new(response))
            }
        }
    };
}
receiver!(
    traces::trace_service_server::TraceService,
    traces::ExportTraceServiceRequest,
    traces::ExportTraceServiceResponse,
    traces::ExportTracePartialSuccess,
    rejected_spans
);
receiver!(
    logs::logs_service_server::LogsService,
    logs::ExportLogsServiceRequest,
    logs::ExportLogsServiceResponse,
    logs::ExportLogsPartialSuccess,
    rejected_log_records
);
receiver!(
    metrics::metrics_service_server::MetricsService,
    metrics::ExportMetricsServiceRequest,
    metrics::ExportMetricsServiceResponse,
    metrics::ExportMetricsPartialSuccess,
    rejected_data_points
);

#[tokio::test]
async fn grpc_partial_success_is_loss_not_retry() {
    for rejected in [0, 1, -1, 99] {
        let calls = Arc::new(AtomicUsize::new(0));
        let receiver = Receiver {
            calls: calls.clone(),
            rejected,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(traces::trace_service_server::TraceServiceServer::new(
                    receiver.clone(),
                ))
                .add_service(logs::logs_service_server::LogsServiceServer::new(
                    receiver.clone(),
                ))
                .add_service(metrics::metrics_service_server::MetricsServiceServer::new(
                    receiver,
                ))
                .serve_with_incoming(futures_util::stream::unfold(
                    listener,
                    |listener| async move {
                        Some((listener.accept().await.map(|(socket, _)| socket), listener))
                    },
                ))
                .await
                .unwrap();
        });
        check(
            Arc::new(OtlpGrpcDestination::new(&url, []).unwrap()),
            calls,
            rejected.clamp(0, 3) as u64 * 3,
        )
        .await;
        task.abort();
    }
}
