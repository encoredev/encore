mod common;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use encore_tail_sampler::otlp::collector::logs::v1::ExportLogsServiceRequest;
use encore_tail_sampler::otlp::collector::logs::v1::logs_service_client::LogsServiceClient;
use encore_tail_sampler::otlp::collector::trace::v1::ExportTraceServiceRequest;
use encore_tail_sampler::otlp::collector::trace::v1::trace_service_client::TraceServiceClient;
use encore_tail_sampler::otlp::common::v1::{AnyValue, any_value};
use encore_tail_sampler::otlp::export::{self, ExportError};
use encore_tail_sampler::otlp::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
use encore_tail_sampler::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span, Status, status};
use encore_tail_sampler::{
    Admission, AdmissionResolver, Comparison, ExportPolicy, Filter, Item, Limits, Operator,
    Rejection, SamplerConfig, SamplingPolicy, SamplingRule, TailSampler, TenantId, TraceId, Value,
};
use prost::Message;

const MS: u64 = 1_000_000;

/// Limits under which traces are decided only when the sampler stops.
fn slow() -> Limits {
    Limits {
        trace_idle_timeout: Duration::from_secs(3600),
        decision_timeout: Duration::from_secs(3600),
        span_limit: 10_000,
        cache_capacity: 10_000,
        max_alloc: 64 << 20,
        decision_cache: 10_000,
        decision_ttl: Duration::from_secs(3600),
    }
}

fn errors() -> SamplingPolicy {
    SamplingPolicy::new(vec![
        SamplingRule::new(
            Some(Filter::Comparison(Comparison::new(
                "trace.is_error",
                Operator::Eq,
                Value::Bool(true),
            ))),
            1.0,
        ),
        SamplingRule::new(None, 0.0),
    ])
    .unwrap()
}
/// Authenticated policies for the test tenants.
#[derive(Default)]
struct Policies(Mutex<HashMap<String, SamplingPolicy>>);
impl Policies {
    fn set(&self, env: &str, policy: SamplingPolicy) {
        self.0.lock().unwrap().insert(env.into(), policy);
    }
}
struct WithPolicies {
    auth: Arc<dyn AdmissionResolver>,
    policies: Arc<Policies>,
}
#[async_trait]
impl AdmissionResolver for WithPolicies {
    async fn resolve(&self, request: &http::HeaderMap) -> Result<Admission, Rejection> {
        let mut admission = self.auth.resolve(request).await?;
        admission.policy.sampling = self
            .policies
            .0
            .lock()
            .unwrap()
            .get(admission.tenant.key())
            .cloned()
            .unwrap_or(SamplingPolicy::keep_all());
        Ok(admission)
    }
}
fn static_errors() -> Arc<Policies> {
    let p = Arc::new(Policies::default());
    for env in ["a", "b"] {
        p.set(env, errors());
    }
    p
}
fn keep_all() -> Arc<Policies> {
    Arc::default()
}

/// Tenants named by the `x-env` header.
struct EnvHeader;

#[async_trait]
impl AdmissionResolver for EnvHeader {
    async fn resolve(&self, request: &http::HeaderMap) -> Result<Admission, Rejection> {
        let env = request
            .get("x-env")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| Rejection::Unauthenticated("no x-env".into()))?;
        match env {
            "forbidden" => Err(Rejection::PermissionDenied("not here".into())),
            "unreachable" => Err(Rejection::Unavailable("platform unreachable".into())),
            env => Ok(Admission {
                tenant: TenantId::new(env),
                policy: ExportPolicy {
                    destinations: vec![common::destination(env)],
                    ..Default::default()
                },
            }),
        }
    }
}

/// A batch's tenant key, its app, and its items.
type Kept = (String, Option<String>, Vec<Item>);

/// Keeps each batch with its tenant's key and app.
#[derive(Default)]
struct Sink {
    batches: Mutex<Vec<Kept>>,
}

impl Sink {
    /// Each batch's tenant, app and trace ids.
    fn batches(&self) -> Vec<(String, Option<String>, Vec<TraceId>)> {
        let batches = self.batches.lock().unwrap();
        batches
            .iter()
            .map(|(tenant, app, items)| {
                let ids = items.iter().filter_map(Item::trace_id).collect();
                (tenant.clone(), app.clone(), ids)
            })
            .collect()
    }

