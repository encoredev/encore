//! An in-process tail sampler behind an OTLP/gRPC receiver,
//! with authenticated policy admissions, destinations, and gRPC
//! health.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use encore_telemetry::otlp::export::ExportConfig;
use tokio_util::sync::CancellationToken;
use tonic::service::Routes;
use tonic_health::ServingStatus;
use tonic_health::server::HealthReporter;

use crate::Limits;
use crate::auth::AdmissionResolver;
use crate::destination::{DestinationFactory, Routes as ExportRoutes};
use crate::receive::{GRPC_SERVICES, ServeError, bind, otlp_routes, serve_otlp_grpc};
use crate::registry::Registry;
use crate::sampler::DEFAULT_LIMITS;
use crate::sampler::{self, SamplingState};

/// How long [`TailSampler::stop`] lets clients finish before cutting them off,
/// ahead of the drain.
pub(crate) const STOP_GRACE: Duration = Duration::from_secs(2);

/// The library's sampler-wide cap on buffered bytes
/// ([`SamplerConfig::max_buffered_bytes`]): one tenant's
/// [`DEFAULT_LIMITS`] `max_alloc`, 256 MiB of encoded items, sized for the
/// same dedicated sampler. A single tenant reaches its own `max_alloc`
/// first; tenants together are held to what one may buffer.
pub(crate) const DEFAULT_MAX_BUFFERED_BYTES: usize = DEFAULT_LIMITS.max_alloc;

/// Operator-owned queues, cadences, buffering limits and revision retention.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "binary", derive(serde::Deserialize))]
#[cfg_attr(feature = "binary", serde(default, deny_unknown_fields))]
pub struct SamplerConfig {
    /// Global receiver → sampler capacity in items (default 32,768). Requests reserve all
    /// valid items or wait at most 1s; oversized requests are refused permanently.
    pub ingest_queue: usize,
    /// Retry hint for transient ingress item or byte saturation (default 3s).
    #[cfg_attr(
        feature = "binary",
        serde(deserialize_with = "crate::duration::deserialize")
    )]
    pub ingest_retry_delay: Duration,
    /// Concurrent OTLP requests across all tenants (default 32).
    pub max_inflight_requests: usize,
    /// Concurrent OTLP requests per verified tenant in multi-tenant mode (default 16).
    pub max_tenant_inflight_requests: usize,
    /// Fixed collector export lanes, also capped by `max_active_destinations` (default 4).
    pub fixed_collector_workers: usize,
    /// Global encoded byte budget for ingest work (default 64 MiB).
    pub max_ingest_bytes: usize,
    /// Per-tenant encoded byte budget for ingest work (default 16 MiB).
    pub max_tenant_ingest_bytes: usize,
    /// Requests per tenant per one-second ingress window (default 128).
    pub max_tenant_ingress_requests_per_second: usize,
    /// Decoded message bytes (protobuf encoded length) per tenant per ingress window (default 32 MiB).
    pub max_tenant_ingress_bytes_per_second: usize,
    /// Queued batches per tenant/destination route (default 64). Item capacity is
    /// `destination_queue * batch_items`; a full queue backpressures sampling.
    pub destination_queue: usize,
    /// Maximum items per export batch (default 512); also controls queue item capacity.
    pub batch_items: usize,
    /// Per-route batch-fill wait from the oldest queued work (default 100ms).
    /// Full batches flush earlier; exports and retries can extend queue residence.
    #[cfg_attr(
        feature = "binary",
        serde(deserialize_with = "crate::duration::deserialize")
    )]
    pub flush_interval: Duration,
    /// Pipeline drain deadline after transport stops (default 10s).
    #[cfg_attr(
        feature = "binary",
        serde(deserialize_with = "crate::duration::deserialize")
    )]
    pub drain_timeout: Duration,
    /// Owned-server NOT_SERVING delay while still receiving (default 5s).
    #[cfg_attr(
        feature = "binary",
        serde(deserialize_with = "crate::duration::deserialize")
    )]
    pub not_serving_delay: Duration,
    /// Global buffered encoded-item byte cap (default 256 MiB), alongside per-tenant
    /// `tenant_limits.max_alloc`. Forces the heaviest tenant’s oldest trace to decide.
    /// Encoded charges include metadata; this is not an RSS limit.
    pub max_buffered_bytes: usize,
    /// Encoded upper bound per undecided trace (default 8 MiB); overflow drops it.
    pub max_trace_bytes: usize,
    /// Per-tenant buffering/decision limits, independent of authenticated policy.
    /// Defaults to [`DEFAULT_LIMITS`]; global caps additionally apply.
    pub tenant_limits: Limits,
    /// Idle retention for unpinned tenant revisions (default 600s). Eviction forgets
    /// revision high-water; processing handles can pin them.
    #[cfg_attr(
        feature = "binary",
        serde(deserialize_with = "crate::duration::deserialize")
    )]
    pub registry_idle: Duration,
    /// Global resident tenant revision capacity (default 10,000); full is retryable.
    pub max_tenants: usize,
    /// Global cached trace-decision capacity (default 1,000,000), alongside
    /// `tenant_limits.decision_cache`. Evicts oldest decisions; not buffered traces.
    pub max_cached_decisions: usize,
    /// Global active/preparing/draining destination-worker capacity (default 1,024).
    /// Slots remain charged through client destruction; pinned capacity is retryable.
    pub max_active_destinations: usize,
    /// Maximum concrete destinations in one admission (default 16). Empty is valid.
    pub max_destinations_per_policy: usize,
    /// Maximum total protobuf-encoded destination bytes per admission (default 64 KiB).
    pub max_destination_config_bytes: usize,
    /// Global queued + active fanout-copy capacity through retries (default 65,536).
    pub max_output_items: usize,
    /// Global charged encoded-item bytes through partial retries (default 256 MiB).
    pub max_output_bytes: usize,
    /// Per-tenant outstanding fanout copies across live/draining revisions (default 8,192).
    /// Effective cap is the smaller of this and `max_output_items`.
    pub max_tenant_output_items: usize,
    /// Per-tenant charged encoded bytes across live/draining revisions (default 32 MiB).
    /// Effective cap is the smaller of this and `max_output_bytes`.
    pub max_tenant_output_bytes: usize,
    /// Permit environment/provider secrets and workload identity (default false).
    /// Resolver must authorize credential sources and ambient process identity.
    /// Header references resolve at validation/construction, workload auth per attempt.
    pub allow_host_credentials: bool,
}

