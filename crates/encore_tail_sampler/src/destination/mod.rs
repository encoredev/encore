//! Tenant-scoped routes over the shared OTLP exporter; no second retry loop.
use crate::{
    Metrics, TenantId,
    auth::Rejection,
    drop_log,
    item::{Item, export_request, logs_export_request},
    metrics::Loss,
    sync::lock,
};
use async_trait::async_trait;
use encore_runtimecfg::pb::TelemetryDestination;
use encore_telemetry::otlp::export::{
    self, BatchDropReason, Destination, ExportConfig, ExportControl, ExportDrop, ExportError,
    Exporter, OtlpBatch, Signal,
};
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};

#[cfg(feature = "binary")]
mod fixed;

/// Constructs tenant-bound OTLP destinations, without changing admission, batching or retries.
/// Endpoint/credential-source authorization belongs to [`crate::AdmissionResolver`],
/// not this syntax-validated adapter. Never retain incoming request context.
///
/// `build` is synchronous, runs on the requesting task outside registry/route locks,
/// and may run concurrently, including duplicate cache misses for the same tenant/config.
/// Publication deduplicates races; unused clients are destroyed outside locks before
/// releasing their reservations. Clients are reused by tenant + complete protobuf value:
/// a higher policy revision alone does not rebuild an unchanged destination.
///
/// Construction, polling and destructors must be cooperative and nonblocking.
/// Shutdown waits for in-progress builds and client destruction; synchronous code cannot
/// be preempted, even by a drain deadline. Avoid detached tasks retaining credentials.
///
/// `Unavailable` maps to retryable gRPC Unavailable; other build refusals map to
/// PermissionDenied. Adapter messages are discarded in favor of redacted, indexed
/// diagnostics. Export errors are redacted while preserving retry classification/delay.
/// Use safe errors anyway; never format generated protobuf Debug or secret values.
///
/// Returned [`Destination<OtlpBatch>`] implementations follow its mutable-batch contract:
/// on error leave only undelivered work in the batch. Partial retries use that same
/// remaining batch, so remove confirmed signals/items before returning an error.
/// Report permanent losses in the signal-specific fields of [`export::ExportLoss`].
/// Cancellation or lost acknowledgements can still duplicate remote writes.
///
/// Built-in header secret references resolve at construction (also during validation),
/// not per request or revision. Rotate concrete destination values or restart to rebuild;
/// an unchanged destination may retain its old header secret. Workload auth instead
/// refreshes per export attempt. Preflight does not acquire workload credentials.
pub trait DestinationFactory: Send + Sync + 'static {
    /// Builds one client on a tenant/config cache miss; concurrent duplicate builds are possible.
    fn build(
        &self,
        tenant: &TenantId,
        config: &TelemetryDestination,
    ) -> Result<Arc<dyn Destination<OtlpBatch>>, Rejection>;
}
#[derive(Default)]
pub(crate) struct BuiltinFactory;
impl DestinationFactory for BuiltinFactory {
    fn build(
        &self,
        _tenant: &crate::TenantId,
        config: &TelemetryDestination,
    ) -> Result<Arc<dyn Destination<OtlpBatch>>, Rejection> {
        export::direct_destination_from_proto(config, Signal::Traces)
            .map_err(|_| Rejection::PermissionDenied("invalid destination configuration".into()))
    }
}