    /// Each batch's tenant and the number of payload events in it.
    fn payloads(&self) -> Vec<(String, usize)> {
        let batches = self.batches.lock().unwrap();
        batches
            .iter()
            .map(|(tenant, _, items)| (tenant.clone(), items.iter().filter(|i| i.is_log()).count()))
            .collect()
    }
}

struct SinkFactory(Arc<Sink>);
impl encore_tail_sampler::DestinationFactory for SinkFactory {
    fn build(
        &self,
        _tenant: &encore_tail_sampler::TenantId,
        config: &encore_runtimecfg::pb::TelemetryDestination,
    ) -> Result<Arc<dyn export::Destination>, Rejection> {
        Ok(Arc::new(TenantSink {
            sink: self.0.clone(),
            tenant: config.rid.clone(),
        }))
    }
}
struct TenantSink {
    sink: Arc<Sink>,
    tenant: String,
}
#[async_trait]
impl export::Destination for TenantSink {
    fn name(&self) -> &str {
        "sink"
    }
    async fn export(&self, batch: &mut export::OtlpBatch) -> Result<(), ExportError> {
        let batch = std::mem::take(batch);
        let (mut items, _) = encore_tail_sampler::otlp::items::items_from_request(batch.traces);
        items.extend(encore_tail_sampler::otlp::items::items_from_logs_request(batch.logs).0);
        self.sink.batches.lock().unwrap().push((
            self.tenant.clone(),
            Some(format!("app-of-{}", self.tenant)),
            items,
        ));
        Ok(())
    }
}

fn span(trace: u8, id: u8, code: status::StatusCode) -> Span {
    Span {
        trace_id: vec![trace; 16],
        span_id: vec![id; 8],
        name: "op".into(),
        start_time_unix_nano: 0,
        end_time_unix_nano: MS,
        status: Some(Status {
            code: code as i32,
            message: String::new(),
        }),
        ..Default::default()
    }
}

fn ok(trace: u8, id: u8) -> Span {
    span(trace, id, status::StatusCode::Ok)
}

fn error(trace: u8, id: u8) -> Span {
    span(trace, id, status::StatusCode::Error)
}

/// `spans` as an export request with `headers`.
fn spans(
    spans: Vec<Span>,
    headers: &[(&'static str, &'static str)],
) -> tonic::Request<ExportTraceServiceRequest> {
    let mut req = tonic::Request::new(ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            scope_spans: vec![ScopeSpans {
                spans,
                ..Default::default()
            }],
            ..Default::default()
        }],
    });
    for (k, v) in headers {
        req.metadata_mut().insert(*k, v.parse().unwrap());
    }
    req
}

/// A payload event in trace `trace`, as an export request with `headers`.
fn payload(
    trace: u8,
    headers: &[(&'static str, &'static str)],
) -> tonic::Request<ExportLogsServiceRequest> {
    let record = LogRecord {
        trace_id: vec![trace; 16],
        span_id: vec![1; 8],
        event_name: encore_telemetry::semconv::event::ENCORE_PAYLOAD.into(),
        body: Some(AnyValue {
            value: Some(any_value::Value::StringValue("payload".into())),
        }),
        ..Default::default()
    };
    let mut req = tonic::Request::new(ExportLogsServiceRequest {
        resource_logs: vec![ResourceLogs {
            scope_logs: vec![ScopeLogs {
                log_records: vec![record],
                ..Default::default()
            }],
            ..Default::default()
        }],
    });
    for (k, v) in headers {
        req.metadata_mut().insert(*k, v.parse().unwrap());
    }
    req
}

async fn sampler(
    authenticator: Arc<dyn AdmissionResolver>,
    policies: Arc<Policies>,
) -> (TailSampler, Arc<Sink>) {
    sampler_config(authenticator, policies, SamplerConfig::default()).await
}
async fn sampler_config(
    authenticator: Arc<dyn AdmissionResolver>,
    policies: Arc<Policies>,
    config: SamplerConfig,
) -> (TailSampler, Arc<Sink>) {
    let sink = Arc::new(Sink::default());
    let sampler = TailSampler::builder(Arc::new(WithPolicies {
        auth: authenticator,
        policies,
    }))
    .config(SamplerConfig {
        not_serving_delay: Duration::ZERO,
        tenant_limits: Limits {
            trace_idle_timeout: slow().trace_idle_timeout,
            decision_timeout: slow().decision_timeout,
            ..config.tenant_limits
        },
        ..config
    })
    .destination_factory(Arc::new(SinkFactory(sink.clone())))
    .spawn()
    .await
    .unwrap();
    (sampler, sink)
}