impl SamplerConfig {
    /// Checks operator limits without binding, spawning, or constructing clients.
    /// Errors name fields, never configured values. Zero durations are allowed.
    pub fn validate(&self) -> Result<(), StartError> {
        for (field, n) in [
            ("ingest_queue", self.ingest_queue),
            ("max_inflight_requests", self.max_inflight_requests),
            (
                "max_tenant_inflight_requests",
                self.max_tenant_inflight_requests,
            ),
            ("fixed_collector_workers", self.fixed_collector_workers),
            ("max_ingest_bytes", self.max_ingest_bytes),
            ("max_tenant_ingest_bytes", self.max_tenant_ingest_bytes),
            (
                "max_tenant_ingress_requests_per_second",
                self.max_tenant_ingress_requests_per_second,
            ),
            (
                "max_tenant_ingress_bytes_per_second",
                self.max_tenant_ingress_bytes_per_second,
            ),
            ("destination_queue", self.destination_queue),
            ("batch_items", self.batch_items),
            ("max_tenants", self.max_tenants),
            ("max_active_destinations", self.max_active_destinations),
            ("max_cached_decisions", self.max_cached_decisions),
            (
                "max_destinations_per_policy",
                self.max_destinations_per_policy,
            ),
            (
                "max_destination_config_bytes",
                self.max_destination_config_bytes,
            ),
            ("max_output_items", self.max_output_items),
            ("max_output_bytes", self.max_output_bytes),
            ("max_tenant_output_items", self.max_tenant_output_items),
            ("max_tenant_output_bytes", self.max_tenant_output_bytes),
            ("max_buffered_bytes", self.max_buffered_bytes),
            ("max_trace_bytes", self.max_trace_bytes),
            ("tenant_limits.span_limit", self.tenant_limits.span_limit),
            (
                "tenant_limits.cache_capacity",
                self.tenant_limits.cache_capacity,
            ),
            ("tenant_limits.max_alloc", self.tenant_limits.max_alloc),
            (
                "tenant_limits.decision_cache",
                self.tenant_limits.decision_cache,
            ),
        ] {
            if n == 0 || n > u32::MAX as usize || n > tokio::sync::Semaphore::MAX_PERMITS {
                return Err(StartError::Config {
                    field,
                    reason: "capacity must be positive and fit semaphore limits",
                });
            }
        }
        if self
            .destination_queue
            .checked_mul(self.batch_items)
            .is_none()
        {
            return Err(StartError::Config {
                field: "destination_queue",
                reason: "destination_queue * batch_items overflows",
            });
        }
        Ok(())
    }
    /// How each destination's exporter queues and batches.
    pub(crate) fn export(&self) -> ExportConfig {
        ExportConfig {
            queue_items: self.destination_queue.saturating_mul(self.batch_items),
            batch_items: self.batch_items,
            flush_interval: self.flush_interval,
            ..ExportConfig::default()
        }
    }
}