/// Validates syntax, TLS/auth/header restrictions and mixed-signal HTTP routing.
/// Never formats protobuf values, endpoints, header names, or underlying errors.
pub(crate) fn validate(
    config: &TelemetryDestination,
    allow_host_credentials: bool,
) -> Result<(), Rejection> {
    use encore_runtimecfg::pb::{
        request_auth::Method, secret_data::Source, telemetry_destination::Kind,
    };
    // Check capability before source lookup, including deprecated header maps.
    #[allow(deprecated)]
    let (headers, auth, endpoint, http) = match &config.kind {
        Some(Kind::OtlpGrpc(c)) => (&c.headers, &c.auth, &c.endpoint, false),
        Some(Kind::OtlpHttp(c)) => (&c.headers, &c.auth, &c.endpoint, true),
        None => {
            return Err(Rejection::PermissionDenied(
                "destination kind required".into(),
            ));
        }
    };
    let host_secret = |s: &encore_runtimecfg::pb::SecretData| {
        matches!(s.source, Some(Source::Env(_) | Source::Provider(_)))
    };
    if !allow_host_credentials
        && (headers.values().any(host_secret)
            || auth.as_ref().is_some_and(|a| match &a.method {
                #[allow(deprecated)]
                Some(Method::Header(h)) => {
                    h.value.as_ref().is_some_and(host_secret) || h.headers.values().any(host_secret)
                }
                Some(Method::AwsSigv4(_) | Method::GoogleAccessToken(_)) => true,
                None => false,
            }))
    {
        return Err(Rejection::PermissionDenied(
            "host credentials disabled".into(),
        ));
    }
    let with_scheme = if endpoint.contains("://") {
        endpoint.clone()
    } else {
        format!("https://{endpoint}")
    };
    let url = url::Url::parse(&with_scheme)
        .map_err(|_| Rejection::PermissionDenied("invalid destination endpoint".into()))?;
    if !matches!(url.scheme(), "https" | "http")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(Rejection::PermissionDenied(
            "invalid destination endpoint".into(),
        ));
    }
    if url.scheme() == "http" && (!headers.is_empty() || auth.is_some()) {
        let loopback = with_scheme.parse::<http::Uri>().is_ok_and(|uri| {
            uri.host().is_some_and(|host| {
                host.trim_start_matches('[')
                    .trim_end_matches(']')
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
            })
        });
        if !loopback {
            return Err(Rejection::PermissionDenied(
                "credentials require HTTPS or numeric loopback".into(),
            ));
        }
    }
    if http && !matches!(url.path(), "" | "/") {
        return Err(Rejection::PermissionDenied(
            "mixed trace/payload HTTP destination requires a root endpoint".into(),
        ));
    }
    export::validate_destination_from_proto(config)
        .map_err(|_| Rejection::PermissionDenied("invalid destination configuration".into()))
}

// Validation messages contain static reasons only; never wrap arbitrary adapter errors.
pub(crate) fn indexed_error(index: usize, error: Rejection) -> Rejection {
    match error {
        Rejection::PermissionDenied(reason) => {
            Rejection::PermissionDenied(format!("destination {index}: {reason}"))
        }
        _ => Rejection::Unavailable(format!("destination {index}: validation unavailable")),
    }
}

pub(crate) struct Plan {
    metrics: Arc<Metrics>,
    routes: Vec<Arc<Route>>,
    #[cfg(feature = "binary")]
    fixed: Option<fixed::FixedPlan>,
}
impl std::fmt::Debug for Plan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Plan")
            .field("destinations", &self.routes.len())
            .finish()
    }
}
impl Plan {
    #[cfg(test)]
    pub(crate) fn empty() -> Arc<Self> {
        Arc::new(Self {
            metrics: Default::default(),
            routes: vec![],
            #[cfg(feature = "binary")]
            fixed: None,
        })
    }
    pub(crate) async fn send(&self, items: &[Item], lease: Arc<()>, tenant: &TenantId, wait: bool) {
        #[cfg(feature = "binary")]
        if let Some(fixed) = &self.fixed {
            let mut pending = PendingCopies::new(&self.metrics, tenant, items, 1);
            fixed.output().send(&mut pending, &lease, wait).await;
            return;
        }
        let mut pending = PendingCopies::new(&self.metrics, tenant, items, self.routes.len());
        for route in &self.routes {
            Output {
                exporter: &route.exporter,
                budget: &route.budget,
                tenant_budget: &route.tenant_budget,
                batch_items: route.batch_items,
                #[cfg(feature = "binary")]
                bearer: None,
            }
            .send(&mut pending, &lease, wait)
            .await;
        }
    }
}

/// Copies not yet handed off to an exporter or reported as refused.
struct PendingCopies<'a> {
    metrics: &'a Metrics,
    tenant: &'a TenantId,
    items: &'a [Item],
    remaining: &'a [Item],
    future_copies: usize,
}
impl<'a> PendingCopies<'a> {
    fn new(
        metrics: &'a Metrics,
        tenant: &'a TenantId,
        items: &'a [Item],
        future_copies: usize,
    ) -> Self {
        Self {
            metrics,
            tenant,
            items,
            remaining: &[],
            future_copies,
        }
    }

