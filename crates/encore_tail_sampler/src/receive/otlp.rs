//! OTLP/gRPC traces and payload events. Authentication supplies a tenant and
//! versioned policy; the registry validates and observes it before queuing.
//! Malformed span ids and non-payload or untraced logs are reported through
//! `partial_success`. Invalid policies and revision conflicts reject the request.
//!
//! A request's items enter the ingest queue all at once or not at all: a
//! request waits up to [`INGEST_WAIT`] for room for all of them, and is
//! refused, retryably, without it.

#[cfg(feature = "binary")]
#[path = "otlp/http.rs"]
mod http_receiver;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use prost::Message;
use tonic::service::Routes;

use super::ingress_rate::IngressRate;

use encore_telemetry::otlp::collector::logs::v1::logs_service_server::{
    LogsService, LogsServiceServer,
};
use encore_telemetry::otlp::collector::logs::v1::{
    ExportLogsPartialSuccess, ExportLogsServiceRequest, ExportLogsServiceResponse,
};
use encore_telemetry::otlp::collector::trace::v1::trace_service_server::{
    TraceService, TraceServiceServer,
};
use encore_telemetry::otlp::collector::trace::v1::{
    ExportTracePartialSuccess, ExportTraceServiceRequest, ExportTraceServiceResponse,
};

use crate::auth::{AdmissionResolver, Rejection};
use crate::item::{Item, items_from_logs_request, items_from_request};
use crate::item::{QueuedItem, TenantHandle};
use crate::metrics::{IngestBatch, IngressRefusal, Loss};
use crate::registry::Registry;
use crate::{ItemTx, Metrics, TenantId, drop_log};

/// How long a request waits for room in the ingest queue for all its items.
pub(crate) const INGEST_WAIT: Duration = Duration::from_secs(1);

/// Why none of a request's items were taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(crate) enum Refused {
    /// The sampler is gone.
    #[error("collector shutting down")]
    Closed,
    /// No room for every item within [`INGEST_WAIT`].
    #[error("ingest queue full")]
    Full,
    #[error("ingest byte budget exhausted")]
    BytesFull,
    #[error("request of {items} items exceeds the ingest queue of {capacity}")]
    TooLarge { items: usize, capacity: usize },
    #[error("request exceeds the ingest byte limit")]
    TooManyBytes,
}

impl Refused {
    fn into_status(self, retry_delay: Duration) -> tonic::Status {
        let msg = self.to_string();
        match self {
            Refused::Closed => tonic::Status::unavailable(msg),
            Refused::Full | Refused::BytesFull => encore_telemetry::otlp::export::retry_status(
                tonic::Code::Unavailable,
                &msg,
                retry_delay,
            ),
            // Without `RetryInfo`, final.
            Refused::TooLarge { .. } | Refused::TooManyBytes => {
                tonic::Status::resource_exhausted(msg)
            }
        }
    }
}

#[derive(Debug, Default)]
struct IngestUsage {
    total: usize,
    tenants: HashMap<crate::TenantId, usize>,
}

#[derive(Debug)]
struct IngestBytes {
    max_total: usize,
    max_tenant: usize,
    usage: Mutex<IngestUsage>,
    metrics: Arc<Metrics>,
}

#[derive(Debug)]
pub(crate) struct IngestCharge {
    budget: Arc<IngestBytes>,
    tenant: crate::TenantId,
    bytes: usize,
    pending: Option<Arc<IngestBatch>>,
}

impl IngestCharge {
    fn leave_queue(&self) {
        self.budget
            .metrics
            .leave_queue(self.pending.as_ref().expect("queued batch"));
    }
}

/// Tracks an item until sampler handoff or discard, including permit sends racing shutdown.
#[derive(Debug)]
pub(crate) struct QueuedCharge(Option<Arc<IngestCharge>>);

impl QueuedCharge {
    pub(crate) fn dequeue(mut self) -> Arc<IngestCharge> {
        let charge = self.0.take().expect("queued charge");
        charge.leave_queue();
        charge
    }
}

impl Drop for QueuedCharge {
    fn drop(&mut self) {
        if let Some(charge) = &self.0 {
            charge.leave_queue();
            charge.budget.metrics.lose(Loss::IngestCancelled, 1);
        }
    }
}