impl Default for SamplerConfig {
    fn default() -> Self {
        SamplerConfig {
            ingest_queue: 32_768,
            ingest_retry_delay: Duration::from_secs(3),
            max_inflight_requests: 32,
            max_tenant_inflight_requests: 16,
            fixed_collector_workers: 4,
            max_ingest_bytes: 64 << 20,
            max_tenant_ingest_bytes: 16 << 20,
            max_tenant_ingress_requests_per_second: 128,
            max_tenant_ingress_bytes_per_second: 32 << 20,
            destination_queue: 64,
            batch_items: 512,
            flush_interval: Duration::from_millis(100),
            drain_timeout: Duration::from_secs(10),
            not_serving_delay: Duration::from_secs(5),
            max_buffered_bytes: DEFAULT_MAX_BUFFERED_BYTES,
            max_trace_bytes: 8 << 20,
            tenant_limits: DEFAULT_LIMITS,
            registry_idle: Duration::from_secs(600),
            max_tenants: 10_000,
            max_cached_decisions: 1_000_000,
            max_active_destinations: 1_024,
            max_destinations_per_policy: 16,
            max_destination_config_bytes: 64 << 10,
            max_output_items: 65_536,
            max_output_bytes: 256 << 20,
            max_tenant_output_items: 8_192,
            max_tenant_output_bytes: 32 << 20,
            allow_host_credentials: false,
        }
    }
}

/// A running sampler: a [`Pipeline`] behind its own OTLP/gRPC server.
/// Drop cancels workers asynchronously; awaited [`stop`](Self::stop) joins them.
pub struct TailSampler {
    pub addr: SocketAddr,
    /// `None` once it ended.
    server: Option<tokio::task::JoinHandle<Result<(), ServeError>>>,
    server_shutdown: CancellationToken,
    health: HealthReporter,
    pipeline: Pipeline,
    not_serving_delay: Duration,
    /// [`failure`](TailSampler::failure) returned: nothing routes here.
    failed: bool,
}

/// A running tail sampler's sampling state and deliveries, its OTLP services served by
/// an embedder ([`SamplerBuilder::spawn_services`]).
/// Drop cancels workers asynchronously; awaited [`stop`](Self::stop) joins them.
pub struct Pipeline {
    /// `None` once it ended.
    task: Option<tokio::task::JoinHandle<()>>,
    shutdown: CancellationToken,
    drain_timeout: Duration,
    routes: Arc<ExportRoutes>,
}

/// How to start a [`TailSampler`]: its authentication,
/// destinations and tuning.
pub struct SamplerBuilder {
    listen_addr: SocketAddr,
    config: SamplerConfig,
    authenticator: Arc<dyn AdmissionResolver>,
    factory: Option<Arc<dyn DestinationFactory>>,
}