    fn refuse(&self, reason: Loss, items: &[Item]) {
        self.metrics.lose(reason, items.len() as u64);
        drop_log::items(self.tenant, reason.label(), items);
    }
}
impl Drop for PendingCopies<'_> {
    fn drop(&mut self) {
        self.refuse(Loss::ExportCancelled, self.remaining);
        for _ in 0..self.future_copies {
            self.refuse(Loss::ExportCancelled, self.items);
        }
    }
}

struct Output<'a> {
    exporter: &'a Exporter<Delivery>,
    budget: &'a Arc<Budget>,
    tenant_budget: &'a Arc<Budget>,
    batch_items: usize,
    #[cfg(feature = "binary")]
    bearer: Option<&'a tonic::metadata::MetadataValue<tonic::metadata::Ascii>>,
}
impl Output<'_> {
    async fn send(&self, pending: &mut PendingCopies<'_>, lease: &Arc<()>, wait: bool) {
        let tenant = pending.tenant;
        pending.future_copies -= 1;
        pending.remaining = pending.items;
        for (chunk, bytes) in chunks(
            pending.items,
            self.batch_items,
            self.budget,
            self.tenant_budget,
        ) {
            let n = chunk.len();
            let tenant_permits = self.tenant_budget.acquire(n, bytes, wait).await;
            let Some(tenant_permits) = tenant_permits else {
                pending.refuse(Loss::TenantOutputBudget, chunk);
                pending.remaining = &pending.remaining[n..];
                continue;
            };
            let permits = self.budget.acquire(n, bytes, wait).await;
            let Some(permits) = permits else {
                pending.refuse(Loss::GlobalOutputBudget, chunk);
                pending.remaining = &pending.remaining[n..];
                continue;
            };
            let delivery = Delivery {
                tenant: tenant.clone(),
                #[cfg(feature = "binary")]
                bearer: self.bearer.cloned(),
                remaining: OtlpBatch {
                    traces: export_request(chunk),
                    logs: logs_export_request(chunk),
                    ..Default::default()
                },
                holds: vec![Hold {
                    _lease: lease.clone(),
                    _permits: permits,
                    _tenant_permits: tenant_permits,
                    _tenant_budget: self.tenant_budget.clone(),
                }],
            };
            // The exporter owns loss reporting once handed this chunk.
            pending.remaining = &pending.remaining[n..];
            if wait {
                self.exporter.send_wait(delivery).await;
            } else {
                self.exporter.send(delivery);
            }
        }
    }
}