impl IngestBytes {
    fn new(max_total: usize, max_tenant: usize, metrics: Arc<Metrics>) -> Self {
        Self {
            max_total,
            max_tenant,
            usage: Mutex::default(),
            metrics,
        }
    }

    fn reserve(
        self: &Arc<Self>,
        tenant: &crate::TenantId,
        bytes: usize,
    ) -> Result<IngestCharge, Refused> {
        if bytes > self.max_total.min(self.max_tenant) {
            return Err(Refused::TooManyBytes);
        }
        let mut usage = crate::sync::lock(&self.usage);
        let current = usage.tenants.get(tenant).copied().unwrap_or(0);
        if bytes > self.max_total - usage.total || bytes > self.max_tenant - current {
            return Err(Refused::BytesFull);
        }
        usage.total += bytes;
        usage.tenants.insert(tenant.clone(), current + bytes);
        Ok(IngestCharge {
            budget: self.clone(),
            tenant: tenant.clone(),
            bytes,
            pending: None,
        })
    }
}

impl Drop for IngestCharge {
    fn drop(&mut self) {
        let mut usage = crate::sync::lock(&self.budget.usage);
        usage.total -= self.bytes;
        let remaining = usage
            .tenants
            .get_mut(&self.tenant)
            .expect("reserved tenant");
        *remaining -= self.bytes;
        if *remaining == 0 {
            usage.tenants.remove(&self.tenant);
        }
    }
}

/// Logs items left unqueued, including cancellation while waiting for permits.
struct Unqueued<'a> {
    items: Vec<Item>,
    tenant: &'a TenantId,
    reason: &'static str,
}

impl Drop for Unqueued<'_> {
    fn drop(&mut self) {
        if !self.items.is_empty() {
            drop_log::items(self.tenant, self.reason, &self.items);
        }
    }
}

/// Queues all of `items` or none.
async fn forward(
    items: Vec<Item>,
    tenant: TenantHandle,
    tx: &ItemTx,
    budget: &Arc<IngestBytes>,
) -> Result<(), Refused> {
    if items.is_empty() {
        return Ok(());
    }
    let mut unqueued = Unqueued {
        items,
        tenant: &tenant.id,
        reason: "ingest_cancelled",
    };
    let count = unqueued.items.len();
    let reserve = async {
        let capacity = tx.max_capacity();
        if count > capacity {
            return Err(Refused::TooLarge {
                items: count,
                capacity,
            });
        }
        let bytes = unqueued
            .items
            .iter()
            .map(Item::standalone_export_bytes)
            .fold(0usize, usize::saturating_add);
        let charge = budget.reserve(&tenant.id, bytes)?;
        match tokio::time::timeout(INGEST_WAIT, tx.reserve_many(count)).await {
            Ok(Ok(permits)) => Ok((permits, charge)),
            Ok(Err(_)) => Err(Refused::Closed),
            Err(_) => Err(Refused::Full),
        }
    };
    let (permits, mut charge) = match reserve.await {
        Ok(reserved) => reserved,
        Err(error) => {
            let retryable = |reason: IngressRefusal| {
                budget.metrics.refuse_ingress(reason);
                reason.label()
            };
            unqueued.reason = match error {
                Refused::Closed => retryable(IngressRefusal::QueueClosed),
                Refused::Full => retryable(IngressRefusal::QueueFull),
                Refused::BytesFull => retryable(IngressRefusal::BytesFull),
                Refused::TooLarge { .. } => "ingest_request_items_too_large",
                Refused::TooManyBytes => "ingest_request_bytes_too_large",
            };
            return Err(error);
        }
    };
    budget
        .metrics
        .admit(unqueued.items[0].is_log(), count as u64);
    // All permits are held; no item is visible to the receiver yet.
    charge.pending = Some(budget.metrics.enqueue(count));
    let charge = Arc::new(charge);
    for (permit, item) in permits.zip(std::mem::take(&mut unqueued.items)) {
        let mut queued = QueuedItem::new(tenant.clone(), item);
        queued._ingest_bytes = Some(QueuedCharge(Some(charge.clone())));
        permit.send(queued);
    }
    Ok(())
}