impl SamplerBuilder {
    /// Where the OTLP/gRPC receiver listens. Default: `127.0.0.1:0`.
    pub fn listen(mut self, addr: SocketAddr) -> Self {
        self.listen_addr = addr;
        self
    }

    /// Default: [`SamplerConfig::default`].
    pub fn config(mut self, config: SamplerConfig) -> Self {
        self.config = config;
        self
    }

    /// Overrides construction, not routing, batching, retries, or admission validation.
    pub fn destination_factory(mut self, factory: Arc<dyn DestinationFactory>) -> Self {
        self.factory = Some(factory);
        self
    }

    /// Binds a plaintext HTTP/2 (h2c) receiver and public health, then starts the pipeline.
    /// Default listener: `127.0.0.1:0`. No inbound TLS or authentication is added here;
    /// the resolver supplies admission. Use caller-owned TLS via [`Self::spawn_services`]
    /// or external TLS termination for credential-bearing/network traffic.
    /// Connection bounds and retirement follow
    /// [`serve_otlp_grpc`](encore_telemetry::otlp::server::serve_otlp_grpc); clients
    /// reconnect and health Watch subscribers resubscribe. Shutdown grace takes precedence.
    /// Operator configuration is validated before binding; policies are checked on admission.
    pub async fn spawn(self) -> Result<TailSampler, StartError> {
        self.config.validate()?;
        let listener = bind(self.listen_addr).await?;
        let addr = listener.local_addr()?;
        let not_serving_delay = self.config.not_serving_delay;
        let (pipeline, routes) = self.spawn_services()?;
        let server_shutdown = CancellationToken::new();
        let (health, health_service) = tonic_health::server::health_reporter();
        // `""` starts SERVING.
        for service in GRPC_SERVICES {
            health
                .set_service_status(service, ServingStatus::Serving)
                .await;
        }
        let server = tokio::spawn(serve_otlp_grpc(
            listener,
            routes,
            health_service,
            server_shutdown.clone(),
            STOP_GRACE,
        ));

        Ok(TailSampler {
            addr,
            server: Some(server),
            server_shutdown,
            health,
            pipeline,
            not_serving_delay,
            failed: false,
        })
    }

    /// Starts the pipeline without a server, returning it and its OTLP trace
    /// and logs services for the embedder's own gRPC server
    /// ([`tonic::transport::Server::add_routes`]); [`listen`](Self::listen)
    /// is unused, and no health is served. The embedder owns transport security/TLS
    /// and health supervision. Routes authenticate before decoding and share a
    /// configurable global concurrency limit and a three-second request deadline.
    /// Before [`Pipeline::stop`], terminate
    /// all connections and drop every route clone; stopping the accept loop
    /// alone does not release authenticated credentials.
    pub fn spawn_services(self) -> Result<(Pipeline, Routes), StartError> {
        self.start_pipeline(None, None)
    }

    /// Starts a pipeline exporting only to one operator-configured HTTPS or numeric loopback collector.
    /// Its resolver supplies the verified outbound bearer, not dynamic destinations.
    /// Applies the configured per-tenant concurrency limit.
    #[cfg(feature = "binary")]
    pub fn spawn_multi_tenant_fixed_collector_services(
        self,
        endpoint: &str,
    ) -> Result<(Pipeline, Routes), StartError> {
        let limit = self.config.max_tenant_inflight_requests;
        self.start_pipeline(Some(endpoint), Some(limit))
    }

    /// Starts embedded routes with the configured per-tenant concurrency limit.
    #[cfg(feature = "binary")]
    pub fn spawn_multi_tenant_services(self) -> Result<(Pipeline, Routes), StartError> {
        let limit = self.config.max_tenant_inflight_requests;
        self.start_pipeline(None, Some(limit))
    }