fn chunks<'a>(
    mut items: &'a [Item],
    batch_items: usize,
    budget: &Budget,
    tenant_budget: &Budget,
) -> impl Iterator<Item = (&'a [Item], usize)> + use<'a> {
    let max_items = batch_items
        .min(budget.max_items)
        .min(tenant_budget.max_items);
    let max_bytes = budget.max_bytes.min(tenant_budget.max_bytes);
    std::iter::from_fn(move || {
        if items.is_empty() {
            return None;
        }
        let mut end = 0;
        let mut bytes = 0usize;
        for item in items.iter().take(max_items) {
            let next = bytes.saturating_add(item.standalone_export_bytes());
            if end > 0 && next > max_bytes {
                break;
            }
            bytes = next;
            end += 1;
        }
        let (chunk, rest) = items.split_at(end);
        items = rest;
        Some((chunk, bytes))
    })
}

struct Budget {
    max_items: usize,
    max_bytes: usize,
    items: Arc<Semaphore>,
    bytes: Arc<Semaphore>,
}
impl Budget {
    fn new(items: usize, bytes: usize) -> Arc<Self> {
        Arc::new(Self {
            max_items: items,
            max_bytes: bytes,
            items: Arc::new(Semaphore::new(items)),
            bytes: Arc::new(Semaphore::new(bytes)),
        })
    }
    async fn acquire(
        &self,
        items: usize,
        bytes: usize,
        wait: bool,
    ) -> Option<(OwnedSemaphorePermit, OwnedSemaphorePermit)> {
        if items > self.max_items || bytes > self.max_bytes {
            return None;
        }
        let items = items.try_into().ok()?;
        let bytes = bytes.try_into().ok()?;
        if wait {
            Some((
                self.items.clone().acquire_many_owned(items).await.ok()?,
                self.bytes.clone().acquire_many_owned(bytes).await.ok()?,
            ))
        } else {
            Some((
                self.items.clone().try_acquire_many_owned(items).ok()?,
                self.bytes.clone().try_acquire_many_owned(bytes).ok()?,
            ))
        }
    }
}
struct Hold {
    _lease: Arc<()>,
    _permits: (OwnedSemaphorePermit, OwnedSemaphorePermit),
    _tenant_permits: (OwnedSemaphorePermit, OwnedSemaphorePermit),
    _tenant_budget: Arc<Budget>,
}
/// Only the neutral remaining batch changes across attempts. Holds never reference
/// a route or registry entry, avoiding route→queue→policy→route cycles.
struct Delivery {
    tenant: TenantId,
    #[cfg(feature = "binary")]
    bearer: Option<tonic::metadata::MetadataValue<tonic::metadata::Ascii>>,
    remaining: OtlpBatch,
    holds: Vec<Hold>,
}
impl export::Batch for Delivery {
    fn len(&self) -> usize {
        self.remaining.len()
    }
    fn can_append(&self, other: &Self) -> bool {
        if self.tenant != other.tenant {
            return false;
        }
        #[cfg(feature = "binary")]
        if self.bearer != other.bearer {
            return false;
        }
        true
    }
    fn append(&mut self, mut other: Self) {
        self.remaining.append(other.remaining);
        self.holds.append(&mut other.holds);
    }
}
fn spawn_exporter(
    destination: Arc<dyn Destination<Delivery>>,
    config: ExportConfig,
    metrics: Arc<Metrics>,
) -> Exporter<Delivery> {
    Exporter::spawn_uncounted(destination, config, move |drop| report_drop(&metrics, drop))
}

fn report_drop(metrics: &Metrics, drop: ExportDrop<'_, Delivery>) {
    let (tenant, reason, spans, logs, points) = match drop {
        ExportDrop::Batch { reason, batch } => (
            &batch.tenant,
            match reason {
                BatchDropReason::QueueFull => Loss::ExportQueueFull,
                BatchDropReason::QueueClosed => Loss::ExportQueueClosed,
                BatchDropReason::Failed => Loss::ExportFailed,
                BatchDropReason::Cancelled => Loss::ExportCancelled,
            },
            batch.remaining.spans() as u64,
            batch.remaining.log_records() as u64,
            batch.remaining.data_points() as u64,
        ),
        ExportDrop::Downstream { batch, loss } => {
            metrics.lose(Loss::DownstreamUnrouted, loss.unrouted);
            (
                &batch.tenant,
                Loss::DownstreamRejected,
                loss.spans,
                loss.log_records,
                loss.data_points,
            )
        }
    };
    metrics.lose(reason, spans + logs + points);
    drop_log::discarded(tenant, reason.label(), spans, logs);
}

// A destination can acknowledge one signal and then fail or be cancelled while
// sending the next. Count only the work it removed, less permanent losses. On
// success the destination accepted everything else, even if it left it in place.
struct Attempt<'a> {
    batch: &'a mut OtlpBatch,
    loss: &'a mut export::ExportLoss,
    metrics: &'a Metrics,
    initial: u64,
    succeeded: bool,
}
impl<'a> Attempt<'a> {
    fn new(
        batch: &'a mut OtlpBatch,
        loss: &'a mut export::ExportLoss,
        metrics: &'a Metrics,
    ) -> Self {
        Self {
            initial: export::Batch::len(batch) as u64,
            batch,
            loss,
            metrics,
            succeeded: false,
        }
    }

    fn finish(mut self, result: Result<(), ExportError>) -> Result<(), ExportError> {
        self.succeeded = result.is_ok();
        result.map_err(redacted_error)
    }
}
impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        let remaining = if self.succeeded {
            0
        } else {
            export::Batch::len(self.batch) as u64
        };
        let lost =
            self.loss.spans + self.loss.log_records + self.loss.data_points + self.loss.unrouted;
        self.metrics
            .accept_downstream(self.initial.saturating_sub(remaining).saturating_sub(lost));
    }
}