fn response(rejected: u64) -> ExportTraceServiceResponse {
    ExportTraceServiceResponse {
        partial_success: (rejected > 0).then(|| ExportTracePartialSuccess {
            rejected_spans: rejected as i64,
            error_message: "spans with malformed trace or span ids".to_string(),
        }),
    }
}

fn logs_response(rejected: u64) -> ExportLogsServiceResponse {
    ExportLogsServiceResponse {
        partial_success: (rejected > 0).then(|| ExportLogsPartialSuccess {
            rejected_log_records: rejected as i64,
            error_message: "log records other than payload events with a trace id".to_string(),
        }),
    }
}

pub(crate) struct OtlpGrpcService {
    tx: ItemTx,
    ingest_bytes: Arc<IngestBytes>,
    ingest_retry_delay: Duration,
    ingress_rate: IngressRate,
    authenticator: Arc<dyn AdmissionResolver>,
    policies: Arc<Registry>,
}

#[derive(Clone)]
struct VerifiedAdmission(
    crate::Admission,
    Option<tonic::metadata::MetadataValue<tonic::metadata::Ascii>>,
    bool,
);

impl OtlpGrpcService {
    async fn verify(&self, headers: &http::HeaderMap) -> Result<VerifiedAdmission, Rejection> {
        #[cfg(not(feature = "binary"))]
        let resolved = self
            .authenticator
            .resolve(headers)
            .await
            .map(|admission| (admission, None, false));
        #[cfg(feature = "binary")]
        let resolved = self.authenticator.resolve_with_policy(headers).await;
        resolved.map(|(admission, bearer, fallback)| VerifiedAdmission(admission, bearer, fallback))
    }

    async fn admit<T: Message>(
        &self,
        request: &mut tonic::Request<T>,
        decoded_counts: impl FnOnce(&T) -> (u64, u64),
    ) -> Result<TenantHandle, tonic::Status> {
        let VerifiedAdmission(admission, bearer, fallback) = match request.extensions_mut().remove()
        {
            Some(verified) => verified,
            // Direct service calls in unit tests do not go through the router.
            #[cfg(test)]
            None => self.verify(request.metadata().as_ref()).await?,
            #[cfg(not(test))]
            None => return Err(tonic::Status::unauthenticated("missing admission")),
        };
        let reject = |reason, error| {
            if drop_log::enabled() {
                let (spans, logs) = decoded_counts(request.get_ref());
                drop_log::discarded(&admission.tenant, reason, spans, logs);
            }
            Err(error)
        };
        if let Err((reason, error)) = self.ingress_rate.charge(
            &admission.tenant,
            request.get_ref().encoded_len(),
            &self.ingest_bytes.metrics,
        ) {
            return reject(reason, error);
        }
        let entry = match self
            .policies
            .admit_with_bearer(&admission, bearer, fallback)
        {
            Ok(entry) => entry,
            Err(error) => {
                let reason = if matches!(error, Rejection::Unavailable(_)) {
                    let reason = IngressRefusal::PolicyUnavailable;
                    self.ingest_bytes.metrics.refuse_ingress(reason);
                    reason.label()
                } else {
                    "policy_rejected"
                };
                return reject(reason, error.into());
            }
        };
        Ok(TenantHandle {
            id: admission.tenant,
            entry,
        })
    }
}

fn decoded_span_counts(request: &ExportTraceServiceRequest) -> (u64, u64) {
    let spans = request
        .resource_spans
        .iter()
        .flat_map(|resource| &resource.scope_spans)
        .map(|scope| scope.spans.len() as u64)
        .sum();
    (spans, 0)
}

fn decoded_log_counts(request: &ExportLogsServiceRequest) -> (u64, u64) {
    let logs = request
        .resource_logs
        .iter()
        .flat_map(|resource| &resource.scope_logs)
        .map(|scope| scope.log_records.len() as u64)
        .sum();
    (0, logs)
}

#[tonic::async_trait]
impl TraceService for OtlpGrpcService {
    async fn export(
        &self,
        mut request: tonic::Request<ExportTraceServiceRequest>,
    ) -> Result<tonic::Response<ExportTraceServiceResponse>, tonic::Status> {
        let tenant = self.admit(&mut request, decoded_span_counts).await?;
        let (items, rejected) = items_from_request(request.into_inner());
        if rejected != 0 {
            drop_log::discarded(&tenant.id, "malformed_items", rejected, 0);
        }
        forward(items, tenant, &self.tx, &self.ingest_bytes)
            .await
            .map_err(|error| error.into_status(self.ingest_retry_delay))?;
        Ok(tonic::Response::new(response(rejected)))
    }
}