/// Waits up to 5s for `done`.
async fn eventually(mut done: impl FnMut() -> bool) {
    for _ in 0..500 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("not within 5s");
}

#[tokio::test]
async fn equal_trace_ids_of_two_tenants_never_mix() {
    let (sampler, sink) = sampler(Arc::new(EnvHeader), static_errors()).await;
    let mut traces = TraceServiceClient::connect(sampler.endpoint())
        .await
        .unwrap();
    let mut logs = LogsServiceClient::connect(sampler.endpoint())
        .await
        .unwrap();

    // Trace 1 is ok for `a`, an error for `b`: only `b`'s is kept, with its
    // payload event.
    for env in ["a", "b"] {
        logs.export(payload(1, &[("x-env", env)])).await.unwrap();
    }
    traces
        .export(spans(vec![ok(1, 1)], &[("x-env", "a")]))
        .await
        .unwrap();
    traces
        .export(spans(vec![error(1, 2)], &[("x-env", "b")]))
        .await
        .unwrap();
    drop((traces, logs));
    sampler.stop().await;

    assert_eq!(
        sink.batches(),
        [(
            "b".to_string(),
            Some("app-of-b".to_string()),
            vec![TraceId([1; 16]), TraceId([1; 16])]
        )]
    );
    assert_eq!(sink.payloads(), [("b".to_string(), 1)]);
}

#[tokio::test]
async fn batches_never_mix_tenants() {
    let (sampler, sink) = sampler(Arc::new(EnvHeader), keep_all()).await;
    let mut client = TraceServiceClient::connect(sampler.endpoint())
        .await
        .unwrap();

    for (env, trace) in [("a", 1), ("b", 2), ("a", 3), ("b", 4), ("a", 5)] {
        let req = spans(vec![ok(trace, 1)], &[("x-env", env)]);
        client.export(req).await.unwrap();
    }
    drop(client);
    sampler.stop().await;

    let mut total = 0;
    for (tenant, app, ids) in sink.batches() {
        assert_eq!(app, Some(format!("app-of-{tenant}")));
        let want: &[u8] = if tenant == "a" { &[1, 3, 5] } else { &[2, 4] };
        let traces: Vec<u8> = ids.iter().map(|id| id.0[0]).collect();
        assert!(
            traces.iter().all(|t| want.contains(t)),
            "{tenant} got {traces:?}"
        );
        total += traces.len();
    }
    assert_eq!(total, 5);
}

#[tokio::test]
async fn an_authenticator_refuses_requests() {
    let (sampler, sink) = sampler(Arc::new(EnvHeader), static_errors()).await;
    let mut client = TraceServiceClient::connect(sampler.endpoint())
        .await
        .unwrap();

    let failing = || vec![error(1, 1)];
    let err = client.export(spans(failing(), &[])).await.unwrap_err();
    assert_eq!(err.code(), tonic::Code::Unauthenticated);
    let forbidden = spans(failing(), &[("x-env", "forbidden")]);
    let err = client.export(forbidden).await.unwrap_err();
    assert_eq!(err.code(), tonic::Code::PermissionDenied);
    let unreachable = spans(failing(), &[("x-env", "unreachable")]);
    let err = client.export(unreachable).await.unwrap_err();
    assert_eq!(err.code(), tonic::Code::Unavailable);
    let text = sampler.metrics().prometheus_text();
    assert!(text.contains("retryable_ingress_refused_requests_total{service=\"tail-sampler\",reason=\"auth_unavailable\"} 1\n"), "{text}");
    assert!(
        text.lines()
            .filter(|line| line.starts_with("encore_tail_sampler_unexpected_lost_items_total{"))
            .all(|line| line.ends_with(" 0")),
        "{text}"
    );
    drop(client);
    sampler.stop().await;

    assert!(sink.batches().is_empty());
}

/// Trace ids kept per tenant.
fn kept(sink: &Sink) -> HashMap<String, Vec<u8>> {
    let mut kept: HashMap<String, Vec<u8>> = HashMap::new();
    for (tenant, _, ids) in sink.batches() {
        kept.entry(tenant)
            .or_default()
            .extend(ids.iter().map(|id| id.0[0]));
    }
    for ids in kept.values_mut() {
        ids.sort();
        ids.dedup();
    }
    kept
}

