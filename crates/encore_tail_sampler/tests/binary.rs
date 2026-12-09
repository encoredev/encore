#![cfg(feature = "binary")]

use encore_tail_sampler::otlp::{
    self,
    collector::{
        logs::v1::{
            ExportLogsServiceRequest, ExportLogsServiceResponse,
            logs_service_client::LogsServiceClient,
            logs_service_server::{LogsService, LogsServiceServer},
        },
        trace::v1::{
            ExportTraceServiceRequest, ExportTraceServiceResponse,
            trace_service_client::TraceServiceClient,
            trace_service_server::{TraceService, TraceServiceServer},
        },
    },
    logs::v1::{LogRecord, ResourceLogs, ScopeLogs},
    trace::v1::{ResourceSpans, ScopeSpans, Span},
};
use prost::Message;
use std::{
    io::Write,
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
    time::Duration,
};
use tokio_util::sync::CancellationToken;
use tonic::{
    Request, Response, Status,
    transport::{Channel, Endpoint},
};
use tonic_health::pb::{
    HealthCheckRequest, health_check_response::ServingStatus, health_client::HealthClient,
};

struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
impl ChildGuard {
    fn signal(&mut self, signal: &str) {
        assert!(
            Command::new("kill")
                .args([signal, &self.0.id().to_string()])
                .status()
                .unwrap()
                .success()
        );
    }
    async fn finish(mut self) -> std::process::Output {
        tokio::time::timeout(Duration::from_secs(8), async {
            while self.0.try_wait().unwrap().is_none() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("child exits");
        // Keep the guard armed until completion, including assertion failures.
        let stderr = self.0.stderr.take().unwrap();
        let mut text = String::new();
        std::io::Read::read_to_string(&mut std::io::BufReader::new(stderr), &mut text).unwrap();
        std::process::Output {
            status: self.0.wait().unwrap(),
            stdout: vec![],
            stderr: text.into_bytes(),
        }
    }
}
fn base(port: u16, sink: u16) -> serde_json::Value {
    serde_json::json!({"listen":format!("127.0.0.1:{port}"), "sampling":{"source":"config","policy":{"rules":[{"rate":1.0}]}}, "destinations":{"source":"config","targets":[{"id":"sink","protocol":"otlp_grpc","endpoint":format!("http://127.0.0.1:{sink}")}]}, "sampler":{"not_serving_delay":"0s", "drain_timeout":"1s", "flush_interval":"1ms"}, "server_grace":"20ms"})
}
fn port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}
fn start(dir: &tempfile::TempDir, v: &serde_json::Value) -> ChildGuard {
    let path = dir.path().join("config.toml");
    std::fs::write(&path, toml::to_string(v).unwrap()).unwrap();
    ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_encore-tail-sampler"))
            .arg("--config")
            .arg(path)
            .stderr(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    )
}
async fn connect(port: u16) -> Channel {
    let endpoint = Endpoint::from_shared(format!("http://127.0.0.1:{port}"))
        .unwrap()
        .connect_timeout(Duration::from_millis(200));
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(c) = endpoint.connect().await {
                break c;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("receiver starts")
}
fn trace() -> ExportTraceServiceRequest {
    ExportTraceServiceRequest {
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
}
fn payload() -> ExportLogsServiceRequest {
    ExportLogsServiceRequest {
        resource_logs: vec![ResourceLogs {
            scope_logs: vec![ScopeLogs {
                log_records: vec![LogRecord {
                    trace_id: vec![1; 16],
                    span_id: vec![2; 8],
                    event_name: "encore.payload".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
}
#[derive(Clone, Default)]
struct Sink(Arc<AtomicUsize>, Arc<AtomicUsize>);
#[tonic::async_trait]
impl TraceService for Sink {
    async fn export(
        &self,
        r: Request<ExportTraceServiceRequest>,
    ) -> Result<Response<ExportTraceServiceResponse>, Status> {
        self.0.fetch_add(
            r.into_inner()
                .resource_spans
                .iter()
                .flat_map(|r| &r.scope_spans)
                .map(|s| s.spans.len())
                .sum::<usize>(),
            SeqCst,
        );
        Ok(Response::new(Default::default()))
    }
}
#[tonic::async_trait]
impl LogsService for Sink {
    async fn export(
        &self,
        r: Request<ExportLogsServiceRequest>,
    ) -> Result<Response<ExportLogsServiceResponse>, Status> {
        self.1.fetch_add(
            r.into_inner()
                .resource_logs
                .iter()
                .flat_map(|r| &r.scope_logs)
                .map(|s| s.log_records.len())
                .sum::<usize>(),
            SeqCst,
        );
        Ok(Response::new(Default::default()))
    }
}

#[tokio::test]
async fn http_trace_and_gzip_payload_share_sampling_with_grpc() {
    let sink = Sink::default();
    let listener = otlp::server::bind("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let sink_port = listener.local_addr().unwrap().port();
    let (_, health) = tonic_health::server::health_reporter();
    let stop = CancellationToken::new();
    let server = tokio::spawn(otlp::server::serve_otlp_grpc(
        listener,
        tonic::service::Routes::new(TraceServiceServer::new(sink.clone()))
            .add_service(LogsServiceServer::new(sink.clone())),
        health,
        stop.clone(),
        Duration::from_millis(10),
    ));
    let dir = tempfile::tempdir().unwrap();
    let p = port();
    let mut v = base(p, sink_port);
    v["sampler"]["max_tenant_ingress_requests_per_second"] = 8.into();
    // Rate-one policies buffer too; decide within the scrape deadline.
    v["sampler"]["tenant_limits"] = serde_json::json!({"trace_idle_timeout":"250ms"});
    let metrics_port = std::iter::repeat_with(port)
        .find(|port| *port != p)
        .unwrap();
    v["metrics"] = serde_json::json!({"listen":format!("127.0.0.1:{metrics_port}")});
    v["auth"] =
        serde_json::json!({"type":"static", "header":"authorization", "value":"Bearer test-token"});
    let mut child = start(&dir, &v);
    let channel = connect(p).await;
    let client = reqwest::Client::builder()
        .http1_only()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let scrape = || client.get(format!("http://127.0.0.1:{metrics_port}/metrics"));
    let response = scrape().send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers()["content-type"],
        "text/plain; version=0.0.4; charset=utf-8"
    );
    let head = client
        .head(format!("http://127.0.0.1:{metrics_port}/metrics"))
        .send()
        .await
        .unwrap();
    assert_eq!(head.status(), 405);
    assert_eq!(head.headers()["allow"], "GET");
    let otlp_response = client
        .get(format!("http://127.0.0.1:{p}/metrics"))
        .send()
        .await
        .unwrap();
    assert_ne!(
        otlp_response.headers().get("content-type"),
        response.headers().get("content-type")
    );
    assert!(
        !otlp_response
            .text()
            .await
            .unwrap()
            .contains("encore_tail_sampler_")
    );
    assert_eq!(
        client
            .post(format!("http://127.0.0.1:{metrics_port}/v1/traces"))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    let post = |signal| {
        client
            .post(format!("http://127.0.0.1:{p}/v1/{signal}"))
            .header("content-type", "application/x-protobuf")
    };
    let response = post("traces").body(vec![255]).send().await.unwrap();
    assert_eq!(response.status(), 401, "auth precedes protobuf decoding");
    let response = post("metrics")
        .bearer_auth("test-token")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 404);
    let response = post("traces")
        .bearer_auth("test-token")
        .body(trace().encode_to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "application/x-protobuf");
    assert!(
        ExportTraceServiceResponse::decode(response.bytes().await.unwrap())
            .unwrap()
            .partial_success
            .is_none()
    );

    let gzip = |bytes: &[u8]| {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    };
    let response = post("traces")
        .bearer_auth("test-token")
        .header("content-encoding", "gzip")
        .body(gzip(&vec![0; 4 * 1024 * 1024 + 1]))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 413);

    // A gRPC trace and HTTP payload for the same trace enter the same pipeline.
    let mut request = Request::new(trace());
    request
        .metadata_mut()
        .insert("authorization", "Bearer test-token".parse().unwrap());
    TraceServiceClient::new(channel)
        .export(request)
        .await
        .unwrap();
    let response = post("logs")
        .bearer_auth("test-token")
        .header("content-encoding", "gzip")
        .body(gzip(&payload().encode_to_vec()))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(
        ExportLogsServiceResponse::decode(response.bytes().await.unwrap())
            .unwrap()
            .partial_success
            .is_none()
    );

    let text = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let text = scrape().send().await.unwrap().text().await.unwrap();
            if text.contains(
                "encore_tail_sampler_downstream_accepted_items_total{service=\"tail-sampler\"} 3\n",
            ) {
                break text;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("scrape reflects downstream acknowledgments");
    assert!(text.contains(
        "encore_tail_sampler_admitted_items_total{service=\"tail-sampler\",signal=\"traces\"} 2\n"
    ));
    assert!(text.contains(
        "encore_tail_sampler_admitted_items_total{service=\"tail-sampler\",signal=\"logs\"} 1\n"
    ));
    for gauge in ["ingest_queued_items", "ingest_oldest_pending_age_seconds"] {
        let name = format!("encore_tail_sampler_{gauge}");
        assert!(text.contains(&format!("# TYPE {name} gauge\n")), "{text}");
        assert!(
            text.contains(&format!("{name}{{service=\"tail-sampler\"}} 0\n")),
            "{text}"
        );
    }
    let empty_export = || post("traces").bearer_auth("test-token").body(Vec::new());
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let response = empty_export().send().await.unwrap();
            if response.status() == 429 {
                assert_eq!(response.headers()["retry-after"], "1");
                break;
            }
            assert_eq!(response.status(), 200);
        }
    })
    .await
    .expect("HTTP export rate is limited");
    let text = scrape().send().await.unwrap().text().await.unwrap();
    assert!(
        text.contains(
            "# TYPE encore_tail_sampler_retryable_ingress_refused_requests_total counter\n"
        ),
        "{text}"
    );
    assert!(text.contains("retryable_ingress_refused_requests_total{service=\"tail-sampler\",reason=\"ingress_rate_requests\"} 1\n"), "{text}");
    assert!(!text.contains("test-token"));
    child.signal("-TERM");
    let out = child.finish().await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(sink.0.load(SeqCst), 2);
    assert_eq!(sink.1.load(SeqCst), 1);
    stop.cancel();
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn bearer_trace_payload_public_health_and_sigterm() {
    let sink = Sink::default();
    let listener = otlp::server::bind("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let sink_port = listener.local_addr().unwrap().port();
    let (_, health) = tonic_health::server::health_reporter();
    let stop = CancellationToken::new();
    let server = tokio::spawn(otlp::server::serve_otlp_grpc(
        listener,
        tonic::service::Routes::new(TraceServiceServer::new(sink.clone()))
            .add_service(LogsServiceServer::new(sink.clone())),
        health,
        stop.clone(),
        Duration::from_millis(10),
    ));
    let dir = tempfile::tempdir().unwrap();
    let p = port();
    let mut v = base(p, sink_port);
    v["sampler"]["not_serving_delay"] = "2s".into();
    v["sampler"]["ingest_queue"] = 8.into();
    v["sampler"]["max_tenant_ingress_requests_per_second"] = 1024.into();
    v["auth"] = serde_json::json!({"type":"static", "header":"authorization", "value":"Bearer top-secret-token"});
    let mut child = start(&dir, &v);
    let channel = connect(p).await;
    let stalled = tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, p))
        .await
        .unwrap();
    let mut health = HealthClient::new(channel.clone());
    assert_eq!(
        health
            .check(HealthCheckRequest::default())
            .await
            .unwrap()
            .into_inner()
            .status(),
        ServingStatus::Serving
    );
    assert_eq!(
        health
            .check(HealthCheckRequest {
                service: "opentelemetry.proto.collector.trace.v1.TraceService".into()
            })
            .await
            .unwrap()
            .into_inner()
            .status(),
        ServingStatus::Serving
    );
    // Unauthorized metadata is rejected while the protobuf body is still incomplete.
    let stream = tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, p))
        .await
        .unwrap();
    let (mut sender, connection) = h2::client::handshake(stream).await.unwrap();
    let driver = tokio::spawn(connection);
    let (response, mut body) = sender
        .send_request(
            http::Request::post(format!(
                "http://localhost:{p}/opentelemetry.proto.collector.trace.v1.TraceService/Export"
            ))
            .header("content-type", "application/grpc")
            .body(())
            .unwrap(),
            false,
        )
        .unwrap();
    body.send_data(bytes::Bytes::from_static(&[0, 0, 0, 0, 8, 1]), false)
        .unwrap();
    let response = tokio::time::timeout(Duration::from_secs(2), response)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.headers()["grpc-status"], "16");
    drop((body, sender, response));
    driver.abort();
    let _ = driver.await;
    let mut client = TraceServiceClient::new(channel.clone());
    for value in [
        None,
        Some("Bearer wrong"),
        Some("Basic top-secret-token"),
        Some("Bearer  top-secret-token"),
    ] {
        let mut r = Request::new(trace());
        if let Some(value) = value {
            r.metadata_mut()
                .insert("authorization", value.parse().unwrap());
        }
        assert_eq!(
            client.export(r).await.unwrap_err().code(),
            tonic::Code::Unauthenticated
        );
    }
    let mut r = Request::new(trace());
    r.metadata_mut()
        .append("authorization", "Bearer top-secret-token".parse().unwrap());
    r.metadata_mut()
        .append("authorization", "Bearer top-secret-token".parse().unwrap());
    assert_eq!(
        client.export(r).await.unwrap_err().code(),
        tonic::Code::Unauthenticated
    );
    let mut r = Request::new(trace());
    r.metadata_mut()
        .insert("authorization", "Bearer top-secret-token".parse().unwrap());
    r.metadata_mut()
        .insert("x-encore-tenant", "attacker".parse().unwrap());
    client.export(r).await.unwrap();
    let mut r = Request::new(payload());
    r.metadata_mut()
        .insert("authorization", "Bearer top-secret-token".parse().unwrap());
    LogsServiceClient::new(channel.clone())
        .export(r)
        .await
        .unwrap();
    let request = |count| {
        let mut message = trace();
        let spans = &mut message.resource_spans[0].scope_spans[0].spans;
        spans.resize(count, spans[0].clone());
        let mut request = Request::new(message);
        request
            .metadata_mut()
            .insert("authorization", "Bearer top-secret-token".parse().unwrap());
        request
    };
    let oversized = client.export(request(9)).await.unwrap_err();
    assert_eq!(oversized.code(), tonic::Code::ResourceExhausted);
    assert!(!otlp::export::ExportError::Grpc(oversized).is_retryable());
    const ROUNDS: usize = 32;
    const BATCHES: usize = 16;
    const SPANS: usize = 8;
    for _ in 0..ROUNDS {
        let mut burst = tokio::task::JoinSet::new();
        for _ in 0..BATCHES {
            let mut client = TraceServiceClient::new(channel.clone());
            let request = request(SPANS);
            burst.spawn(async move { client.export(request).await.unwrap() });
        }
        while let Some(result) = burst.join_next().await {
            result.unwrap();
        }
    }
    child.signal("-TERM");
    tokio::time::timeout(Duration::from_millis(400), async {
        loop {
            if health
                .check(HealthCheckRequest::default())
                .await
                .unwrap()
                .into_inner()
                .status()
                == ServingStatus::NotServing
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("NOT_SERVING is observable before transport drain");
    let mut during_shutdown = Request::new(trace());
    during_shutdown
        .metadata_mut()
        .insert("authorization", "Bearer top-secret-token".parse().unwrap());
    client
        .export(during_shutdown)
        .await
        .expect("valid export during NOT_SERVING delay");
    let out = child.finish().await;
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.contains("shutdown: drained"));
    let total = ROUNDS * BATCHES * SPANS + 3;
    assert!(!stderr.contains("top-secret"));
    assert_eq!(sink.0.load(SeqCst), total - 1);
    assert_eq!(sink.1.load(SeqCst), 1);
    drop(stalled);
    stop.cancel();
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn plaintext_ctrl_c_and_offline_check() {
    let dir = tempfile::tempdir().unwrap();
    let p = port();
    let v = base(p, port());
    let mut child = start(&dir, &v);
    let channel = connect(p).await;
    TraceServiceClient::new(channel)
        .export(ExportTraceServiceRequest::default())
        .await
        .unwrap();
    // Occupied listen port and unreachable output do not affect offline validation.
    let out = Command::new(env!("CARGO_BIN_EXE_encore-tail-sampler"))
        .args([
            "--config",
            dir.path().join("config.toml").to_str().unwrap(),
            "--check-config",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    child.signal("-INT");
    let out = child.finish().await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[tokio::test]
async fn deadline_and_runtime_exit_are_distinct() {
    let dir = tempfile::tempdir().unwrap();
    let p = port();
    let mut v = base(p, port());
    v["sampler"]["drain_timeout"] = "0s".into();
    v["sampler"]["tenant_limits"] = serde_json::json!({"span_limit":1});
    // Nonempty output retries an unreachable sink and cannot drain at zero deadline.
    let mut child = start(&dir, &v);
    let channel = connect(p).await;
    TraceServiceClient::new(channel)
        .export(trace())
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    child.signal("-TERM");
    let out = child.finish().await;
    let text = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1));
    assert!(text.contains("shutdown: deadline exceeded"));
    assert!(!text.contains("stats:"));
    assert!(!text.contains("DEBUG discard:"));
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let v = base(occupied.local_addr().unwrap().port(), port());
    let child = start(&dir, &v);
    let out = child.finish().await;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("runtime: bind failed"));
}

#[tokio::test]
async fn metrics_requires_numeric_loopback_and_offline_check_does_not_bind() {
    let dir = tempfile::tempdir().unwrap();
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let p = occupied.local_addr().unwrap().port();
    let path = dir.path().join("check.toml");
    let mut v = base(port(), port());
    let check = |v: &serde_json::Value| {
        std::fs::write(&path, toml::to_string(v).unwrap()).unwrap();
        Command::new(env!("CARGO_BIN_EXE_encore-tail-sampler"))
            .arg("--config")
            .arg(&path)
            .arg("--check-config")
            .output()
            .unwrap()
    };
    for listen in ["0.0.0.0:9464", "[::]:9464", "localhost:9464"] {
        v["metrics"] = serde_json::json!({"listen":listen});
        assert_eq!(check(&v).status.code(), Some(2), "{listen}");
    }
    v["metrics"]["listen"] = "[::1]:9464".into();
    assert!(check(&v).status.success());
    v["metrics"]["listen"] = format!("127.0.0.1:{p}").into();
    assert!(check(&v).status.success());
    let out = start(&dir, &v).finish().await;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("runtime: metrics bind failed"));
}

#[tokio::test]
async fn bad_configs_fail_before_bind_without_echo() {
    let dir = tempfile::tempdir().unwrap();
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let p = occupied.local_addr().unwrap().port();
    for field in [
        "unknown-secret",
        "tenant",
        "sampling",
        "sampler",
        "listen",
        "tls",
        "bearer_env",
        "destinations",
    ] {
        let mut v = base(p, port());
        v[field] = match field {
            "tenant" => "legacy".into(),
            "sampling" => {
                serde_json::json!({"source":"config","policy":{"rules":[{"rate":1.01}]}})
            }
            "sampler" => serde_json::json!({"ingest_queue":0}),
            "listen" => "0.0.0.0:4317".into(),
            "tls" => serde_json::json!({"cert":"secret-missing.pem","key":"secret.pem"}),
            "bearer_env" => "MISSING_SECRET".into(),
            "destinations" => {
                serde_json::json!([{"kind":{"otlp_grpc":{"endpoint":"http://user:secret-value@127.0.0.1:4317"}}}])
            }
            _ => "secret-value".into(),
        };
        let child = start(&dir, &v);
        let out = child.finish().await;
        let text = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{text}");
        assert!(
            !text.contains("secret-value")
                && !text.contains("unknown-secret")
                && !text.contains("secret-missing")
        );
        assert!(!text.contains("bind failed"));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn descriptor_exhaustion_recovers_without_receiver_exit() {
    let sink = Sink::default();
    let listener = otlp::server::bind("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let sink_port = listener.local_addr().unwrap().port();
    let (_, health) = tonic_health::server::health_reporter();
    let stop = CancellationToken::new();
    let server = tokio::spawn(otlp::server::serve_otlp_grpc(
        listener,
        tonic::service::Routes::new(TraceServiceServer::new(sink.clone())),
        health,
        stop.clone(),
        Duration::from_millis(10),
    ));
    let dir = tempfile::tempdir().unwrap();
    let p = port();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, toml::to_string(&base(p, sink_port)).unwrap()).unwrap();
    // Only the exec'd child inherits the reduced soft descriptor limit.
    let mut child = ChildGuard(
        Command::new("/bin/sh")
            .args([
                "-c",
                "ulimit -S -n 64 && exec \"$1\" --config \"$2\"",
                "sampler-low-fd",
            ])
            .arg(env!("CARGO_BIN_EXE_encore-tail-sampler"))
            .arg(path)
            .stderr(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let channel = connect(p).await;
    HealthClient::new(channel.clone())
        .check(HealthCheckRequest::default())
        .await
        .unwrap();
    let mut peers = Vec::new();
    for _ in 0..100 {
        if let Ok(Ok(mut socket)) = tokio::time::timeout(
            Duration::from_millis(50),
            tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, p)),
        )
        .await
        {
            // A dual-protocol listener sends SETTINGS after identifying HTTP/2.
            let _ = tokio::io::AsyncWriteExt::write_all(
                &mut socket,
                b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n",
            )
            .await;
            peers.push(socket);
        }
    }
    assert!(
        peers.len() > 64,
        "peers exceed the child's descriptor limit"
    );
    let mut accepted = 0;
    let mut queued = 0;
    let mut rejected = 0;
    // Descriptor exhaustion may consume and reject a queued connection.
    for peer in &mut peers {
        let mut header = [0; 9];
        match tokio::time::timeout(
            Duration::from_millis(20),
            tokio::io::AsyncReadExt::read_exact(peer, &mut header),
        )
        .await
        {
            Ok(Ok(_)) => {
                assert_eq!(header[3], 4);
                accepted += 1;
            }
            Ok(Err(error))
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::UnexpectedEof
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::ConnectionAborted
                ) =>
            {
                rejected += 1
            }
            Ok(Err(error)) => panic!("unexpected peer I/O error: {error}"),
            Err(_) => queued += 1,
        }
    }
    assert!(accepted > 0 && accepted < 64);
    assert!(
        queued + rejected > 0,
        "descriptor pressure queues or rejects peers below the 256-connection capacity"
    );
    assert!(
        child.0.try_wait().unwrap().is_none(),
        "accept resource pressure must not terminate the receiver"
    );
    HealthClient::new(channel.clone())
        .check(HealthCheckRequest::default())
        .await
        .unwrap();
    drop((peers, channel));
    let fresh = connect(p).await;
    HealthClient::new(fresh.clone())
        .check(HealthCheckRequest::default())
        .await
        .unwrap();
    TraceServiceClient::new(fresh)
        .export(trace())
        .await
        .unwrap();
    child.signal("-TERM");
    let out = child.finish().await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(sink.0.load(SeqCst), 1);
    stop.cancel();
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn loopback_without_bearer_accepts_unneeded_authorization() {
    let dir = tempfile::tempdir().unwrap();
    let p = port();
    let v = base(p, port());
    let mut child = start(&dir, &v);
    let mut client = TraceServiceClient::new(connect(p).await);
    for authorization in [None, Some("Basic irrelevant")] {
        let mut request = Request::new(ExportTraceServiceRequest::default());
        if let Some(value) = authorization {
            request
                .metadata_mut()
                .insert("authorization", value.parse().unwrap());
        }
        client.export(request).await.unwrap();
    }
    child.signal("-TERM");
    let out = child.finish().await;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
