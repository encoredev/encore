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
use std::{
    io::BufRead,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio_util::sync::CancellationToken;
use tonic::{
    Request, Response, Status,
    transport::{Channel, Endpoint},
};
use tonic_health::pb::{HealthCheckRequest, health_client::HealthClient};

struct Process {
    child: Child,
    text: Arc<Mutex<String>>,
    reader: Option<std::thread::JoinHandle<()>>,
}
impl Process {
    fn start(path: &std::path::Path, ca: &std::path::Path) -> Self {
        Self::start_with_log_filter(path, ca, Some("encore_tail_sampler::discard=debug"))
    }

    fn start_with_log_filter(
        path: &std::path::Path,
        ca: &std::path::Path,
        filter: Option<&str>,
    ) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_encore-tail-sampler"));
        if let Some(filter) = filter {
            command.env("RUST_LOG", filter);
        } else {
            command.env_remove("RUST_LOG");
        }
        let mut child = command
            .args(["--config", path.to_str().unwrap()])
            .env("SSL_CERT_FILE", ca)
            .stderr(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let stderr = child.stderr.take().unwrap();
        let text = Arc::new(Mutex::new(String::new()));
        let lines = text.clone();
        let reader = std::thread::spawn(move || {
            for line in std::io::BufReader::new(stderr).lines() {
                let Ok(line) = line else { break };
                let mut text = lines.lock().unwrap();
                text.push_str(&line);
                text.push('\n');
            }
        });
        Self {
            child,
            text,
            reader: Some(reader),
        }
    }
    async fn observes(&mut self, expected: &str) {
        let observed = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if self.text.lock().unwrap().contains(expected) {
                    return true;
                }
                if self.child.try_wait().unwrap().is_some() {
                    return false;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or(false);
        assert!(
            observed,
            "missing {expected}: {}",
            self.text.lock().unwrap()
        );
    }
    fn signal(&self, signal: &str) {
        assert!(
            Command::new("kill")
                .args([signal, &self.child.id().to_string()])
                .status()
                .unwrap()
                .success()
        );
    }
    async fn finish(mut self) -> (std::process::ExitStatus, String) {
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                if let Some(status) = self.child.try_wait().unwrap() {
                    break status;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("multi-tenant host exits");
        let status = self.child.wait().unwrap();
        self.reader.take().unwrap().join().unwrap();
        let text = self.text.lock().unwrap().clone();
        (status, text)
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}
fn port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}
fn jwt(key: &rcgen::KeyPair, app: &str, revision: u64, sampling: serde_json::Value) -> String {
    jwt_policy(
        key,
        app,
        serde_json::json!({"version":2,"revision":revision,"sampling":sampling}),
    )
}
fn jwt_policy(key: &rcgen::KeyPair, app: &str, policy: serde_json::Value) -> String {
    jsonwebtoken::encode(&jsonwebtoken::Header::new(jsonwebtoken::Algorithm::EdDSA), &serde_json::json!({
        "iss":"telemetry-ingestion", "aud":["telemetry-ingestion"], "app_id":app, "env_type":"production", "env_id":"env_0000000000000000000g",
        "telemetry_policy":policy
    }), &jsonwebtoken::EncodingKey::from_ed_pem(key.serialize_pem().as_bytes()).unwrap()).unwrap()
}
fn authorized<T>(body: T, token: &str) -> Request<T> {
    let mut request = Request::new(body);
    request
        .metadata_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    request
        .metadata_mut()
        .insert("x-encore-tenant", "attacker".parse().unwrap());
    request
}
fn trace(id: u8, span: u8) -> ExportTraceServiceRequest {
    ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            scope_spans: vec![ScopeSpans {
                spans: vec![Span {
                    trace_id: vec![id; 16],
                    span_id: vec![span; 8],
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
}
fn payload(id: u8) -> ExportLogsServiceRequest {
    ExportLogsServiceRequest {
        resource_logs: vec![ResourceLogs {
            scope_logs: vec![ScopeLogs {
                log_records: vec![LogRecord {
                    trace_id: vec![id; 16],
                    span_id: vec![1; 8],
                    event_name: "encore.payload".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
}
#[derive(Debug)]
struct Captured {
    token: String,
    payload: bool,
    ids: Vec<(u8, u8)>,
    extra: bool,
}
#[derive(Clone, Default)]
struct Sink(Arc<Mutex<Vec<Captured>>>);
#[tonic::async_trait]
impl TraceService for Sink {
    async fn export(
        &self,
        request: Request<ExportTraceServiceRequest>,
    ) -> Result<Response<ExportTraceServiceResponse>, Status> {
        let token = request
            .metadata()
            .get("authorization")
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let extra = request.metadata().contains_key("x-encore-tenant");
        let ids = request
            .into_inner()
            .resource_spans
            .into_iter()
            .flat_map(|r| r.scope_spans)
            .flat_map(|s| s.spans)
            .map(|s| (s.trace_id[0], s.span_id[0]))
            .collect();
        self.0.lock().unwrap().push(Captured {
            token,
            payload: false,
            ids,
            extra,
        });
        Ok(Response::new(Default::default()))
    }
}
#[tonic::async_trait]
impl LogsService for Sink {
    async fn export(
        &self,
        request: Request<ExportLogsServiceRequest>,
    ) -> Result<Response<ExportLogsServiceResponse>, Status> {
        let token = request
            .metadata()
            .get("authorization")
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let extra = request.metadata().contains_key("x-encore-tenant");
        let ids = request
            .into_inner()
            .resource_logs
            .into_iter()
            .flat_map(|r| r.scope_logs)
            .flat_map(|s| s.log_records)
            .map(|s| (s.trace_id[0], s.span_id[0]))
            .collect();
        self.0.lock().unwrap().push(Captured {
            token,
            payload: true,
            ids,
            extra,
        });
        Ok(Response::new(Default::default()))
    }
}
async fn connect(port: u16) -> Channel {
    Endpoint::from_shared(format!("http://127.0.0.1:{port}"))
        .unwrap()
        .connect()
        .await
        .unwrap()
}
async fn unsigned_body_is_rejected_before_decode(port: u16) {
    let stream = tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port))
        .await
        .unwrap();
    let (mut sender, connection) = h2::client::handshake(stream).await.unwrap();
    let driver = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(connection));
    let (response, mut body) = sender
        .send_request(
            http::Request::post(format!(
                "http://localhost:{port}/opentelemetry.proto.collector.trace.v1.TraceService/Export"
            ))
            .header("content-type", "application/grpc")
            .body(())
            .unwrap(),
            false,
        )
        .unwrap();
    body.send_data(bytes::Bytes::from_static(&[0, 0, 0, 0, 8, 1]), false)
        .unwrap();
    let response = tokio::time::timeout(Duration::from_secs(1), response)
        .await
        .expect("authenticate before reading protobuf body")
        .unwrap();
    assert_eq!(response.headers()["grpc-status"], "16");
    drop((response, body, sender));
    driver.abort();
    let _ = driver.await;
}
fn config(
    dir: &tempfile::TempDir,
    key: &rcgen::KeyPair,
    listen: u16,
    sink: u16,
) -> std::path::PathBuf {
    std::fs::write(dir.path().join("public.pem"), key.public_key_pem()).unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path,toml::to_string(&serde_json::json!({"auth":{"type":"jwt","public_key":"public.pem"},"sampling":{"source":"jwt"},"destinations":{"source":"config","targets":[{"id":"collector","protocol":"otlp_grpc","endpoint":format!("https://localhost:{sink}"),"auth":{"type":"forward"}}]},"listen":format!("127.0.0.1:{listen}"),"sampler":{"flush_interval":"1ms","not_serving_delay":"200ms","drain_timeout":"2s","tenant_limits":{"trace_idle_timeout":"10ms","decision_timeout":"20ms"}},"server_grace":"20ms"})).unwrap()).unwrap();
    path
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signed_policies_isolate_tenants_and_forward_verified_jwt_over_tls() {
    signed_policies(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signed_policies_isolate_tenants_and_forward_verified_jwt_over_loopback() {
    signed_policies(false).await;
}

async fn signed_policies(use_tls: bool) {
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let sink = Sink::default();
    let listener = otlp::server::bind("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let sink_port = listener.local_addr().unwrap().port();
    let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![cert.cert.der().clone()],
        rustls::pki_types::PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()).into(),
    )
    .unwrap();
    tls.alpn_protocols = vec![b"h2".to_vec()];
    let (_, health) = tonic_health::server::health_reporter();
    let stop = CancellationToken::new();
    let routes = tonic::service::Routes::new(TraceServiceServer::new(sink.clone()))
        .add_service(LogsServiceServer::new(sink.clone()));
    let cancel = stop.clone();
    let grace = Duration::from_millis(10);
    let server = tokio::spawn(async move {
        if use_tls {
            otlp::server::serve_otlp_grpc_tls(
                listener,
                routes,
                health,
                cancel,
                grace,
                Arc::new(tls),
            )
            .await
        } else {
            otlp::server::serve_otlp_grpc(listener, routes, health, cancel, grace).await
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let listen = port();
    let path = config(&dir, &key, listen, sink_port);
    std::fs::write(dir.path().join("cert.pem"), cert.cert.pem()).unwrap();
    let mut settings: serde_json::Value =
        toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    if !use_tls {
        settings["destinations"]["targets"][0]["endpoint"] =
            format!("http://127.0.0.1:{sink_port}").into();
    }
    settings["sampler"]["ingest_queue"] = 8.into();
    settings["sampler"]["max_tenant_ingress_requests_per_second"] = 1024.into();
    settings["sampler"]["max_active_destinations"] = 1.into();
    std::fs::write(&path, toml::to_string(&settings).unwrap()).unwrap();
    let mut child = Process::start(&path, &dir.path().join("cert.pem"));
    child.observes("runtime: ready").await;
    let channel = connect(listen).await;
    let mut health = HealthClient::new(channel.clone());
    assert_eq!(
        health
            .check(HealthCheckRequest::default())
            .await
            .unwrap()
            .into_inner()
            .status,
        1
    );
    unsigned_body_is_rejected_before_decode(listen).await;
    let a = "app_0000000000000000000g";
    let b = "app_00000000000000000010";
    let keep = serde_json::json!({"rules":[{"rate":1.0}]});
    let drop_policy = serde_json::json!({"rules":[{"rate":0.0}]});
    let a1 = jwt(&key, a, 1, keep.clone());
    let a2 = jwt(&key, a, 2, drop_policy.clone());
    let b1 = jwt(&key, b, 1, drop_policy);
    let b2 = jwt(&key, b, 2, keep.clone());
    let mut traces = TraceServiceClient::new(channel.clone());
    let mut logs = LogsServiceClient::new(channel.clone());
    assert_eq!(
        traces
            .export(authorized(trace(9, 9), "invalid-token"))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::Unauthenticated
    );
    traces.export(authorized(trace(1, 1), &a1)).await.unwrap();
    logs.export(authorized(payload(1), &a1)).await.unwrap();
    traces.export(authorized(trace(1, 1), &b1)).await.unwrap();
    logs.export(authorized(payload(1), &b1)).await.unwrap();
    // Let the first tenant revisions decide before installing new policies.
    tokio::time::sleep(Duration::from_millis(60)).await;
    traces.export(authorized(trace(2, 2), &a2)).await.unwrap();
    traces.export(authorized(trace(1, 2), &a2)).await.unwrap();
    traces.export(authorized(trace(3, 3), &a1)).await.unwrap();
    let conflict = jwt(&key, a, 2, keep);
    assert_eq!(
        traces
            .export(authorized(trace(5, 5), &conflict))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );
    traces.export(authorized(trace(4, 4), &b2)).await.unwrap();
    traces.export(authorized(trace(1, 3), &b2)).await.unwrap();
    use base64::Engine;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(b2.split('.').nth(1).unwrap())
        .unwrap();
    let mut claims: serde_json::Value = serde_json::from_slice(&decoded).unwrap();
    claims["iat"] = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        .into();
    let refreshed = jsonwebtoken::encode(
        &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::EdDSA),
        &claims,
        &jsonwebtoken::EncodingKey::from_ed_pem(key.serialize_pem().as_bytes()).unwrap(),
    )
    .unwrap();
    assert_ne!(refreshed, b2);
    assert_eq!(
        traces
            .export(authorized(trace(6, 6), &refreshed))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::PermissionDenied
    );
    let b3 = jwt(&key, b, 3, serde_json::json!({"rules":[{"rate":1.0}]}));
    traces.export(authorized(trace(6, 6), &b3)).await.unwrap();
    logs.export(authorized(payload(4), &b3)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    let a3 = jwt(&key, a, 3, serde_json::json!({"rules":[{"rate":1.0}]}));
    let mut oversized = trace(200, 1);
    let spans = &mut oversized.resource_spans[0].scope_spans[0].spans;
    spans.resize(9, spans[0].clone());
    let refused = traces.export(authorized(oversized, &a3)).await.unwrap_err();
    assert_eq!(refused.code(), tonic::Code::ResourceExhausted);
    assert!(!otlp::export::ExportError::Grpc(refused).is_retryable());
    let mut burst = tokio::task::JoinSet::new();
    for id in 10..26 {
        for token in [&a3, &b3] {
            let mut client = TraceServiceClient::new(channel.clone());
            let mut message = trace(id, 1);
            let spans = &mut message.resource_spans[0].scope_spans[0].spans;
            spans.extend((2..=4).map(|span_id| Span {
                trace_id: vec![id; 16],
                span_id: vec![span_id; 8],
                ..Default::default()
            }));
            let request = authorized(message, token);
            burst.spawn(async move { client.export(request).await.unwrap() });
        }
    }
    while let Some(result) = burst.join_next().await {
        result.unwrap();
    }
    // Continuous credential and policy churn through the same destination slot. Each
    // tenant uses the same trace ID as the other, and refreshes auth between signals.
    let mut stress = Vec::new();
    for wave in 0..64u8 {
        let id = 32 + wave;
        let mut wave_requests = tokio::task::JoinSet::new();
        for tenant in [a, b] {
            let revision = 4 + u64::from(wave);
            let trace_token = jwt(
                &key,
                tenant,
                revision,
                serde_json::json!({"rules":[{"rate":1.0}]}),
            );
            let log_token = &trace_token;
            for span in 1..=3 {
                let mut client = traces.clone();
                let request = authorized(trace(id, span), &trace_token);
                wave_requests.spawn(async move {
                    client.export(request).await.unwrap();
                });
                stress.push((format!("Bearer {trace_token}"), false, id, span));
            }
            let mut client = logs.clone();
            let request = authorized(payload(id), log_token);
            wave_requests.spawn(async move {
                client.export(request).await.unwrap();
            });
            stress.push((format!("Bearer {log_token}"), true, id, 1));
        }
        while let Some(result) = wave_requests.join_next().await {
            result.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    child.signal("-TERM");
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if health
                .check(HealthCheckRequest::default())
                .await
                .unwrap()
                .into_inner()
                .status
                == 2
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("NOT_SERVING before transport shutdown");
    let (status, text) = child.finish().await;
    assert!(status.success(), "{text}");
    assert!(text.contains("shutdown: drained"));
    for secret in [&a1, &a2, &b1, &b2, &conflict, &refreshed] {
        assert!(!text.contains(secret));
    }
    let mut delivered = Vec::new();
    {
        let captured = sink.0.lock().unwrap();
        for batch in captured.iter() {
            assert!(!batch.extra);
            for &(id, span) in &batch.ids {
                delivered.push((batch.token.clone(), batch.payload, id, span));
            }
        }
    }
    delivered.sort();
    let mut expected = vec![
        (format!("Bearer {a1}"), false, 1, 1),
        (format!("Bearer {a1}"), true, 1, 1),
        (format!("Bearer {a1}"), false, 1, 2),
        (format!("Bearer {b2}"), false, 4, 4),
        (format!("Bearer {b3}"), false, 6, 6),
        (format!("Bearer {b2}"), true, 4, 1),
    ];
    for id in 10..26 {
        for token in [&a3, &b3] {
            for span in 1..=4 {
                expected.push((format!("Bearer {token}"), false, id, span));
            }
        }
    }
    expected.extend(stress);
    expected.sort();
    assert!(
        delivered == expected,
        "wrong delivery count or credential: got {}, expected {}",
        delivered.len(),
        expected.len()
    );
    assert!(!text.contains("stats:"));
    stop.cancel();
    server.await.unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn jwt_selects_allowlisted_targets_independently_of_sampling() {
    let dir = tempfile::tempdir().unwrap();
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
    let listen = port();
    let path = config(&dir, &key, listen, port());
    let mut settings: serde_json::Value =
        toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    settings["sampling"] = serde_json::json!({"source":"config","policy":{"rules":[{"rate":0.0}]}});
    settings["destinations"] = serde_json::json!({"source":"jwt","targets":[{
        "id":"collector","protocol":"otlp_grpc","endpoint":"https://otel.example.invalid"
    }]});
    std::fs::write(&path, toml::to_string(&settings).unwrap()).unwrap();
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let ca = dir.path().join("cert.pem");
    std::fs::write(&ca, cert.cert.pem()).unwrap();
    let mut child = Process::start(&path, &ca);
    child.observes("runtime: ready").await;
    let mut client = TraceServiceClient::new(connect(listen).await);
    let signing_key =
        jsonwebtoken::EncodingKey::from_ed_pem(key.serialize_pem().as_bytes()).unwrap();
    let allowed_url =
        serde_json::json!({"protocol":"otlp_grpc","endpoint":"https://otel.example.invalid"});
    for (revision, (targets, valid)) in [
        (serde_json::json!([{"id":"collector"}]), true),
        (serde_json::json!([allowed_url]), true),
        (serde_json::json!([{"id":"collector"}, allowed_url]), false),
        (serde_json::json!([{"protocol":"otlp_grpc","endpoint":"https://other.example.invalid"}]), false),
        (serde_json::json!([{"id":"collector","auth":{"type":"forward"}}]), false),
        (serde_json::json!([]), false),
    ].into_iter().enumerate() {
        let token = jsonwebtoken::encode(
            &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::EdDSA),
            &serde_json::json!({"iss":"telemetry-ingestion", "aud":"telemetry-ingestion",
                "app_id":"app_0000000000000000000g", "env_id":"env_0000000000000000000g",
                "telemetry_policy":{"version":2,"revision":revision,"destinations":targets}}),
            &signing_key,
        ).unwrap();
        let response = client.export(authorized(trace(revision as u8 + 1, 1), &token)).await;
        if valid {
            response.unwrap();
        } else {
            assert_eq!(response.unwrap_err().code(), tonic::Code::Unauthenticated);
        }
    }
    child.signal("-TERM");
    let (status, text) = child.finish().await;
    assert!(status.success(), "{text}");
    assert_eq!(
        text.matches("reason=sampling_policy spans=1 logs=0")
            .count(),
        2,
        "{text}"
    );
    assert!(!text.contains("WARN discard:"), "{text}");
}

#[tokio::test]
async fn multi_tenant_discard_levels_distinguish_sampling_from_delivery_loss() {
    let dir = tempfile::tempdir().unwrap();
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
    let listen = port();
    let collector = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let path = config(&dir, &key, listen, collector.local_addr().unwrap().port());
    let mut cfg: serde_json::Value =
        toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    cfg["destinations"]["targets"][0]["endpoint"] =
        format!("http://{}", collector.local_addr().unwrap()).into();
    let sampled = "DEBUG discard: app_id=app_00000000000000000010 env_id=env_0000000000000000000g reason=sampling_policy spans=1 logs=0";
    for (filter, budget_key, reason, warn, debug) in [
        (
            None,
            "max_tenant_output_bytes",
            "tenant_output_budget",
            true,
            false,
        ),
        (
            Some("error"),
            "max_tenant_output_bytes",
            "tenant_output_budget",
            false,
            false,
        ),
        (
            Some("encore_tail_sampler::discard=debug"),
            "max_tenant_output_bytes",
            "tenant_output_budget",
            true,
            true,
        ),
        (
            None,
            "max_output_bytes",
            "global_output_budget",
            true,
            false,
        ),
    ] {
        let mut cfg = cfg.clone();
        cfg["sampler"][budget_key] = 1.into();
        std::fs::write(&path, toml::to_string(&cfg).unwrap()).unwrap();
        let unexpected = format!(
            "WARN discard: app_id=app_0000000000000000000g env_id=env_0000000000000000000g reason={reason} spans=1 logs=0"
        );
        let mut child = Process::start_with_log_filter(&path, &dir.path().join("cert.pem"), filter);
        child.observes("runtime: ready").await;
        let token = jwt(
            &key,
            "app_0000000000000000000g",
            1,
            serde_json::json!({"rules":[{"rate":1.0}]}),
        );
        let drop_token = jwt(
            &key,
            "app_00000000000000000010",
            1,
            serde_json::json!({"rules":[{"rate":0.0}]}),
        );
        let mut traces = TraceServiceClient::new(connect(listen).await);
        traces
            .export(authorized(trace(1, 1), &token))
            .await
            .unwrap();
        traces
            .export(authorized(trace(2, 1), &drop_token))
            .await
            .unwrap();
        child.signal("-TERM");
        let (status, log) = child.finish().await;
        assert!(status.success(), "{log}");
        let warnings: Vec<_> = log
            .lines()
            .filter(|line| line.starts_with("WARN discard:"))
            .collect();
        let expected = if warn {
            vec![unexpected.as_str()]
        } else {
            vec![]
        };
        assert_eq!(warnings, expected, "{filter:?}: {log}");
        assert_eq!(log.contains(sampled), debug, "{filter:?}: {log}");
        assert!(
            !log.contains("WARN discard: app_id=app_00000000000000000010"),
            "{log}"
        );
        assert!(
            !log.contains("stats:") && !log.contains("drop_reasons:"),
            "{log}"
        );
        assert!(!log.contains(&token));
    }
}

#[test]
fn multi_tenant_concurrency_knobs_validate_offline() {
    let dir = tempfile::tempdir().unwrap();
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
    let path = config(&dir, &key, port(), port());
    let mut cfg: toml::Value = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let sampler = cfg["sampler"].as_table_mut().unwrap();
    sampler.insert("max_inflight_requests".into(), 48.into());
    sampler.insert("max_tenant_inflight_requests".into(), 24.into());
    sampler.insert("fixed_collector_workers".into(), 8.into());
    let check = |cfg: &toml::Value| {
        std::fs::write(&path, toml::to_string(cfg).unwrap()).unwrap();
        Command::new(env!("CARGO_BIN_EXE_encore-tail-sampler"))
            .arg("--config")
            .arg(&path)
            .arg("--check-config")
            .output()
            .unwrap()
    };
    let output = check(&cfg);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    for field in [
        "max_inflight_requests",
        "max_tenant_inflight_requests",
        "fixed_collector_workers",
    ] {
        let mut invalid = cfg.clone();
        invalid["sampler"][field] = 0.into();
        let output = check(&invalid);
        assert_eq!(output.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&output.stderr).contains(field));
    }
}

#[tokio::test]
async fn multi_tenant_help_and_check_config_are_local_and_redacted() {
    let bin = env!("CARGO_BIN_EXE_encore-tail-sampler");
    for flag in ["--help", "--version"] {
        assert!(
            Command::new(bin)
                .arg(flag)
                .output()
                .unwrap()
                .status
                .success()
        );
    }
    let dir = tempfile::tempdir().unwrap();
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let path = config(&dir, &key, occupied.local_addr().unwrap().port(), port());
    let output = Command::new(bin)
        .args(["--config", path.to_str().unwrap(), "--check-config"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let child = Process::start(&path, &dir.path().join("cert.pem"));
    let (status, text) = child.finish().await;
    assert_eq!(status.code(), Some(1));
    assert!(text.contains("bind failed"));
    for (field, value) in [
        ("sampling", serde_json::json!("secret-config-value")),
        (
            "endpoint",
            serde_json::json!("http://user:secret-config-value@localhost"),
        ),
        ("public_key", serde_json::json!("secret-config-value.pem")),
        (
            "sampler",
            serde_json::json!({"allow_host_credentials":true}),
        ),
        (
            "tls",
            serde_json::json!({"cert":"secret-config-value.pem","key":"secret-config-value.key"}),
        ),
        ("debug_drop_logs", serde_json::json!(true)),
        ("listen", serde_json::json!("0.0.0.0:14337")),
    ] {
        let mut value_config: serde_json::Value =
            toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        value_config[field] = value;
        let bad = dir.path().join("bad.toml");
        std::fs::write(&bad, toml::to_string(&value_config).unwrap()).unwrap();
        let output = Command::new(bin)
            .args(["--config", bad.to_str().unwrap(), "--check-config"])
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(2),
            "{field}: {:?}",
            output.stderr
        );
        assert!(!String::from_utf8_lossy(&output.stderr).contains("secret-config-value"));
    }
    let huge = dir.path().join("huge.toml");
    std::fs::write(&huge, vec![b' '; (1 << 20) + 1]).unwrap();
    assert_eq!(
        Command::new(bin)
            .args(["--config", huge.to_str().unwrap(), "--check-config"])
            .output()
            .unwrap()
            .status
            .code(),
        Some(2)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupted_multi_tenant_drain_reports_delivery_deadline_without_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
    let unavailable = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let listen = port();
    let path = config(&dir, &key, listen, unavailable.local_addr().unwrap().port());
    let mut value: serde_json::Value =
        toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    value["destinations"]["targets"][0]["endpoint"] = format!(
        "http://127.0.0.1:{}",
        unavailable.local_addr().unwrap().port()
    )
    .into();
    value["sampler"]["drain_timeout"] = "0s".into();
    value["sampler"]["not_serving_delay"] = "0s".into();
    std::fs::write(&path, toml::to_string(&value).unwrap()).unwrap();
    let mut child = Process::start(&path, &dir.path().join("cert.pem"));
    child.observes("runtime: ready").await;
    let token = jwt(
        &key,
        "app_0000000000000000000g",
        1,
        serde_json::json!({"rules":[{"rate":1.0}]}),
    );
    TraceServiceClient::new(connect(listen).await)
        .export(authorized(trace(1, 1), &token))
        .await
        .unwrap();
    let listener = tokio::net::TcpListener::from_std({
        unavailable.set_nonblocking(true).unwrap();
        unavailable
    })
    .unwrap();
    let (_connection, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
        .await
        .unwrap()
        .unwrap();
    child.signal("-INT");
    let (status, text) = child.finish().await;
    assert_eq!(status.code(), Some(1), "{text}");
    assert!(text.contains("shutdown: deadline exceeded"));
    assert!(text.contains("WARN discard: app_id=app_0000000000000000000g env_id=env_0000000000000000000g reason=export_cancelled spans=1 logs=0"), "{text}");
    assert!(!text.contains(&token));
}

#[tokio::test]
async fn jwt_v2_exports_only_traces_kept_by_the_first_matching_rule() {
    use otlp::common::v1::{AnyValue, InstrumentationScope, KeyValue, any_value::Value};
    use otlp::resource::v1::Resource;
    use otlp::trace::v1::{Status as SpanStatus, span::SpanKind, status::StatusCode};
    use serde_json::json;

    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
    let sink = Sink::default();
    let listener = otlp::server::bind("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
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
    let listen = port();
    let path = config(&dir, &key, listen, addr.port());
    let mut settings: serde_json::Value =
        toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    settings["destinations"]["targets"][0]["endpoint"] = format!("http://{addr}").into();
    std::fs::write(&path, toml::to_string(&settings).unwrap()).unwrap();
    let filter = json!({"and":[
        {"comparison":{"field":"span.kind","op":"eq","value":2}},
        {"comparison":{"field":"scope.name","op":"eq","value":"gateway"}},
        {"comparison":{"field":"resource.attributes.service.name","op":"eq","value":"orders"}},
        {"comparison":{"field":"span.attributes.route","op":"eq","value":"/orders"}}
    ]});
    let keep = json!({"and":[filter,{"or":[
        {"comparison":{"field":"trace.is_error","op":"eq","value":true}},
        {"comparison":{"field":"trace.duration","op":"gte","value":1.118}}
    ]}]});
    let token = jsonwebtoken::encode(
        &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::EdDSA),
        &json!({"iss":"telemetry-ingestion","aud":"telemetry-ingestion",
        "app_id":"app_0000000000000000000g","env_id":"env_0000000000000000000g",
        "telemetry_policy":{"version":2,"revision":1,"sampling":{"rules":[
            {"filter":keep,"rate":1},
            {"filter":filter,"rate":0},
            {"filter":filter,"rate":1},
            {"filter":{"comparison":{"field":"span.kind","op":"eq","value":5}},"rate":0},
            {"filter":{"and":[
                {"comparison":{"field":"span.status.code","op":"ne","value":"ERROR"}},
                {"comparison":{"field":"span.duration","op":"gte","value":1.118}}
            ]},"rate":1},
            {"rate":0.25}
        ]}}}),
        &jsonwebtoken::EncodingKey::from_ed_pem(key.serialize_pem().as_bytes()).unwrap(),
    )
    .unwrap();
    let attr = |key: &str, value: Value| KeyValue {
        key: key.into(),
        value: Some(AnyValue { value: Some(value) }),
    };
    let mut request = ExportTraceServiceRequest::default();
    let mut add = |id,
                   span_id,
                   orders: bool,
                   kind: SpanKind,
                   route: bool,
                   start_ms: u64,
                   end_ms: u64,
                   error: bool| {
        request.resource_spans.push(ResourceSpans {
            resource: orders.then(|| Resource {
                attributes: vec![attr("service.name", Value::StringValue("orders".into()))],
                ..Default::default()
            }),
            scope_spans: vec![ScopeSpans {
                scope: (kind == SpanKind::Server).then(|| InstrumentationScope {
                    name: "gateway".into(),
                    ..Default::default()
                }),
                spans: vec![Span {
                    trace_id: vec![id; 16],
                    span_id: vec![span_id; 8],
                    kind: kind as i32,
                    attributes: route
                        .then(|| attr("route", Value::StringValue("/orders".into())))
                        .into_iter()
                        .collect(),
                    start_time_unix_nano: start_ms * 1_000_000u64,
                    end_time_unix_nano: end_ms * 1_000_000u64,
                    status: error.then(|| SpanStatus {
                        code: StatusCode::Error as i32,
                        ..Default::default()
                    }),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        });
    };
    let (server_kind, internal) = (SpanKind::Server, SpanKind::Internal);
    add(1, 1, true, server_kind, true, 0, 1117, false); // zero wins; no fallthrough
    add(2, 1, false, server_kind, true, 0, 1, false);
    add(2, 2, true, internal, false, 1, 2, false); // the selector cannot match across spans
    add(3, 1, true, server_kind, true, 0, 1, false);
    add(3, 2, false, internal, false, 1, 2, true); // error on another span
    add(4, 1, true, server_kind, true, 10, 20, false);
    add(4, 2, false, internal, false, 1118, 1128, false); // extent exactly 1118ms
    add(5, 1, false, SpanKind::Consumer, false, 0, 1119, true); // no exceptions on this rule
    add(6, 1, false, internal, false, 0, 1, false); // below 0.25 by trace ID
    add(200, 1, false, internal, false, 0, 1119, true); // duration matches, status does not
    add(201, 1, false, internal, false, 0, 1118, false); // span exactly 1118ms
    add(202, 1, false, internal, false, 0, 20, false);
    add(202, 2, false, internal, false, 1108, 1118, false); // only the trace is slow
    add(203, 1, false, internal, false, 0, 1117, false); // just below the span threshold

    let mut child = Process::start(&path, &dir.path().join("unused.pem"));
    child.observes("runtime: ready").await;
    let channel = connect(listen).await;
    TraceServiceClient::new(channel.clone())
        .export(authorized(request, &token))
        .await
        .unwrap();
    let mut logs = LogsServiceClient::new(channel);
    for id in [1, 2, 3, 4, 5, 6, 200, 201, 202, 203] {
        logs.export(authorized(payload(id), &token)).await.unwrap();
    }
    child.signal("-TERM");
    let (status, text) = child.finish().await;
    assert!(status.success(), "{text}");
    let mut delivered = Vec::new();
    for batch in sink.0.lock().unwrap().iter() {
        assert!(batch.token == format!("Bearer {token}"));
        delivered.extend(
            batch
                .ids
                .iter()
                .map(|&(id, span)| (id, batch.payload, span)),
        );
    }
    delivered.sort_unstable();
    assert_eq!(
        delivered,
        [
            (2, false, 1),
            (2, false, 2),
            (2, true, 1),
            (3, false, 1),
            (3, false, 2),
            (3, true, 1),
            (4, false, 1),
            (4, false, 2),
            (4, true, 1),
            (6, false, 1),
            (6, true, 1),
            (201, false, 1),
            (201, true, 1),
        ]
    );
    stop.cancel();
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn unsupported_jwt_policy_does_not_reject_ingest_or_override_supported_revision() {
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
    let sink = Sink::default();
    let listener = otlp::server::bind("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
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
    let listen = port();
    let path = config(&dir, &key, listen, addr.port());
    let mut settings: serde_json::Value =
        toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    settings["destinations"]["targets"][0]["endpoint"] = format!("http://{addr}").into();
    std::fs::write(&path, toml::to_string(&settings).unwrap()).unwrap();

    let app = "app_0000000000000000000g";
    let unknown = jwt_policy(
        &key,
        app,
        serde_json::json!({
            "version":3, "revision":999, "sampling":{"unknown":true},
            "destinations":[{"id":"untrusted"}], "new_field": []
        }),
    );
    let drop = jwt(&key, app, 0, serde_json::json!({"rules":[{"rate":0.0}]}));
    let mut child = Process::start(&path, &dir.path().join("unused.pem"));
    child.observes("runtime: ready").await;
    let mut client = TraceServiceClient::new(connect(listen).await);
    client
        .export(authorized(trace(1, 1), &unknown))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while sink.0.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    client.export(authorized(trace(2, 1), &drop)).await.unwrap();
    client
        .export(authorized(trace(3, 1), &unknown))
        .await
        .unwrap();
    child.signal("-TERM");
    let (status, log) = child.finish().await;
    assert!(status.success(), "{log}");
    let delivered: Vec<_> = sink
        .0
        .lock()
        .unwrap()
        .iter()
        .flat_map(|batch| batch.ids.iter().copied())
        .collect();
    assert_eq!(delivered, [(1, 1)]);
    stop.cancel();
    server.await.unwrap().unwrap();
}

#[tokio::test]
async fn jwt_v2_rate_one_drops_traces_over_the_byte_cap() {
    use prost::Message;

    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
    let sink = Sink::default();
    let listener = otlp::server::bind("127.0.0.1:0".parse().unwrap())
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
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
    let listen = port();
    let path = config(&dir, &key, listen, addr.port());
    let mut settings: serde_json::Value =
        toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    settings["destinations"]["targets"][0]["endpoint"] = format!("http://{addr}").into();
    settings["sampler"]["max_trace_bytes"] = trace(1, 1).encoded_len().into();
    settings["sampler"]["tenant_limits"]["trace_idle_timeout"] = "60s".into();
    settings["sampler"]["tenant_limits"]["decision_timeout"] = "60s".into();
    std::fs::write(&path, toml::to_string(&settings).unwrap()).unwrap();

    let token = jwt(
        &key,
        "app_0000000000000000000g",
        1,
        serde_json::json!({"rules":[{"rate":1.0}]}),
    );
    let mut child = Process::start(&path, &dir.path().join("unused.pem"));
    child.observes("runtime: ready").await;
    let mut client = TraceServiceClient::new(connect(listen).await);
    for (trace_id, span_id) in [(1, 1), (1, 2), (1, 3), (2, 1)] {
        client
            .export(authorized(trace(trace_id, span_id), &token))
            .await
            .unwrap();
    }
    child.signal("-TERM");
    let (status, log) = child.finish().await;
    assert!(status.success(), "{log}");
    let delivered: Vec<_> = sink
        .0
        .lock()
        .unwrap()
        .iter()
        .flat_map(|batch| batch.ids.iter().copied())
        .collect();
    assert_eq!(delivered, [(2, 1)], "only the trace within the byte cap");
    stop.cancel();
    server.await.unwrap().unwrap();
}