#[tokio::test]
async fn tenants_are_decided_by_their_own_policies() {
    let platform = Arc::new(Policies::default());
    platform.set("errors", errors());
    platform.set("everything", SamplingPolicy::keep_all());
    let (sampler, sink) = sampler(Arc::new(EnvHeader), platform.clone()).await;
    let mut client = TraceServiceClient::connect(sampler.endpoint())
        .await
        .unwrap();

    for env in ["errors", "everything"] {
        let req = spans(vec![ok(1, 1)], &[("x-env", env)]);
        client.export(req).await.unwrap();
        let req = spans(vec![error(2, 1)], &[("x-env", env)]);
        client.export(req).await.unwrap();
    }
    drop(client);
    sampler.stop().await;

    let kept = kept(&sink);
    assert_eq!(kept["errors"], [2]);
    assert_eq!(kept["everything"], [1, 2]);
}

fn span_bytes() -> usize {
    ok(1, 1).encoded_len()
}

#[tokio::test]
async fn over_its_own_cache_capacity_only_the_tenants_oldest_is_decided() {
    let platform = Arc::new(Policies::default());
    platform.set("small", SamplingPolicy::keep_all());
    platform.set("big", SamplingPolicy::keep_all());
    let config = SamplerConfig {
        tenant_limits: Limits {
            cache_capacity: 1,
            ..slow()
        },
        ..Default::default()
    };
    let (sampler, sink) = sampler_config(Arc::new(EnvHeader), platform, config).await;
    let mut client = TraceServiceClient::connect(sampler.endpoint())
        .await
        .unwrap();

    for (env, trace) in [("big", 1), ("small", 1), ("small", 2)] {
        let req = spans(vec![ok(trace, 1)], &[("x-env", env)]);
        client.export(req).await.unwrap();
    }
    eventually(|| !sink.batches().is_empty()).await;
    assert_eq!(kept(&sink), HashMap::from([("small".to_string(), vec![1])]));
    drop(client);
    sampler.stop().await;

    let kept = kept(&sink);
    assert_eq!(kept["small"], [1, 2]);
    assert_eq!(kept["big"], [1]);
}

#[tokio::test]
async fn over_max_buffered_bytes_the_heaviest_tenant_pays() {
    let platform = Arc::new(Policies::default());
    platform.set("heavy", SamplingPolicy::keep_all());
    platform.set("light", SamplingPolicy::keep_all());
    let config = SamplerConfig {
        max_buffered_bytes: span_bytes() * 4,
        ..Default::default()
    };
    let (sampler, sink) = sampler_config(Arc::new(EnvHeader), platform, config).await;
    let mut client = TraceServiceClient::connect(sampler.endpoint())
        .await
        .unwrap();

    // At the cap; then the light tenant's trace goes over it.
    for (env, trace) in [
        ("light", 1),
        ("heavy", 2),
        ("heavy", 3),
        ("heavy", 4),
        ("light", 5),
    ] {
        let req = spans(vec![ok(trace, 1)], &[("x-env", env)]);
        client.export(req).await.unwrap();
    }
    eventually(|| !sink.batches().is_empty()).await;
    assert_eq!(kept(&sink), HashMap::from([("heavy".to_string(), vec![2])]));
    drop(client);
    sampler.stop().await;
}

#[tokio::test]
async fn verified_tenants_deliver_and_unverified_requests_are_refused() {
    let sink = Arc::new(Sink::default());
    let sampler = TailSampler::builder(Arc::new(EnvHeader))
        .destination_factory(Arc::new(SinkFactory(sink.clone())))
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
    let req = |tenant: &str| {
        let mut req = tonic::Request::new(ExportTraceServiceRequest::default());
        req.metadata_mut().insert("x-env", tenant.parse().unwrap());
        req
    };
    client
        .export(spans(vec![ok(1, 1)], &[("x-env", "a")]))
        .await
        .unwrap();
    client
        .export(spans(vec![ok(1, 1)], &[("x-env", "b")]))
        .await
        .unwrap();
    assert_eq!(
        client.export(req("forbidden")).await.unwrap_err().code(),
        tonic::Code::PermissionDenied
    );
    assert_eq!(
        client
            .export(ExportTraceServiceRequest::default())
            .await
            .unwrap_err()
            .code(),
        tonic::Code::Unauthenticated
    );
    drop(client);
    assert!(sampler.stop().await.drained);
    assert_eq!(sink.batches().len(), 2);
}