#[tonic::async_trait]
impl LogsService for OtlpGrpcService {
    async fn export(
        &self,
        mut request: tonic::Request<ExportLogsServiceRequest>,
    ) -> Result<tonic::Response<ExportLogsServiceResponse>, tonic::Status> {
        let tenant = self.admit(&mut request, decoded_log_counts).await?;
        let (items, rejected) = items_from_logs_request(request.into_inner());
        if rejected != 0 {
            drop_log::discarded(&tenant.id, "malformed_items", 0, rejected);
        }
        forward(items, tenant, &self.tx, &self.ingest_bytes)
            .await
            .map_err(|error| error.into_status(self.ingest_retry_delay))?;
        Ok(tonic::Response::new(logs_response(rejected)))
    }
}

/// The OTLP gRPC trace and logs services, feeding `tx`, admitting the
/// requests `authenticator` admits, observing their authenticated policies.
pub(crate) fn otlp_routes(
    tx: ItemTx,
    authenticator: Arc<dyn AdmissionResolver>,
    policies: Arc<Registry>,
    config: &crate::SamplerConfig,
    per_tenant_inflight: Option<usize>,
    metrics: Arc<Metrics>,
) -> Routes {
    let service = Arc::new(OtlpGrpcService {
        tx,
        ingest_bytes: Arc::new(IngestBytes::new(
            config.max_ingest_bytes,
            config.max_tenant_ingest_bytes,
            metrics,
        )),
        ingest_retry_delay: config.ingest_retry_delay,
        ingress_rate: IngressRate::new(config),
        authenticator,
        policies,
    });
    let routes = Routes::new(TraceServiceServer::from_arc(service.clone()))
        .add_service(LogsServiceServer::from_arc(service.clone()));
    let budget = Arc::new(tokio::sync::Semaphore::new(config.max_inflight_requests));
    let inflight = Arc::new(super::inflight::Inflight::default());
    let router = routes.into_axum_router();
    #[cfg(feature = "binary")]
    let router = router.merge(http_receiver::routes(service.clone()));
    Routes::from(router.layer(axum::middleware::from_fn(
        move |mut request: axum::extract::Request, next: axum::middleware::Next| {
            let budget = budget.clone();
            let service = service.clone();
            let inflight = inflight.clone();
            async move {
                #[cfg(not(feature = "binary"))]
                let is_http = false;
                #[cfg(feature = "binary")]
                let is_http = matches!(
                    request.uri().path(),
                    http_receiver::TRACE_PATH | http_receiver::LOGS_PATH
                );
                let is_grpc_export = request
                    .uri()
                    .path()
                    .strip_prefix('/')
                    .and_then(|path| path.strip_suffix("/Export"))
                    .is_some_and(|service| super::GRPC_SERVICES.contains(&service));
                let is_export =
                    request.method() == http::Method::POST && (is_http || is_grpc_export);
                let refuse = |reason| {
                    if is_export {
                        service.ingest_bytes.metrics.refuse_ingress(reason);
                    }
                };
                let error_response = |status: tonic::Status| {
                    #[cfg(feature = "binary")]
                    if is_http {
                        return http_receiver::error(status);
                    }
                    status
                        .into_http::<tonic::body::Body>()
                        .map(axum::body::Body::new)
                };
                let saturated = |reason, message| {
                    refuse(reason);
                    error_response(encore_telemetry::otlp::export::retry_status(
                        tonic::Code::ResourceExhausted,
                        message,
                        Duration::from_millis(100),
                    ))
                };
                let Ok(_permit) = budget.try_acquire_owned() else {
                    return saturated(
                        IngressRefusal::GlobalInflight,
                        "telemetry capacity exhausted",
                    );
                };
                let handle = async {
                    match service.verify(request.headers()).await {
                        Err(error) => {
                            if matches!(error, Rejection::Unavailable(_)) {
                                refuse(IngressRefusal::AuthUnavailable);
                            }
                            error_response(error.into())
                        }
                        Ok(admission) => {
                            let _tenant_permit = if let Some(limit) = per_tenant_inflight {
                                let Some(permit) =
                                    inflight.enter(admission.0.tenant.clone(), limit)
                                else {
                                    return saturated(
                                        IngressRefusal::TenantInflight,
                                        "tenant telemetry capacity exhausted",
                                    );
                                };
                                Some(permit)
                            } else {
                                None
                            };
                            request.extensions_mut().insert(admission);
                            next.run(request).await
                        }
                    }
                };
                match tokio::time::timeout(Duration::from_secs(3), handle).await {
                    Ok(response) => response,
                    Err(_) => {
                        refuse(IngressRefusal::Deadline);
                        error_response(tonic::Status::deadline_exceeded(
                            "telemetry request deadline",
                        ))
                    }
                }
            }
        },
    )))
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use encore_telemetry::otlp::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
    use encore_telemetry::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span};

    use super::*;

    struct Refuse(Rejection);

    #[async_trait]
    impl AdmissionResolver for Refuse {
        async fn resolve(&self, _request: &http::HeaderMap) -> Result<crate::Admission, Rejection> {
            Err(self.0.clone())
        }
    }

    fn service(authenticator: Arc<dyn AdmissionResolver>) -> (OtlpGrpcService, crate::ItemRx) {
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let policies = crate::test_support::registry();
        (
            OtlpGrpcService {
                tx,
                ingest_bytes: Arc::new(IngestBytes::new(1 << 20, 1 << 20, Default::default())),
                ingest_retry_delay: crate::SamplerConfig::default().ingest_retry_delay,
                ingress_rate: IngressRate::new(&Default::default()),
                authenticator,
                policies,
            },
            rx,
        )
    }

    fn spans(n: usize) -> tonic::Request<ExportTraceServiceRequest> {
        let span = |i: usize| Span {
            trace_id: vec![1; 16],
            span_id: vec![i as u8 + 1; 8],
            ..Default::default()
        };
        tonic::Request::new(ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans: (0..n).map(span).collect(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
        })
    }

    fn logs(n: usize) -> tonic::Request<ExportLogsServiceRequest> {
        tonic::Request::new(ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                scope_logs: vec![ScopeLogs {
                    log_records: (0..n).map(|_| LogRecord::default()).collect(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
        })
    }

    #[test]
    fn decoded_counts_include_malformed_items_in_all_resources_and_scopes() {
        let mut traces = spans(2).into_inner();
        traces.resource_spans[0].scope_spans.push(ScopeSpans {
            spans: vec![Span::default()],
            ..Default::default()
        });
        traces
            .resource_spans
            .extend(spans(3).into_inner().resource_spans);
        assert_eq!(decoded_span_counts(&traces), (6, 0));

        let mut payloads = logs(2).into_inner();
        payloads.resource_logs[0].scope_logs.push(ScopeLogs {
            log_records: vec![LogRecord::default()],
            ..Default::default()
        });
        payloads
            .resource_logs
            .extend(logs(3).into_inner().resource_logs);
        assert_eq!(decoded_log_counts(&payloads), (0, 6));
    }

    #[tokio::test(start_paused = true)]
    async fn rate_rejection_does_not_queue_the_request() {
        let (mut service, mut rx) = service(Arc::new(crate::test_support::Fixed(
            crate::test_support::admission("default", 0, crate::SamplingPolicy::keep_all()),
        )));
        service.ingress_rate = IngressRate::new(&crate::SamplerConfig {
            max_tenant_ingress_requests_per_second: 1,
            ..Default::default()
        });
        TraceService::export(&service, spans(1)).await.unwrap();
        let error = TraceService::export(&service, spans(2)).await.unwrap_err();
        assert_eq!(error.code(), tonic::Code::ResourceExhausted);
        assert!(encore_telemetry::otlp::export::ExportError::Grpc(error).is_retryable());
        let text = service.ingest_bytes.metrics.prometheus_text();
        assert!(text.contains("retryable_ingress_refused_requests_total{service=\"tail-sampler\",reason=\"ingress_rate_requests\"} 1\n"), "{text}");
        assert!(rx.try_recv().is_ok());
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn malformed_items_are_partial_rejections_not_queue_or_sampling_drops() {
        let (service, mut rx) = service(Arc::new(crate::test_support::Fixed(
            crate::test_support::admission("default", 0, crate::SamplingPolicy::keep_all()),
        )));
        let mut request = spans(2).into_inner();
        request.resource_spans[0].scope_spans[0].spans[0]
            .trace_id
            .clear();
        let valid_span = request.resource_spans[0].scope_spans[0].spans[1].clone();
        let response = TraceService::export(&service, tonic::Request::new(request))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(response.partial_success.unwrap().rejected_spans, 1);
        let payload = LogRecord {
            trace_id: vec![1; 16],
            span_id: vec![1; 8],
            event_name: encore_telemetry::semconv::event::ENCORE_PAYLOAD.into(),
            body: Some(encore_telemetry::otlp::common::v1::AnyValue {
                value: Some(
                    encore_telemetry::otlp::common::v1::any_value::Value::StringValue(
                        "payload".into(),
                    ),
                ),
            }),
            ..Default::default()
        };
        let mut request = logs(4).into_inner();
        let records = &mut request.resource_logs[0].scope_logs[0].log_records;
        records[0] = payload.clone();
        records[1].trace_id = vec![1; 16];
        records[3].event_name = encore_telemetry::semconv::event::ENCORE_PAYLOAD.into();
        let response = LogsService::export(&service, tonic::Request::new(request))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(response.partial_success.unwrap().rejected_log_records, 3);
        let span = rx.try_recv().unwrap();
        assert!(matches!(&span.item, Item::Span(s) if s.span == valid_span));
        let log = rx.try_recv().unwrap();
        assert!(matches!(&log.item, Item::Log(l) if l.record == payload));
        assert!(rx.try_recv().is_err());
        drop((span, log));
        assert_eq!(crate::sync::lock(&service.ingest_bytes.usage).total, 0);
    }

    #[tokio::test]
    async fn registration_preserves_shared_origins_and_byte_charges() {
        use encore_telemetry::otlp::{common::v1::KeyValue, resource::v1::Resource};
        use prost::Message;
        let resource = Resource {
            attributes: vec![KeyValue {
                key: "resource-attribute".repeat(100),
                value: None,
            }],
            ..Default::default()
        };
        let (service, mut rx) = service(Arc::new(crate::test_support::Fixed(
            crate::test_support::admission("default", 0, crate::SamplingPolicy::keep_all()),
        )));
        let mut traces = spans(3).into_inner();
        traces.resource_spans[0].resource = Some(resource.clone());
        TraceService::export(&service, tonic::Request::new(traces))
            .await
            .unwrap();
        let mut payloads = logs(3).into_inner();
        payloads.resource_logs[0].resource = Some(resource.clone());
        for record in &mut payloads.resource_logs[0].scope_logs[0].log_records {
            record.trace_id = vec![1; 16];
            record.event_name = encore_telemetry::semconv::event::ENCORE_PAYLOAD.into();
        }
        LogsService::export(&service, tonic::Request::new(payloads))
            .await
            .unwrap();
        for _ in 0..2 {
            let items: Vec<_> = (0..3).map(|_| rx.try_recv().unwrap()).collect();
            assert!(
                items
                    .iter()
                    .all(|i| Arc::ptr_eq(i.item.origin(), items[0].item.origin())),
                "one registered origin per scope"
            );
            assert!(
                items
                    .iter()
                    .all(|i| Arc::ptr_eq(&i.tenant.entry, &items[0].tenant.entry))
            );
            let encoded: usize = items
                .iter()
                .map(|i| match &i.item {
                    Item::Span(s) => s.span.encoded_len(),
                    Item::Log(l) => l.record.encoded_len(),
                })
                .sum();
            let charged: usize = items.iter().map(|i| i.item.bytes()).sum();
            assert_eq!(charged - encoded, resource.encoded_len().div_ceil(3) * 3);
        }
    }

    #[tokio::test]
    async fn rejections_are_refused_with_their_code() {
        use tonic::Code;
        for (rejection, code) in [
            (
                Rejection::Unauthenticated("x".into()),
                Code::Unauthenticated,
            ),
            (
                Rejection::PermissionDenied("x".into()),
                Code::PermissionDenied,
            ),
            (Rejection::Unavailable("x".into()), Code::Unavailable),
        ] {
            let (service, mut rx) = service(Arc::new(Refuse(rejection)));
            let err = TraceService::export(&service, spans(1)).await.unwrap_err();
            assert_eq!(err.code(), code);
            let err = LogsService::export(&service, logs(1)).await.unwrap_err();
            assert_eq!(err.code(), code);
            drop(service);
            assert!(rx.recv().await.is_none(), "nothing taken");
        }
    }

    #[tokio::test]
    async fn items_pin_the_requests_tenant_registration() {
        let tenant = crate::TenantId::new("env");
        let auth = crate::test_support::Fixed(crate::test_support::admission(
            "env",
            0,
            crate::SamplingPolicy::keep_all(),
        ));
        let (service, mut rx) = service(Arc::new(auth));
        TraceService::export(&service, spans(2)).await.unwrap();
        TraceService::export(&service, spans(1)).await.unwrap();
        drop(service);
        let mut items = Vec::new();
        while let Some(item) = rx.recv().await {
            items.push(item);
        }
        let tenants: Vec<_> = items.iter().map(|i| i.tenant.id.clone()).collect();
        assert_eq!(tenants, [tenant.clone(), tenant.clone(), tenant]);
        let first = &items[0].tenant.entry;
        assert!(
            items.iter().all(|i| Arc::ptr_eq(&i.tenant.entry, first)),
            "looked up once, shared across requests"
        );
    }
}

#[cfg(test)]
mod ingest_tests {
    use std::time::Duration;

    use encore_telemetry::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span};

    use super::*;
    use crate::test_support::Fixed;

    fn spans(n: usize) -> ExportTraceServiceRequest {
        let span = |i: usize| Span {
            trace_id: vec![1; 16],
            span_id: vec![i as u8 + 1; 8],
            ..Default::default()
        };
        ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans: (0..n).map(span).collect(),
                    ..Default::default()
                }],
                ..Default::default()
            }],
        }
    }

    /// A service whose ingest queue holds `capacity` items, `queued` of them
    /// taken.
    async fn queued(capacity: usize, queued: usize) -> (OtlpGrpcService, crate::ItemRx) {
        let (tx, rx) = tokio::sync::mpsc::channel(capacity);
        let policies = crate::test_support::registry();
        let admission =
            crate::test_support::admission("default", 0, crate::SamplingPolicy::keep_all());
        let entry = policies.admit(&admission).unwrap();
        for item in items_from_request(spans(queued)).0 {
            tx.send(crate::test_support::queued(
                entry.clone(),
                admission.tenant.clone(),
                item,
            ))
            .await
            .unwrap();
        }
        let service = OtlpGrpcService {
            tx,
            ingest_bytes: Arc::new(IngestBytes::new(1 << 20, 1 << 20, Default::default())),
            ingest_retry_delay: crate::SamplerConfig::default().ingest_retry_delay,
            ingress_rate: IngressRate::new(&Default::default()),
            authenticator: Arc::new(Fixed(admission.clone())),
            policies,
        };
        (service, rx)
    }

    #[tokio::test(start_paused = true)]
    async fn queue_scrape_tracks_pending_items_and_resets_on_receiver_drop() {
        let (service, mut rx) = queued(16, 0).await;
        let metrics = &service.ingest_bytes.metrics;
        let assert_queue = |items: usize, seconds: f64| {
            let text = metrics.prometheus_text();
            assert!(
                text.contains(&format!(
                    "encore_tail_sampler_ingest_queued_items{{service=\"tail-sampler\"}} {items}\n"
                )),
                "{text}"
            );
            assert!(text.contains(&format!(
                "encore_tail_sampler_ingest_oldest_pending_age_seconds{{service=\"tail-sampler\"}} {seconds}\n"
            )), "{text}");
        };
        assert_queue(0, 0.0);
        TraceService::export(&service, tonic::Request::new(spans(2)))
            .await
            .unwrap();
        tokio::time::advance(Duration::from_millis(1500)).await;
        TraceService::export(&service, tonic::Request::new(spans(1)))
            .await
            .unwrap();
        tokio::time::advance(Duration::from_millis(250)).await;
        assert_queue(3, 1.75);
        drop(rx.try_recv().unwrap());
        assert_queue(2, 1.75);
        drop(rx.try_recv().unwrap());
        assert_queue(1, 0.25);
        drop(rx);
        assert_queue(0, 0.0);
    }

    #[tokio::test(start_paused = true)]
    async fn ingest_bytes_refuse_atomically_and_are_released() {
        let (mut service, mut rx) = queued(16, 0).await;
        let one = items_from_request(spans(1)).0[0].standalone_export_bytes();
        service.ingest_bytes = Arc::new(IngestBytes::new(2 * one, one, Default::default()));
        let request = || tonic::Request::new(spans(1));
        TraceService::export(&service, request()).await.unwrap();
        let error = TraceService::export(&service, request()).await.unwrap_err();
        assert_eq!(error.code(), tonic::Code::Unavailable);
        assert_eq!(rx.len(), 1);
        drop(rx.recv().await.unwrap());
        TraceService::export(&service, request()).await.unwrap();
        let error = TraceService::export(&service, tonic::Request::new(spans(2)))
            .await
            .unwrap_err();
        assert_eq!(error.code(), tonic::Code::ResourceExhausted);
        assert!(!encore_telemetry::otlp::export::ExportError::Grpc(error).is_retryable());
        let text = service.ingest_bytes.metrics.prometheus_text();
        let prefix = "encore_tail_sampler_retryable_ingress_refused_requests_total{";
        let nonzero: Vec<_> = text
            .lines()
            .filter(|line| line.starts_with(prefix) && !line.ends_with(" 0"))
            .collect();
        assert_eq!(
            nonzero,
            [
                "encore_tail_sampler_retryable_ingress_refused_requests_total{service=\"tail-sampler\",reason=\"ingest_bytes_full\"} 1"
            ]
        );
        assert_eq!(rx.len(), 1);
    }

    fn drain(rx: &mut crate::ItemRx) -> usize {
        std::iter::from_fn(|| rx.try_recv().ok()).count()
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_queue_refuses_the_whole_request_retryably() {
        let (mut service, mut rx) = queued(3, 2).await;
        service.ingest_retry_delay = Duration::from_millis(4500);
        let export = TraceService::export(&service, tonic::Request::new(spans(2)));
        let err = tokio::time::timeout(Duration::from_secs(60), export)
            .await
            .expect("refused")
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unavailable);
        assert_eq!(
            encore_telemetry::otlp::export::ExportError::Grpc(err.clone()).retry_after(),
            Some(Duration::from_millis(4500))
        );
        #[cfg(feature = "binary")]
        assert_eq!(http_receiver::error(err).headers()["retry-after"], "5");
        assert_eq!(drain(&mut rx), 2, "none of the request taken");
        assert_eq!(crate::sync::lock(&service.ingest_bytes.usage).total, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_after_the_sampler_is_gone_is_refused() {
        let (service, rx) = queued(3, 0).await;
        drop(rx);
        let err = TraceService::export(&service, tonic::Request::new(spans(1)))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unavailable);
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_waits_for_room_for_all_of_it() {
        let (service, mut rx) = queued(3, 2).await;
        let export = TraceService::export(&service, tonic::Request::new(spans(2)));
        tokio::pin!(export);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), export.as_mut())
                .await
                .is_err(),
            "waiting"
        );
        assert_eq!(drain(&mut rx), 2, "none of the request taken yet");
        export.await.unwrap();
        assert_eq!(drain(&mut rx), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancelled_request_takes_nothing() {
        let (service, mut rx) = queued(3, 2).await;
        let export = TraceService::export(&service, tonic::Request::new(spans(2)));
        let cancelled = tokio::time::timeout(Duration::from_millis(10), export).await;
        assert!(cancelled.is_err());
        assert_eq!(drain(&mut rx), 2, "none of the request taken");
        assert_eq!(crate::sync::lock(&service.ingest_bytes.usage).total, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_request_larger_than_the_queue_is_refused() {
        let (service, mut rx) = queued(2, 0).await;
        let export = TraceService::export(&service, tonic::Request::new(spans(3)));
        let err = tokio::time::timeout(Duration::from_secs(60), export)
            .await
            .expect("refused at once")
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::ResourceExhausted);
        assert!(!encore_telemetry::otlp::export::ExportError::Grpc(err).is_retryable());
        assert_eq!(drain(&mut rx), 0);
    }
}