    fn start_pipeline(
        self,
        endpoint: Option<&str>,
        per_tenant: Option<usize>,
    ) -> Result<(Pipeline, Routes), StartError> {
        self.config.validate()?;
        let SamplerBuilder {
            listen_addr: _,
            config,
            authenticator,
            factory,
        } = self;
        let routes = if let Some(endpoint) = endpoint {
            #[cfg(feature = "binary")]
            {
                if factory.is_some() || config.allow_host_credentials {
                    return Err(StartError::Config {
                        field: "fixed collector",
                        reason: "requires explicit verified credentials only",
                    });
                }
                ExportRoutes::new_fixed(endpoint, &config).map_err(|_| StartError::Config {
                    field: "fixed collector",
                    reason: "invalid endpoint or unavailable transport",
                })?
            }
            #[cfg(not(feature = "binary"))]
            {
                let _ = endpoint;
                unreachable!("fixed collector feature is disabled")
            }
        } else {
            ExportRoutes::new(factory, &config)
        };
        let policies = Arc::new(Registry::new(
            config.registry_idle,
            config.max_tenants,
            routes.clone(),
            config.max_destinations_per_policy,
            config.max_destination_config_bytes,
        ));
        let (tx, rx) = tokio::sync::mpsc::channel(config.ingest_queue);
        let shutdown = CancellationToken::new();
        let mut sampler = SamplingState::new(
            config.tenant_limits,
            config.max_buffered_bytes,
            config.max_cached_decisions,
            routes.metrics.clone(),
        );
        sampler.max_trace_bytes = config.max_trace_bytes;
        let task = tokio::spawn(sampler::run(sampler, rx, routes.clone(), shutdown.clone()));
        let pipeline = Pipeline {
            task: Some(task),
            shutdown,
            drain_timeout: config.drain_timeout,
            routes,
        };
        let otlp = otlp_routes(
            tx,
            authenticator,
            policies,
            &config,
            per_tenant,
            pipeline.metrics(),
        );
        Ok((pipeline, otlp))
    }
}

impl TailSampler {
    /// Builds a tail sampler from authenticated tenant-policy admissions.
    pub fn builder(authenticator: Arc<dyn AdmissionResolver>) -> SamplerBuilder {
        SamplerBuilder {
            listen_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            config: SamplerConfig::default(),
            authenticator,
            factory: None,
        }
    }

    /// A handle to this sampler's counters; it does not keep workers alive.
    pub fn metrics(&self) -> Arc<crate::Metrics> {
        self.pipeline.metrics()
    }

    /// The plaintext HTTP/2 (h2c) OTLP/gRPC endpoint.
    pub fn endpoint(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Waits for server, sampling-task or destination-worker failure before
    /// [`stop`](Self::stop). Then
    /// reports NOT_SERVING and returns what failed. This waits while healthy; it is
    /// not a status accessor. Call [`Self::stop`] afterward to join remaining work;
    /// observing failure makes that shutdown report unsuccessful.
    pub async fn failure(&mut self) -> String {
        let (server, pipeline) = (&mut self.server, &mut self.pipeline);
        let why = tokio::select! {
            result = async { server.as_mut().expect("checked").await }, if server.is_some() => {
                *server = None;
                match result {
                    Ok(Ok(())) => "server: stopped".to_string(),
                    Ok(Err(err)) => format!("server: {err}"),
                    Err(err) => format!("server: {err}"),
                }
            }
            why = pipeline.failure() => why,
        };
        self.failed = true;
        self.report(ServingStatus::NotServing).await;
        why
    }

    async fn report(&mut self, status: ServingStatus) {
        for service in std::iter::once("").chain(GRPC_SERVICES) {
            self.health.set_service_status(service, status).await;
        }
    }

    /// Reports NOT_SERVING, keeps receiving for
    /// [`SamplerConfig::not_serving_delay`] unless [`failure`](Self::failure)
    /// returned, stops receiving, then flushes buffered traces to the
    /// destinations.
    ///
    /// Bounded: clients holding connections open past a 2s grace are
    /// cut off, requests still in progress refused, and what is not
    /// delivered within
    /// [`SamplerConfig::drain_timeout`] is abandoned. Worker destruction is
    /// joined; synchronous destination code is not preemptible.
    pub async fn stop(mut self) -> ShutdownReport {
        self.report(ServingStatus::NotServing).await;
        if !self.failed {
            tokio::time::sleep(self.not_serving_delay).await;
        }
        self.server_shutdown.cancel();
        let server_error = if let Some(server) = self.server.as_mut() {
            match server.await {
                Ok(Ok(())) => None,
                Ok(Err(err)) => Some(err.to_string()),
                Err(err) => Some(err.to_string()),
            }
        } else if self.failed {
            Some("server failure observed".into())
        } else {
            None
        };
        self.server.take();
        let mut report = self.pipeline.stop_in_place().await;
        if server_error.is_some() {
            report.drained = false;
            report.failure = server_error;
        }
        report
    }
}

impl Pipeline {
    /// A handle to this pipeline's counters; it does not keep workers alive.
    pub fn metrics(&self) -> Arc<crate::Metrics> {
        self.routes.metrics.clone()
    }