struct Configured {
    destination: Arc<dyn Destination<OtlpBatch>>,
    metrics: Arc<Metrics>,
    _slot: OwnedSemaphorePermit,
    _tenant_budget: Arc<Budget>,
}
#[async_trait]
impl Destination<Delivery> for Configured {
    fn name(&self) -> &str {
        "tenant-otlp"
    }
    async fn export(&self, batch: &mut Delivery) -> Result<(), ExportError> {
        self.export_with_loss(batch, &mut export::ExportLoss::default())
            .await
    }

    async fn export_with_loss(
        &self,
        batch: &mut Delivery,
        loss: &mut export::ExportLoss,
    ) -> Result<(), ExportError> {
        let attempt = Attempt::new(&mut batch.remaining, loss, &self.metrics);
        let result = self
            .destination
            .export_with_loss(attempt.batch, attempt.loss)
            .await;
        attempt.finish(result)
    }
}
fn redacted_error(error: ExportError) -> ExportError {
    let retry = error.is_retryable();
    let delay = error.retry_after();
    let code = match &error {
        ExportError::Grpc(s) => s.code(),
        _ if retry => tonic::Code::Unavailable,
        _ => tonic::Code::PermissionDenied,
    };
    ExportError::Grpc(match delay {
        Some(delay) => export::retry_status(code, "destination export failed", delay),
        None => tonic::Status::new(code, "destination export failed"),
    })
}
struct Route {
    config: TelemetryDestination,
    tenant_budget: Arc<Budget>,
    exporter: Exporter<Delivery>,
    budget: Arc<Budget>,
    batch_items: usize,
}
// Dropping the last plan closes the sender and starts a tracked drain. Manager
// controls retain cancellation/completion, never the client or a live plan.
struct Cached {
    tenant: TenantId,
    route: Weak<Route>,
}
struct State {
    cache: Vec<Cached>,
    workers: Vec<ExportControl<Delivery>>,
    budgets: Vec<(TenantId, Weak<Budget>)>,
    preparing: usize,
    closed: bool,
    failed: bool,
}
pub(crate) struct Routes {
    state: Mutex<State>,
    factory: Option<Arc<dyn DestinationFactory>>,
    slots: Arc<Semaphore>,
    capacity: usize,
    tenant_items: usize,
    tenant_bytes: usize,
    allow_host_credentials: bool,
    prepared: Notify,
    budget: Arc<Budget>,
    config: ExportConfig,
    pub(crate) metrics: Arc<Metrics>,
    #[cfg(feature = "binary")]
    fixed: Option<fixed::Fixed>,
}
impl Routes {
    pub(crate) fn new(
        factory: Option<Arc<dyn DestinationFactory>>,
        config: &crate::SamplerConfig,
    ) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                cache: vec![],
                workers: vec![],
                budgets: vec![],
                preparing: 0,
                closed: false,
                failed: false,
            }),
            factory,
            slots: Arc::new(Semaphore::new(config.max_active_destinations)),
            capacity: config.max_active_destinations,
            tenant_items: config.max_tenant_output_items,
            tenant_bytes: config.max_tenant_output_bytes,
            allow_host_credentials: config.allow_host_credentials,
            prepared: Notify::new(),
            budget: Budget::new(config.max_output_items, config.max_output_bytes),
            config: config.export(),
            metrics: Default::default(),
            #[cfg(feature = "binary")]
            fixed: None,
        })
    }
    #[cfg(feature = "binary")]
    pub(crate) fn new_fixed(
        endpoint: &str,
        config: &crate::SamplerConfig,
    ) -> Result<Arc<Self>, Rejection> {
        let mut routes = Self::new(None, config);
        let inner = Arc::get_mut(&mut routes).expect("new routes");
        inner.fixed = Some(fixed::Fixed::new(endpoint, config, inner.metrics.clone())?);
        Ok(routes)
    }
    pub(crate) fn validate(&self, config: &TelemetryDestination) -> Result<(), Rejection> {
        validate(config, self.allow_host_credentials)
    }
    #[cfg(test)]
    pub(crate) fn prepare(
        &self,
        tenant: &TenantId,
        configs: &[TelemetryDestination],
    ) -> Result<Arc<Plan>, Rejection> {
        for config in configs {
            self.validate(config)?;
        }
        self.prepare_validated(tenant, configs)
    }
    pub(crate) fn prepare_admission(
        &self,
        tenant: &TenantId,
        configs: &[TelemetryDestination],
        bearer: Option<&tonic::metadata::MetadataValue<tonic::metadata::Ascii>>,
    ) -> Result<Arc<Plan>, Rejection> {
        #[cfg(feature = "binary")]
        if let Some(fixed) = &self.fixed {
            if !configs.is_empty() {
                return Err(Rejection::PermissionDenied(
                    "fixed collector forbids dynamic routes".into(),
                ));
            }
            let bearer = bearer.ok_or_else(|| {
                Rejection::PermissionDenied("fixed collector requires a verified bearer".into())
            })?;
            let mut state = lock(&self.state);
            if state.closed || fixed.controls().any(|control| control.is_failed()) {
                return Err(Rejection::Unavailable("export routes stopped".into()));
            }
            let tenant_budget = self.tenant_budget(&mut state, tenant);
            return Ok(Arc::new(Plan {
                metrics: self.metrics.clone(),
                routes: vec![],
                fixed: Some(fixed.plan(self.budget.clone(), tenant_budget, bearer.clone(), tenant)),
            }));
        }
        if bearer.is_some() {
            return Err(Rejection::PermissionDenied(
                "verified bearer requires a fixed collector".into(),
            ));
        }
        self.prepare_validated(tenant, configs)
    }
    pub(crate) fn prepare_validated(
        &self,
        tenant: &TenantId,
        configs: &[TelemetryDestination],
    ) -> Result<Arc<Plan>, Rejection> {
        let stopped = || Rejection::Unavailable("export routes stopped".into());
        let full = || Rejection::Unavailable("active destination capacity pinned".into());
        let mut routes = Vec::with_capacity(configs.len());
        for (index, config) in configs.iter().enumerate() {
            let (slot, tenant_budget) = {
                let mut state = lock(&self.state);
                state.cache.retain(|c| c.route.strong_count() > 0);
                state.failed |= state.workers.iter().any(ExportControl::is_failed);
                state.workers.retain(|w| !w.is_completed());
                if state.closed || state.failed {
                    return Err(stopped());
                }
                if let Some(route) = Self::cached(&state, tenant, config) {
                    routes.push(route);
                    continue;
                }
                if state.workers.len() + state.preparing >= self.capacity {
                    return Err(full());
                }
                let slot = self.slots.clone().try_acquire_owned().map_err(|_| full())?;
                let budget = self.tenant_budget(&mut state, tenant);
                state.preparing += 1;
                (slot, budget)
            };
            let mut reservation = Preparation {
                routes: self,
                slot: Some(slot),
            };
            // Arbitrary embedder code and client/secret construction hold no global lock.
            let destination = match &self.factory {
                Some(factory) => factory.build(tenant, config),
                None => BuiltinFactory.build(tenant, config),
            }
            .map_err(|e| match e {
                Rejection::Unavailable(_) => {
                    Rejection::Unavailable(format!("destination {index}: preparation unavailable"))
                }
                _ => Rejection::PermissionDenied(format!(
                    "destination {index}: invalid destination configuration"
                )),
            })?;
            let mut destination = Some(destination);
            let route = {
                let mut state = lock(&self.state);
                state.failed |= state.workers.iter().any(ExportControl::is_failed);
                if state.closed || state.failed {
                    return Err(stopped());
                }
                if let Some(route) = Self::cached(&state, tenant, config) {
                    route
                } else {
                    let exporter = spawn_exporter(
                        Arc::new(Configured {
                            destination: destination.take().expect("prepared destination"),
                            metrics: self.metrics.clone(),
                            _slot: reservation.slot.take().expect("reserved slot"),
                            _tenant_budget: tenant_budget.clone(),
                        }),
                        self.config,
                        self.metrics.clone(),
                    );
                    state.workers.push(exporter.control());
                    let route = Arc::new(Route {
                        config: config.clone(),
                        tenant_budget,
                        exporter,
                        budget: self.budget.clone(),
                        batch_items: self.config.batch_items,
                    });
                    state.cache.push(Cached {
                        tenant: tenant.clone(),
                        route: Arc::downgrade(&route),
                    });
                    route
                }
            };
            // Losing clients are destroyed before completing the reservation.
            drop(destination);
            drop(reservation);
            routes.push(route);
        }
        if lock(&self.state).closed {
            return Err(stopped());
        }
        Ok(Arc::new(Plan {
            metrics: self.metrics.clone(),
            routes,
            #[cfg(feature = "binary")]
            fixed: None,
        }))
    }
    fn tenant_budget(&self, state: &mut State, tenant: &TenantId) -> Arc<Budget> {
        state.budgets.retain(|(_, b)| b.strong_count() > 0);
        state
            .budgets
            .iter()
            .find(|(id, _)| id == tenant)
            .and_then(|(_, b)| b.upgrade())
            .unwrap_or_else(|| {
                let budget = Budget::new(self.tenant_items, self.tenant_bytes);
                state
                    .budgets
                    .push((tenant.clone(), Arc::downgrade(&budget)));
                budget
            })
    }
    fn cached(
        state: &State,
        tenant: &TenantId,
        config: &TelemetryDestination,
    ) -> Option<Arc<Route>> {
        state
            .cache
            .iter()
            .filter(|c| &c.tenant == tenant)
            .filter_map(|c| c.route.upgrade())
            .find(|r| r.config == *config)
    }
    async fn preparations_done(&self) {
        loop {
            let notified = self.prepared.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if lock(&self.state).preparing == 0 {
                return;
            }
            notified.await;
        }
    }
    pub(crate) fn has_failed(&self) -> bool {
        #[cfg(feature = "binary")]
        if self
            .fixed
            .as_ref()
            .is_some_and(|fixed| fixed.controls().any(|control| control.is_failed()))
        {
            return true;
        }
        let state = lock(&self.state);
        state.failed || state.workers.iter().any(ExportControl::is_failed)
    }
    pub(crate) async fn failure(&self) {
        loop {
            if self.has_failed() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }
    pub(crate) fn outstanding(&self) -> usize {
        self.budget.max_items - self.budget.items.available_permits()
    }
    pub(crate) async fn finish(&self) {
        {
            let mut state = lock(&self.state);
            state.closed = true;
            state.cache.clear();
        }
        self.preparations_done().await;
        let waits: Vec<_> = {
            let mut state = lock(&self.state);
            state.closed = true;
            for w in &state.workers {
                w.close();
            }
            state
                .workers
                .iter()
                .map(ExportControl::completion)
                .collect()
        };
        #[cfg(feature = "binary")]
        if let Some(fixed) = &self.fixed {
            let controls: Vec<_> = fixed.controls().collect();
            for control in &controls {
                control.close();
            }
            futures_util::future::join_all(controls.iter().map(ExportControl::completion)).await;
        }
        futures_util::future::join_all(waits).await;
    }
    pub(crate) async fn abort_join(&self) {
        self.abort();
        self.preparations_done().await;
        let waits: Vec<_> = {
            let mut state = lock(&self.state);
            state.closed = true;
            for w in &state.workers {
                w.abort();
            }
            state
                .workers
                .iter()
                .map(ExportControl::completion)
                .collect()
        };
        #[cfg(feature = "binary")]
        if let Some(fixed) = &self.fixed {
            futures_util::future::join_all(fixed.controls().map(|control| control.completion()))
                .await;
        }
        futures_util::future::join_all(waits).await;
    }
    pub(crate) fn abort(&self) {
        let mut state = lock(&self.state);
        state.closed = true;
        state.cache.clear();
        for w in &state.workers {
            w.abort();
        }
        #[cfg(feature = "binary")]
        if let Some(fixed) = &self.fixed {
            for control in fixed.controls() {
                control.abort();
            }
        }
    }
}
struct Preparation<'a> {
    routes: &'a Routes,
    slot: Option<OwnedSemaphorePermit>,
}
impl Drop for Preparation<'_> {
    fn drop(&mut self) {
        drop(self.slot.take());
        lock(&self.routes.state).preparing -= 1;
        self.routes.prepared.notify_waiters();
    }
}
impl Drop for Routes {
    fn drop(&mut self) {
        self.abort();
    }
}

#[cfg(test)]
mod tests;