    /// Waits for sampling-task or destination-worker failure before
    /// [`stop`](Self::stop), then returns what failed. Pending while healthy, not
    /// a status accessor. Call [`Self::stop`] afterward to join remaining work;
    /// an observed failure makes its shutdown report unsuccessful.
    pub async fn failure(&mut self) -> String {
        let Some(task) = self.task.as_mut() else {
            return std::future::pending().await;
        };
        let result = tokio::select! {
            result = task => result,
            _ = self.routes.failure() => return "pipeline: destination worker failed".into(),
        };
        self.task = None;
        match result {
            Ok(()) => "pipeline: stopped".to_string(),
            Err(err) => format!("pipeline: {err}"),
        }
    }

    /// Flushes buffered traces to the destinations.
    ///
    /// Bounded: what is not delivered within
    /// [`SamplerConfig::drain_timeout`] is abandoned. Worker destruction is
    /// joined; synchronous destination code is not preemptible.
    pub async fn stop(mut self) -> ShutdownReport {
        self.stop_in_place().await
    }

    async fn stop_in_place(&mut self) -> ShutdownReport {
        self.shutdown.cancel();
        let mut report = ShutdownReport::default();
        if let Some(task) = self.task.as_mut() {
            match tokio::time::timeout(self.drain_timeout, &mut *task).await {
                Ok(Ok(())) => report.drained = true,
                Ok(Err(err)) => report.failure = Some(err.to_string()),
                Err(_) => {
                    report.deadline_exceeded = true;
                    report.outstanding_copy_permits_at_deadline = self.routes.outstanding();
                    task.abort();
                    let _ = task.await;
                }
            }
        } else {
            report.failure = Some("pipeline already ended".into());
        }
        self.task.take();
        self.routes.abort_join().await;
        if self.routes.has_failed() {
            report.drained = false;
            report.failure = Some("destination worker failed".into());
        }
        report
    }
}

impl Drop for TailSampler {
    fn drop(&mut self) {
        self.server_shutdown.cancel();
        if let Some(server) = &self.server {
            server.abort();
        }
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        self.shutdown.cancel();
        self.routes.abort();
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

/// Startup fails before spawning on invalid operator configuration.
#[derive(Debug, thiserror::Error)]
pub enum StartError {
    /// Invalid operator field; both strings are static and credential-free.
    #[error("invalid sampler configuration: {field}: {reason}")]
    Config {
        field: &'static str,
        reason: &'static str,
    },
    #[error(transparent)]
    Server(#[from] ServeError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}
/// Drain outcome. Item permits count fanout copies, conservatively including
/// already-delivered signals of a partially completed batch at the deadline.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ShutdownReport {
    /// Workers completed before the deadline; not a loss-free delivery guarantee.
    pub drained: bool,
    /// The drain deadline fired. Other failures can prevent draining without setting this.
    pub deadline_exceeded: bool,
    /// Observed task/server/worker failure, if any. Call `failure()` to wait for failure,
    /// not to inspect health.
    pub failure: Option<String>,
    /// Gauge of held fanout-copy permits at deadline, not unique input items.
    pub outstanding_copy_permits_at_deadline: usize,
}

#[cfg(test)]
#[path = "runtime_tests.rs"]
mod tests;
