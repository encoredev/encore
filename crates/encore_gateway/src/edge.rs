//! The spans a hop records of each request it takes: a `SERVER` span from
//! its arrival to its response, and a `CLIENT` span for each attempt to send
//! it on, and the head-sampling decision for an external request's trace
//! (telemetry ADRs 0003, 0006). A hop is the gateway an external request
//! enters through, the external listener of the container a call reaches,
//! the egress endpoint for a call within a container, or locally the run
//! proxy.
//!
//! An external request's span, the edge span ([`EdgeTracer::start`]), is
//! recorded under the gateway's resource: `service.name` is the gateway's
//! name, [`EDGE_SERVICE`] when no gateway serves its host. A request with a valid `traceparent` continues the client's
//! trace: its trace id, its span as the edge span's parent, and the sampled
//! flag decided by the serving gateway ([`HeadSampler::client_flags`]),
//! using the endpoint, service or default rule on the trace id
//! hashed with a random key of the gateway process, so a client choosing its
//! trace id cannot choose to be sampled or not. A request without one starts
//! a new trace, decided on its id by the plain rule. `tracestate` passes
//! through unchanged with the client's trace; a new trace drops it, but for
//! the propagation mark (below). It is named `{method} {path}` after the
//! request as it came, with the matched route's template in `http.route`
//! and the gateway's name in `encore.gateway.name` when one serves it.
//!
//! A request a hop hands to a service in its container, other than an
//! external one it took as the entry gateway, has a span of the same shape
//! under that service's resource ([`EdgeTracer::start_call`]): a call
//! between services, a public request another container's gateway sent on,
//! locally every call the run proxy forwards. It is named after the path it
//! addresses within the service, with the `http.route` and
//! `encore.endpoint.name` of the endpoint it matches among those the service
//! declares ([`EndpointRoutes`]), exposed or not: for a passthrough, the
//! template it matches (`/{*rest}` for one at `/`); the service prefix the
//! run proxy routes by is not its route. It continues the caller's trace
//! with the caller's sampled flag, and starts a new trace, decided by the
//! plain rule, when the caller sent none. A request from outside the app
//! that the hop hands a service itself — locally, one the run proxy's app
//! port takes — has the same span, its sampled flag decided as the edge
//! span's is ([`EdgeTracer::start_entry`]). A verified platform request forces
//! sampling only with `x-encore-force-trace-sample: true`, overriding even an
//! unsampled parent. Otherwise it inherits valid parent flags or uses local
//! endpoint/service rules ([`EdgeTracer::start_platform`]). Cron headers do not
//! affect sampling. Platform endpoint identity comes from the locally matched
//! route, not unsigned callee metadata. Trace, cron and force headers are
//! unsigned, trusted only after platform verification.
//! A call refused before its caller is known (its credentials, or the service
//! it names) uses the default sampling rule and the fixed gateway resource
//! ([`EdgeTracer::start_refused`]).
//!
//! The instrumentation scope (`encore-gateway`) says a hop recorded the
//! span. Each resource has its own pipeline, all exporting through one
//! exporter.
//!
//! Health checks and the CORS preflights the gateway allows are not recorded.
//! A request the gateway rejects, or fails to forward, has `error.type`; the
//! span's status is an error only for a 5xx.
//!
//! Each attempt to send a request on has a `CLIENT` span under the request's
//! span, in its pipeline and scope ([`EdgeSpan::start_upstream`]): the
//! standard HTTP client span, named `{method} {service}` after the service
//! it is sent to (`{method}` when unknown), with that service's
//! `encore.endpoint.name` when it is in the hop's container, the upstream's
//! URL in `url.full` (signature query parameters redacted) and
//! `server.address`/`server.port`, and `http.request.resend_count` on a
//! retry. It starts once the upstream is known, before connecting, and ends
//! with the upstream's response or the attempt's failure, which `error.type`
//! names; a 4xx or 5xx is an error. A request the gateway answers itself has
//! none. The upstream is sent the open attempt's context as `traceparent`;
//! an unsampled trace propagates valid ids with flag `00` and records
//! nothing.
//!
//! A sampled span records what its [`Capture`] says, only where the target's
//! rules are known: the request's and the response's headers as
//! `http.request.header.<name>` and `http.response.header.<name>`,
//! credentials and the configured headers [`REDACTED`] but in local runs —
//! the daemon's hops, and gateway programs whose runtime config says to
//! record them — where the dashboard replays requests from them
//! ([`Credentials`]), and its bodies as payload events in the span's context
//! (telemetry ADRs 0005, 0009), when its pipeline exports them, for a request
//! matching a known endpoint, by the redaction rules the route of it its
//! service declares lists ([`EndpointCapture`]): one for each body that has
//! bytes, as bytes or, when UTF-8, text; as sent, up to [`MAX_PAYLOAD_SIZE`],
//! where nothing is sensitive, and otherwise with the endpoint's Sensitive
//! Values redacted. A body redaction cannot apply to, or a stream, is
//! withheld: its event carries why (`encore.payload.withheld`) and no content
//! ([`capture`]). A passthrough's bodies, those of an endpoint with no
//! recording, and those of a request matching no known endpoint, are not
//! captured. An upgraded exchange carries frames, not
//! payloads: its bodies are not captured. A request answered here has no
//! bodies to capture. An entry gateway's span of a request for another
//! container records neither: the hop there does.
//!
//! A Sensitive Endpoint's span records no headers and no payload events, its
//! route template standing in for its path in `url.path` and in its `CLIENT`
//! spans' `url.full`, with no query; its method, route, Endpoint Name,
//! status, and timing are recorded as for any. Any other endpoint's
//! parameters holding Sensitive Values, as its route lists them, are
//! recorded redacted whole: a header's value `[REDACTED]`, a cookie's within
//! `cookie` and `set-cookie` too, a path parameter's segment `REDACTED` in
//! `url.path`, the span's name, and `url.full`, and a query parameter's
//! value, its deep-object form's too, `REDACTED` in `url.full`.
//!
//! Every response to a request with a span names the span's trace in
//! [`TRACE_ID_HEADER`], sampled or not, replacing any the upstream sent
//! ([`EdgeSpan::name_trace`]): every hop's span of a request is in one trace.
//!
//! Each request with a span has its duration recorded as
//! `http.server.request.duration`, from the span's start to its end, in the
//! `encore-gateway` instrumentation scope, in the span's context (a sampled
//! span is its exemplar), under the span's resource, with its `http.route`
//! and its `encore.endpoint.name` where it has them. Each resource has its
//! own meter provider, all exporting through one exporter.
//!
//! With the propagation check on (`Telemetry.check_propagation`, ADR 0003),
//! every request a hop hands a service is marked in its `tracestate`
//! ([`EdgeTracer::mark`]), and every call a service makes is judged by that
//! mark ([`EdgeTracer::check_call`]): a call that lost its request's context
//! is reported with a warning, deduplicated, and counted as
//! `encore.propagation.broken` under the callee's resource; a call with a
//! span here has the verdict as `encore.propagation`. With the check off,
//! neither adds anything.

use std::borrow::Cow;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use encore_runtimecfg::pb;
use encore_telemetry::metrics::DURATION_BOUNDARIES;
use encore_telemetry::opentelemetry::logs::AnyValue;
use encore_telemetry::opentelemetry::metrics::{Counter, Histogram, MeterProvider as _};
use encore_telemetry::opentelemetry::trace::{
    Span as _, SpanBuilder, SpanKind, Status, TraceContextExt as _, TraceFlags, Tracer as _,
};
use encore_telemetry::opentelemetry::{
    Context, InstrumentationScope, Key, KeyValue, StringValue, Value,
};
use encore_telemetry::propagation::{self, Reporter, Verdict};
use encore_telemetry::scope::{GATEWAY_LEGACY, RUNTIME};
use encore_telemetry::semconv::value::{encore_env_type, encore_payload_kind, http_request_method};
use encore_telemetry::semconv::{attr, metric};
use encore_telemetry::{
    BatchConfig, Body, ExportConfig, Exporter, HeadSampler, Limits, LogRecord, MeterProvider,
    MetricsConfig, MetricsExporter, OtlpExporter, OtlpMetricsExporter, Pipeline, Resource,
    ResourceConfig, Span, SpanContext, SpanContextExt as _, TraceContext, TraceRoot, Tracer,
};
use http::{HeaderMap, header};
use pingora::http::{RequestHeader, ResponseHeader};
use pingora::{ErrorSource, ErrorType};

use crate::middleware::{AttributeValue, Failure, HookCall, HookOutcome};
use crate::router::{Endpoint, EndpointCapture, EndpointRoutes, RouteMiss};

mod capture;
mod protocol;

use capture::{Exchange, Recorded};
pub const TRACEPARENT: &str = "traceparent";
pub const TRACESTATE: &str = "tracestate";
/// The response header naming the trace a request was recorded in.
pub const TRACE_ID_HEADER: &str = "x-encore-trace-id";

/// Legacy scope name used in older traces.
pub const SCOPE_NAME: &str = GATEWAY_LEGACY;

/// What a `SERVER` span records of its request's exchange, where it is
/// sampled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Capture {
    /// Its headers, and its bodies as payload events: where the target's
    /// rules are known, at the hop handing it to its service, or where the
    /// hop answers it itself, which leaves no bodies.
    Exchange,
    /// Nothing: an entry gateway's request for another container, whose hop
    /// handing it to its service records it.
    Nothing,
    /// A relay that cannot determine the destination's redaction rules.
    Relay,
}

/// The `service.name` of a span no gateway or service claims: the hop's
/// own fallback service name.
pub const EDGE_SERVICE: &str = "encore-gateway";

/// The call metadata header naming the caller, which a broken call's report
/// names.
const CALLER_HEADER: &str = "x-encore-meta-caller";

/// The `error.type` of a request the gateway rejects.
pub mod rejection {
    /// No route on the gateway has the path.
    pub const ROUTE_NOT_FOUND: &str = "route_not_found";
    /// A route has the path, not for the method.
    pub const METHOD_NOT_ALLOWED: &str = "method_not_allowed";
    /// No gateway in the container serves the host.
    pub const HOST_NOT_FOUND: &str = "host_not_found";
    /// A CORS preflight, a WebSocket, or an unsafe request a page of another
    /// origin sent (ADR 0010), from an origin the gateway does not allow.
    pub const CORS_REJECTED: &str = "cors_rejected";
    /// A call claiming to come from another container whose credentials
    /// were refused.
    pub const UNAUTHENTICATED: &str = "unauthenticated";
    /// A request naming its service in an unusable `x-encore-service`.
    pub const INVALID_REQUEST: &str = "invalid_request";
    /// A verified call for a service that runs in another container.
    pub const MISDIRECTED: &str = "misdirected";
    /// A request a Middleware answered itself.
    pub const MIDDLEWARE_REJECTED: &str = "middleware_rejected";
    /// A request refused because a Middleware failing closed failed.
    pub const MIDDLEWARE_FAILED: &str = "middleware_failed";
}

/// The `error.type` of a request `miss` rejects.
pub fn route_miss(miss: RouteMiss) -> &'static str {
    match miss {
        RouteMiss::UnknownPath => rejection::ROUTE_NOT_FOUND,
        RouteMiss::MethodNotAllowed => rejection::METHOD_NOT_ALLOWED,
    }
}

/// How long a stopping gateway may take exporting the spans it holds.
pub const FLUSH_BUDGET: Duration = Duration::from_secs(1);

/// The most bytes of a body its payload event carries.
pub const MAX_PAYLOAD_SIZE: usize = 64 * 1024;

/// What a captured payload is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayloadKind {
    Request,
    Response,
}

impl PayloadKind {
    fn as_str(self) -> &'static str {
        match self {
            PayloadKind::Request => encore_payload_kind::REQUEST,
            PayloadKind::Response => encore_payload_kind::RESPONSE,
        }
    }
}

const REQUEST_HEADER_PREFIX: &str = "http.request.header.";
const RESPONSE_HEADER_PREFIX: &str = "http.response.header.";

/// The value a redacted header is recorded with.
pub use encore_telemetry::redaction::values::{REDACTED, redact_query};
use encore_telemetry::redaction::values::{
    REDACTED_HEADERS, redact_cookies, redact_path_params, redact_query_with,
};

/// How an edge span records the values of credential headers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Credentials {
    /// As [`REDACTED`]: deployed environments.
    #[default]
    Redacted,
    /// As sent, for the local dashboard to replay requests.
    Recorded,
}

/// What a gateway's telemetry pipeline is started with.
#[derive(Debug, Clone)]
pub struct EdgeConfig {
    /// Where edge spans go, each sent all of them; none exports nothing,
    /// though trace context still propagates.
    pub traces: Vec<pb::TracingProvider>,
    /// Where request durations go, each sent all of them; none records
    /// nothing.
    pub metrics: Vec<pb::MetricsProvider>,
    /// The endpoints of the services calls reach, which name their routes.
    pub routes: EndpointRoutes,
    /// Which traces are recorded (head sampling).
    pub head: HeadSampler,
    /// The emitting process's resource.
    pub resource: ResourceConfig,
    /// How credential headers are recorded.
    pub credentials: Credentials,
    /// The headers redacted besides [`REDACTED_HEADERS`].
    pub redacted_headers: Vec<String>,
    /// Whether requests handed to services are marked, and calls checked
    /// for the mark (ADR 0003).
    pub check_propagation: bool,
}

impl EdgeConfig {
    /// The config in a runtime config's `observability`, with the
    /// resource of its environment and deployment. Credentials are redacted
    /// unless it says to record them, as only the daemon's does, for a local
    /// run.
    pub fn from_runtime_config(cfg: &pb::RuntimeConfig) -> Self {
        let deployment = cfg.deployment.clone().unwrap_or_default();
        let environment = cfg.environment.clone().unwrap_or_default();
        let observability = deployment.observability.clone().unwrap_or_default();
        let telemetry = observability.telemetry.clone().unwrap_or_default();
        let record_all = encore_runtimecfg::sampling::Head::RECORD_ALL;
        let head = encore_runtimecfg::sampling::head_for_observability(&observability);
        let head =
            HeadSampler::from_proto(&head, |err| tracing::warn!("ignoring head sampling {err}"))
                .unwrap_or_else(|err| {
                    tracing::error!("ignoring head sampling, recording every trace: {err}");
                    HeadSampler::new(record_all.default_ratio())
                });
        use pb::environment::Type;
        let env_type = match environment.env_type() {
            Type::Unspecified => "",
            Type::Development => encore_env_type::DEVELOPMENT,
            Type::Production => encore_env_type::PRODUCTION,
            Type::Ephemeral => encore_env_type::EPHEMERAL,
            Type::Test => encore_env_type::TEST,
        };
        // A gateway program's gateway is told the routes of the services
        // beside it apart from its code's.
        let colocated = deployment
            .gateway_program
            .iter()
            .flat_map(|p| &p.colocated_services);
        let routes = deployment
            .hosted_services
            .iter()
            .chain(colocated)
            .map(|s| (s.name.as_str(), s.routes.as_slice()));
        EdgeConfig {
            traces: observability.tracing,
            metrics: observability.metrics,
            routes: EndpointRoutes::new(routes),
            head,
            resource: ResourceConfig {
                service_name: String::new(),
                service_version: deployment.revision,
                app_slug: environment.app_slug,
                env_name: environment.env_name,
                env_type: env_type.to_string(),
                deploy_id: deployment.deploy_id,
                instance_id: encore_telemetry::resource::process_instance_id().to_owned(),
                process_mode: None,
            },
            credentials: if telemetry.record_credentials {
                Credentials::Recorded
            } else {
                Credentials::Redacted
            },
            redacted_headers: telemetry.redacted_headers,
            check_propagation: telemetry.check_propagation,
        }
    }

    /// Starts recording, the pipelines' and meter providers' export workers
    /// on `handle`.
    pub fn start(self, handle: &tokio::runtime::Handle) -> EdgeTracer {
        let meters = self.meters(handle);
        let head = self.head;
        let exporter =
            OtlpExporter::from_proto(&self.traces, ExportConfig::default(), handle, |err| {
                tracing::error!("edge spans are not exported to a destination: {err}")
            });
        let tracer = match exporter {
            None => EdgeTracer::new(self.resource, move |_| Pipeline::unexported(head.clone())),
            Some(exporter) => {
                let exporter: Arc<dyn Exporter> = Arc::new(exporter);
                let handle = handle.clone();
                // Under test, what is recorded is read back by the test
                // that caused it.
                let batching = match self.resource.env_type == encore_env_type::TEST {
                    true => BatchConfig::prompt(),
                    false => BatchConfig::default(),
                };
                EdgeTracer::new(self.resource, move |resource| {
                    Pipeline::start(
                        resource,
                        exporter.clone(),
                        &handle,
                        Limits::default(),
                        head.clone(),
                        batching,
                        batching,
                    )
                })
            }
        };
        let tracer = tracer.with_routes(self.routes);
        let tracer = match meters {
            Some(meters) => tracer.with_meters(meters),
            None => tracer,
        };
        tracer
            .with_credentials(self.credentials)
            .with_redacted_headers(self.redacted_headers)
            .with_propagation_check(self.check_propagation)
    }

    /// Starts meter providers exporting to the usable metrics destinations,
    /// given their resource; none without one.
    fn meters(
        &self,
        handle: &tokio::runtime::Handle,
    ) -> Option<impl Fn(Resource) -> MeterProvider + Send + Sync + 'static + use<>> {
        let (metrics, config) = self.metrics_config(|k| std::env::var(k).ok());
        let exporter = OtlpMetricsExporter::from_proto(
            metrics,
            &config,
            ExportConfig::default(),
            handle,
            |err| tracing::error!("request durations are not exported to a destination: {err}"),
        )?;
        let exporter: Arc<dyn MetricsExporter> = Arc::new(exporter);
        let handle = handle.clone();
        Some(move |resource| MeterProvider::start(config, resource, exporter.clone(), &handle))
    }

    /// The metrics destinations and settings, overridden by the
    /// OpenTelemetry metric variables read through `get`.
    fn metrics_config(
        &self,
        get: impl Fn(&str) -> Option<String>,
    ) -> (&[pb::MetricsProvider], MetricsConfig) {
        (&self.metrics, MetricsConfig::default().with_env(get))
    }
}

/// Starts pipelines, given their resource.
type NewPipeline = dyn Fn(Resource) -> Pipeline + Send + Sync;

/// Starts meter providers, given their resource.
type NewMeterProvider = dyn Fn(Resource) -> MeterProvider + Send + Sync;

/// Starts edge spans, each in the pipeline of its gateway's resource,
/// deciding sampling by the pipelines' head sampler. Cheap to clone.
#[derive(Clone)]
pub struct EdgeTracer {
    inner: Arc<TracerInner>,
    credentials: Credentials,
    /// The headers redacted besides [`REDACTED_HEADERS`], lowercase.
    redacted_headers: Arc<[String]>,
    /// When the propagation check is on: what decides when a broken call
    /// is warned about.
    propagation: Option<Arc<Reporter>>,
}

struct TracerInner {
    resource: ResourceConfig,
    new_pipeline: Box<NewPipeline>,
    /// By `service.name`: the names of the gateways a process serves and of
    /// the services it hands requests to, so there are few.
    pipelines: Mutex<HashMap<String, Pipeline>>,
    /// None records no durations.
    meters: Option<Meters>,
    routes: EndpointRoutes,
}

/// Request durations, and calls that lost their request's context, each
/// recorded in the meter provider of its resource.
struct Meters {
    new_provider: Box<NewMeterProvider>,
    providers: Mutex<HashMap<String, MeterProvider>>,
    durations: Mutex<HashMap<(String, &'static str), Histogram<f64>>>,
    /// `encore.propagation.broken`, by `service.name`, the callee's, in the
    /// same meter providers as request durations.
    broken: Mutex<HashMap<String, Counter<u64>>>,
}

impl std::fmt::Debug for EdgeTracer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EdgeTracer")
            .field("resource", &self.inner.resource)
            .field("credentials", &self.credentials)
            .field("redacted_headers", &self.redacted_headers)
            .field("check_propagation", &self.propagation.is_some())
            .finish_non_exhaustive()
    }
}

impl EdgeTracer {
    /// Records into pipelines `new_pipeline` starts, one per resource, each
    /// `resource` but for the service it names.
    pub fn new(
        resource: ResourceConfig,
        new_pipeline: impl Fn(Resource) -> Pipeline + Send + Sync + 'static,
    ) -> Self {
        EdgeTracer {
            inner: Arc::new(TracerInner {
                resource,
                new_pipeline: Box::new(new_pipeline),
                pipelines: Mutex::new(HashMap::new()),
                meters: None,
                routes: EndpointRoutes::default(),
            }),
            credentials: Credentials::Redacted,
            redacted_headers: Arc::from([]),
            propagation: None,
        }
    }

    /// Also records request durations, in meter providers `new_provider`
    /// starts, one per resource. Called before the tracer is cloned.
    pub fn with_meters(
        self,
        new_provider: impl Fn(Resource) -> MeterProvider + Send + Sync + 'static,
    ) -> Self {
        self.with(|inner| {
            inner.meters = Some(Meters {
                new_provider: Box::new(new_provider),
                providers: Mutex::new(HashMap::new()),
                durations: Mutex::new(HashMap::new()),
                broken: Mutex::new(HashMap::new()),
            })
        })
    }

    /// Names the routes and endpoints of requests handed to services by
    /// `routes`. Called before the tracer is cloned.
    pub fn with_routes(self, routes: EndpointRoutes) -> Self {
        self.with(|inner| inner.routes = routes)
    }

    fn with(mut self, f: impl FnOnce(&mut TracerInner)) -> Self {
        let mut inner = Arc::into_inner(self.inner).expect("configured before cloning");
        f(&mut inner);
        self.inner = Arc::new(inner);
        self
    }

    /// Records credential headers per `credentials`; redacted by default.
    pub fn with_credentials(mut self, credentials: Credentials) -> Self {
        self.credentials = credentials;
        self
    }

    /// Redacts `names` too, case-insensitively, when credentials are
    /// [`Credentials::Redacted`].
    pub fn with_redacted_headers(
        mut self,
        names: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> Self {
        self.redacted_headers = names
            .into_iter()
            .map(|n| n.as_ref().to_ascii_lowercase())
            .collect();
        self
    }

    /// Marks requests handed to services, and checks calls for the mark,
    /// when `on`; off by default.
    pub fn with_propagation_check(mut self, on: bool) -> Self {
        self.propagation = on.then(|| Arc::new(Reporter::default()));
        self
    }

    /// Marks `upstream`, a request being handed to a service, as its
    /// request's (ADR 0003): its `tracestate`, as set for the hop, gets
    /// `encore=r`, or `encore=rc` when it carries Request Context, first.
    /// Nothing with the check off.
    pub fn mark(&self, upstream: &mut RequestHeader) -> pingora::Result<()> {
        if self.propagation.is_none() {
            return Ok(());
        }
        let marked = propagation::with_mark(
            tracestate_of(&upstream.headers).as_deref(),
            carries_context(&upstream.headers),
        );
        upstream.insert_header(TRACESTATE, marked)?;
        Ok(())
    }

    /// Judges `req`, a call a service makes, for `path` on the service
    /// `callee`, by the mark of the request it was made for. A call that
    /// lost its request's context is warned about, the first time and at
    /// most every ten minutes after, and counted under `callee`'s resource;
    /// `span`, the call's span here if it has one, gets the verdict. None
    /// with the check off. The call goes on whatever the verdict.
    pub fn check_call(
        &self,
        req: &RequestHeader,
        callee: &str,
        path: &str,
        span: Option<&mut EdgeSpan>,
    ) -> Option<Verdict> {
        let reporter = self.propagation.as_ref()?;
        let traceparent = caller(req).is_some();
        let verdict = propagation::classify(
            traceparent,
            tracestate_of(&req.headers).as_deref(),
            carries_context(&req.headers),
        );
        if let Some(span) = span {
            span.propagation(verdict);
        }
        if !verdict.is_broken() {
            return Some(verdict);
        }
        self.count_broken(verdict, callee);
        let calling = header_str(req, CALLER_HEADER);
        let now = Instant::now();
        if let Some(count) = reporter.note(calling, callee, path, verdict, now) {
            tracing::warn!(
                callee = %callee,
                method = %req.method,
                path = %path,
                verdict = %verdict,
                count,
                caller = calling,
                "{}",
                verdict.explain(),
            );
        }
        Some(verdict)
    }

    /// Counts a call to `callee` that lost its request's context, as
    /// `verdict` says, under `callee`'s resource; nothing without meters.
    fn count_broken(&self, verdict: Verdict, callee: &str) {
        let Some(counter) = self.broken_calls(callee) else {
            return;
        };
        counter.add(
            1,
            &[
                KeyValue::new(attr::ENCORE_PROPAGATION, verdict.as_str()),
                KeyValue::new(attr::ENCORE_TARGET_SERVICE_NAME, callee.to_owned()),
            ],
        );
    }

    /// The counter of broken calls under `service_name`'s resource, its meter
    /// provider started on first use; none without meters.
    fn broken_calls(&self, service_name: &str) -> Option<Counter<u64>> {
        let service_name = self.emitter(service_name);
        let meters = self.inner.meters.as_ref()?;
        let mut broken = meters.broken.lock().expect("broken calls lock poisoned");
        if let Some(counter) = broken.get(service_name) {
            return Some(counter.clone());
        }
        let provider = self.meter_provider(service_name)?;
        let counter = provider
            .meter_with_scope(
                InstrumentationScope::builder(RUNTIME)
                    .with_version(env!("CARGO_PKG_VERSION"))
                    .build(),
            )
            .u64_counter(metric::ENCORE_PROPAGATION_BROKEN)
            .with_unit("{call}")
            .with_description(
                "Calls between services that did not carry their request's trace or Request \
                 Context.",
            )
            .build();
        broken.insert(service_name.to_string(), counter.clone());
        Some(counter)
    }

    /// Records nothing; spans still propagate, every trace sampled.
    pub fn noop() -> Self {
        EdgeTracer::new(ResourceConfig::default(), |_| Pipeline::noop())
    }

    fn emitter<'a>(&'a self, fallback: &'a str) -> &'a str {
        let name = &self.inner.resource.service_name;
        if name.is_empty() { fallback } else { name }
    }

    fn resource(&self, service_name: &str) -> Resource {
        let resource = ResourceConfig {
            service_name: self.emitter(service_name).to_string(),
            ..self.inner.resource.clone()
        };
        Resource::new(&resource)
    }

    /// Returns the emitter's runtime tracer for transport instrumentation.
    pub(crate) fn runtime_tracer(&self) -> Tracer {
        self.pipeline(EDGE_SERVICE)
            .scoped_tracer(RUNTIME, env!("CARGO_PKG_VERSION"))
    }

    fn pipeline(&self, gateway: &str) -> Pipeline {
        let gateway = self.emitter(gateway);
        self.inner
            .pipelines
            .lock()
            .expect("pipelines lock poisoned")
            .entry(gateway.to_string())
            .or_insert_with(|| (self.inner.new_pipeline)(self.resource(gateway)))
            .clone()
    }

    fn meter_provider(&self, service_name: &str) -> Option<MeterProvider> {
        let service_name = self.emitter(service_name);
        let meters = self.inner.meters.as_ref()?;
        let mut providers = meters.providers.lock().expect("providers lock poisoned");
        if let Some(provider) = providers.get(service_name) {
            return Some(provider.clone());
        }
        let provider = (meters.new_provider)(self.resource(service_name));
        providers.insert(service_name.to_owned(), provider.clone());
        Some(provider)
    }

    fn durations(&self, service_name: &str, scope: &'static str) -> Option<Histogram<f64>> {
        let meters = self.inner.meters.as_ref()?;
        let mut durations = meters.durations.lock().expect("durations lock poisoned");
        let key = (self.emitter(service_name).to_owned(), scope);
        if let Some(histogram) = durations.get(&key) {
            return Some(histogram.clone());
        }
        let provider = self.meter_provider(service_name)?;
        let histogram = provider
            .meter_with_scope(
                InstrumentationScope::builder(scope)
                    .with_version(env!("CARGO_PKG_VERSION"))
                    .build(),
            )
            .f64_histogram(metric::HTTP_SERVER_REQUEST_DURATION)
            .with_unit("s")
            .with_description("Duration of HTTP server requests.")
            .with_boundaries(DURATION_BOUNDARIES.to_vec())
            .build();
        durations.insert(key, histogram.clone());
        Some(histogram)
    }

    /// Exports every span and request duration recorded, for up to
    /// [`FLUSH_BUDGET`], and stops recording. What is not exported by then is
    /// dropped, with a warning.
    pub async fn shutdown(&self) {
        let pipelines: Vec<Pipeline> = self
            .inner
            .pipelines
            .lock()
            .expect("pipelines lock poisoned")
            .values()
            .cloned()
            .collect();
        let providers: Vec<MeterProvider> = match &self.inner.meters {
            Some(meters) => {
                let providers = meters.providers.lock().expect("providers lock poisoned");
                providers.values().cloned().collect()
            }
            None => Vec::new(),
        };
        let mut shutdowns = tokio::task::JoinSet::new();
        for pipeline in pipelines {
            shutdowns.spawn(async move { pipeline.shutdown().await });
        }
        for provider in providers {
            shutdowns.spawn(async move { provider.shutdown().await });
        }
        let all = async { while shutdowns.join_next().await.is_some() {} };
        if tokio::time::timeout(FLUSH_BUDGET, all).await.is_err() {
            tracing::warn!("stopped before every span was exported");
        }
    }

    /// Starts the edge span of `req`, received at `received` from `client`
    /// (the peer's address), matching `route` when known, through the
    /// gateway named `gateway` when known, recording what `capture` says: of
    /// the exchange, as far as the endpoint of `service`, the service it is
    /// routed to in this container, allows. `service_path` is where on the
    /// service it goes when its route rewrites it, which its endpoint is
    /// found at.
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        &self,
        req: &RequestHeader,
        client: Option<IpAddr>,
        received: SystemTime,
        route: Option<&str>,
        gateway: Option<&str>,
        service: Option<&str>,
        capture: Capture,
        service_path: Option<&str>,
    ) -> EdgeSpan {
        let own = gateway.unwrap_or(EDGE_SERVICE);
        let path = req.uri.path();
        let endpoint =
            service.and_then(|service| self.endpoint(service, req, service_path.unwrap_or(path)));
        let root = service.map_or(TraceRoot::Unknown, |service| TraceRoot::Endpoint {
            service,
            endpoint: endpoint.as_ref().and_then(|e| e.name.as_deref()),
        });
        let endpoint_capture = match capture {
            Capture::Exchange => endpoint.as_ref().map(|e| e.capture.clone()),
            _ => None,
        };
        let request = Request {
            req,
            path,
            route,
            endpoint: None,
            root,
            gateway,
            scope: RUNTIME,
            sampling: Sampling::Ignore,
            endpoint_capture,
            client,
            received,
            test_id: self.test_id(req),
        };
        let mut span = self.start_request(own, request, capture);
        // Its endpoint is the one at the path its service is sent.
        if let Some(service_path) = service_path {
            span.path = service_path.to_string();
        }
        span
    }

    /// A verified platform request, forced only by the exact `true` force header.
    pub fn start_platform(
        &self,
        req: &RequestHeader,
        service: &str,
        client: Option<IpAddr>,
        received: SystemTime,
    ) -> EdgeSpan {
        let sampling = if req
            .headers
            .get(encore_reqauth::platform::FORCE_TRACE_SAMPLE_HEADER)
            .is_some_and(|v| v.as_bytes() == b"true")
        {
            Sampling::Force
        } else {
            Sampling::Trust
        };
        self.start_service(
            req,
            service,
            req.uri.path(),
            client,
            received,
            sampling,
            RUNTIME,
            None,
        )
    }

    /// Records a service relay before the destination can resolve the route.
    pub(crate) fn start_service_relay(
        &self,
        req: &RequestHeader,
        service: &str,
        client: Option<IpAddr>,
        received: SystemTime,
        force: bool,
    ) -> EdgeSpan {
        let request = Request {
            req,
            path: req.uri.path(),
            route: None,
            endpoint: None,
            root: TraceRoot::Endpoint {
                service,
                endpoint: None,
            },
            gateway: None,
            scope: RUNTIME,
            sampling: if force {
                Sampling::Force
            } else {
                Sampling::Trust
            },
            endpoint_capture: None,
            client,
            received,
            test_id: self.test_id(req),
        };
        self.start_request(service, request, Capture::Relay)
    }

    /// Starts a refused call's span under the fixed gateway resource.
    /// Known endpoint rules still redact its values.
    pub fn start_refused(
        &self,
        req: &RequestHeader,
        client: Option<IpAddr>,
        received: SystemTime,
    ) -> EdgeSpan {
        let endpoint = header_str(req, encore_runtime_proxy::SERVICE_HEADER)
            .and_then(|service| self.endpoint(service.trim(), req, req.uri.path()));
        let request = Request {
            req,
            path: req.uri.path(),
            route: endpoint.as_ref().map(|e| e.route.as_str()),
            endpoint: endpoint.as_ref().and_then(|e| e.name.as_deref()),
            root: TraceRoot::Unknown,
            gateway: None,
            scope: RUNTIME,
            sampling: Sampling::Ignore,
            endpoint_capture: endpoint.as_ref().map(|e| e.capture.clone()),
            client,
            received,
            test_id: self.test_id(req),
        };
        self.start_request(EDGE_SERVICE, request, Capture::Exchange)
    }

    /// Whether the hop is of an app under test: a test session's, whose
    /// requests may each be made for a test.
    pub fn under_test(&self) -> bool {
        self.inner.resource.env_type == encore_env_type::TEST
    }

    /// The value of the Request Context field a request made for a test
    /// carries the test's id in (`encore-test`), as `req` has it. `None`
    /// outside a test session, where no request is made for a test and a
    /// client's claim to be is not taken.
    pub fn test_field<'r>(&self, req: &'r RequestHeader) -> Option<&'r str> {
        if !self.under_test() {
            return None;
        }
        header_str(
            req,
            &encore_reqauth::reqctx::header_name(encore_telemetry::propagation::TEST_FIELD),
        )
    }

    /// The id of the test `req` is made for, under test: what its spans
    /// carry as `encore.test.id`, so that what the app did for a test is
    /// found, the hops between its services included.
    fn test_id(&self, req: &RequestHeader) -> Option<String> {
        let value = self.test_field(req)?;
        serde_json::from_slice(&encore_reqauth::reqctx::decode(value).ok()?).ok()
    }

    /// Starts `request`'s span under `own`'s resource.
    fn start_request(&self, own: &str, request: Request<'_>, capture: Capture) -> EdgeSpan {
        let tracer = self
            .pipeline(own)
            .scoped_tracer(request.scope, env!("CARGO_PKG_VERSION"));
        let req = request.req;
        let duration = self.duration(req, own, &request, request.received);
        let mut span = start_span(&tracer, request, capture).capturing(req, self, capture);
        span.duration = duration;
        span
    }

    /// Starts the span of `req`, a request a hop hands to `service` in its
    /// container, for `path` within it, received at `received` from `client`
    /// (the peer's address): a call between services, a public request
    /// another container's gateway sent on, or anything the run proxy
    /// forwards. It continues the caller's trace.
    pub fn start_call(
        &self,
        req: &RequestHeader,
        service: &str,
        path: &str,
        client: Option<IpAddr>,
        received: SystemTime,
    ) -> EdgeSpan {
        self.start_service(
            req,
            service,
            path,
            client,
            received,
            Sampling::Trust,
            RUNTIME,
            callee_endpoint(req, service),
        )
    }

    /// Like [`start_call`](Self::start_call), for a request from outside
    /// the app that the hop hands `service` itself — locally, one the run
    /// proxy's app port takes: it continues the client's trace with the
    /// sampled flag decided here, as [`start`](Self::start) decides it.
    pub fn start_entry(
        &self,
        req: &RequestHeader,
        service: &str,
        path: &str,
        client: Option<IpAddr>,
        received: SystemTime,
    ) -> EdgeSpan {
        self.start_service(
            req,
            service,
            path,
            client,
            received,
            Sampling::Ignore,
            RUNTIME,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn start_service(
        &self,
        req: &RequestHeader,
        service: &str,
        path: &str,
        client: Option<IpAddr>,
        received: SystemTime,
        sampling: Sampling,
        scope: &'static str,
        fallback_endpoint: Option<&str>,
    ) -> EdgeSpan {
        let endpoint = self.endpoint(service, req, path);
        let root = TraceRoot::Endpoint {
            service,
            endpoint: endpoint
                .as_ref()
                .and_then(|e| e.name.as_deref())
                .or(fallback_endpoint),
        };
        let request = Request {
            req,
            path,
            route: endpoint.as_ref().map(|e| e.route.as_str()),
            endpoint: endpoint.as_ref().and_then(|e| e.name.as_deref()),
            endpoint_capture: endpoint.as_ref().map(|e| e.capture.clone()),
            client,
            received,
            root,
            gateway: None,
            scope,
            sampling,
            test_id: self.test_id(req),
        };
        self.start_request(service, request, Capture::Exchange)
    }

    /// Unconfigured proxy targets share the gateway's resource.
    fn call_resource<'a>(&self, service: &'a str) -> &'a str {
        if self.inner.routes.has_service(service) {
            service
        } else {
            EDGE_SERVICE
        }
    }

    /// The endpoint of `service` `req` matches at `path`, if it declares one.
    fn endpoint(&self, service: &str, req: &RequestHeader, path: &str) -> Option<Endpoint> {
        self.inner
            .routes
            .endpoint(service, req.method.as_str(), path)
    }

    /// What the duration of `request`, received at `received`, is recorded
    /// with, under `own`, the span's resource. None without meters.
    fn duration(
        &self,
        req: &RequestHeader,
        own: &str,
        request: &Request<'_>,
        received: SystemTime,
    ) -> Option<RequestDuration> {
        self.inner.meters.as_ref()?;
        let mut attrs = vec![
            KeyValue::new(attr::HTTP_REQUEST_METHOD, known_method(req.method.as_str())),
            KeyValue::new(attr::URL_SCHEME, scheme(req)),
        ];
        if let Some(version) = protocol_version(req.version) {
            attrs.push(KeyValue::new(attr::NETWORK_PROTOCOL_VERSION, version));
        }
        if let Some(route) = request.route {
            attrs.push(KeyValue::new(attr::HTTP_ROUTE, route.to_string()));
        }
        if let Some(gateway) = request.gateway {
            attrs.push(KeyValue::new(attr::ENCORE_GATEWAY_NAME, gateway.to_owned()));
        }
        if let TraceRoot::Endpoint { service, .. } = request.root {
            attrs.push(KeyValue::new(
                attr::ENCORE_TARGET_SERVICE_NAME,
                service.to_owned(),
            ));
        }
        if let Some(endpoint) = request.endpoint {
            attrs.push(KeyValue::new(
                attr::ENCORE_ENDPOINT_NAME,
                endpoint.to_string(),
            ));
        }
        Some(RequestDuration {
            tracer: self.clone(),
            own: own.to_string(),
            scope: request.scope,
            received: monotonic(received),
            attrs,
        })
    }
}

/// A request's duration, recorded when its span ends.
#[derive(Debug)]
struct RequestDuration {
    tracer: EdgeTracer,
    /// The `service.name` of the span's resource.
    own: String,
    scope: &'static str,
    received: Instant,
    /// Known at the start.
    attrs: Vec<KeyValue>,
}

impl RequestDuration {
    /// Records the duration until now, of a request answered with `status`
    /// (0: none was sent) failing as `error_type`, under its span's
    /// resource, in `cx`, its span's context.
    fn record(mut self, cx: Context, status: u16, error_type: Option<&str>) {
        let Some(histogram) = self.tracer.durations(&self.own, self.scope) else {
            return;
        };
        if status > 0 {
            self.attrs.push(KeyValue::new(
                attr::HTTP_RESPONSE_STATUS_CODE,
                i64::from(status),
            ));
        }
        if let Some(error_type) = error_type {
            self.attrs
                .push(KeyValue::new(attr::ERROR_TYPE, error_type.to_string()));
        }
        let elapsed = self.received.elapsed();
        let _guard = cx.attach();
        histogram.record(elapsed.as_secs_f64(), &self.attrs);
    }
}

/// The instant of `received`, a wall time up to now.
fn monotonic(received: SystemTime) -> Instant {
    let ago = SystemTime::now()
        .duration_since(received)
        .unwrap_or_default();
    let now = Instant::now();
    now.checked_sub(ago).unwrap_or(now)
}

/// A request a `SERVER` span is started for.
struct Request<'r> {
    req: &'r RequestHeader,
    /// The path it addresses: within its service, for a request handed to
    /// one.
    path: &'r str,
    /// The template of the route it matched, when known.
    route: Option<&'r str>,
    /// The endpoint it matched among those of the service it is handed to,
    /// when known.
    endpoint: Option<&'r str>,
    root: TraceRoot<'r>,
    gateway: Option<&'r str>,
    scope: &'static str,
    sampling: Sampling,
    /// What may be recorded of it, as the endpoint it matched among those of
    /// the service here it is handed to says.
    endpoint_capture: Option<Arc<EndpointCapture>>,
    /// The peer's address.
    client: Option<IpAddr>,
    received: SystemTime,
    /// The id of the test it is made for, under test (see
    /// [`EdgeTracer::test_id`]).
    test_id: Option<String>,
}

/// Starts the `SERVER` span with the HTTP sampling policy.
fn start_span(tracer: &Tracer, request: Request<'_>, capture: Capture) -> EdgeSpan {
    let Request {
        req,
        path,
        route,
        root,
        gateway,
        scope: _,
        sampling,
        endpoint,
        endpoint_capture,
        client,
        received,
        test_id,
    } = request;
    let sensitive = route
        .filter(|_| endpoint_capture.as_ref().is_some_and(|c| c.sensitive))
        .map(str::to_string);
    // The template stands in for the path of a Sensitive Endpoint, and of a
    // request relayed to another container, whose rules this hop has not:
    // it records none of its values.
    let template = route
        .filter(|_| sensitive.is_some() || capture == Capture::Nothing)
        .map(str::to_string);
    // The path as recorded: the template, or with the values of path
    // parameters holding Sensitive Values redacted.
    let recorded_path = match (&template, route, &endpoint_capture) {
        (Some(template), ..) => Cow::Borrowed(template.as_str()),
        (None, Some(route), Some(capture)) => {
            redact_path_params(path, route, &capture.params.path_params)
        }
        _ => Cow::Borrowed(path),
    };
    let method = known_method(req.method.as_str());
    let mut attrs = vec![
        KeyValue::new(attr::HTTP_REQUEST_METHOD, method),
        KeyValue::new(attr::URL_SCHEME, scheme(req)),
    ];
    if let TraceRoot::Endpoint { service, .. } = root {
        attrs.push(KeyValue::new(
            attr::ENCORE_TARGET_SERVICE_NAME,
            service.to_owned(),
        ));
    }
    if capture != Capture::Relay {
        let wire_path = req.uri.path();
        let path = match wire_path.strip_suffix(path) {
            Some(prefix) if !prefix.is_empty() => format!("{prefix}{recorded_path}"),
            _ => recorded_path.to_string(),
        };
        attrs.push(KeyValue::new(attr::URL_PATH, path));
    }
    if let Some(gateway) = gateway {
        attrs.push(KeyValue::new(
            attr::ENCORE_GATEWAY_NAME,
            gateway.to_string(),
        ));
    }
    if let Some(server) = server_address(req) {
        attrs.push(KeyValue::new(attr::SERVER_ADDRESS, server));
    }
    if let Some(client) = client_address(req, client) {
        attrs.push(KeyValue::new(attr::CLIENT_ADDRESS, client));
    }
    if let Some(agent) = header_str(req, header::USER_AGENT.as_str())
        .filter(|_| sensitive.is_none() && capture == Capture::Exchange)
    {
        let redacted = endpoint_capture.as_ref().is_some_and(|c| {
            c.params
                .request_headers
                .iter()
                .any(|name| name == header::USER_AGENT.as_str())
        });
        attrs.push(KeyValue::new(
            attr::USER_AGENT_ORIGINAL,
            if redacted { REDACTED } else { agent }.to_string(),
        ));
    }
    if let Some(route) = route {
        attrs.push(KeyValue::new(attr::HTTP_ROUTE, route.to_string()));
    }
    if let Some(endpoint) = endpoint {
        attrs.push(KeyValue::new(
            attr::ENCORE_ENDPOINT_NAME,
            endpoint.to_string(),
        ));
    }
    if let Some(test_id) = &test_id {
        attrs.push(KeyValue::new(attr::ENCORE_TEST_ID, test_id.clone()));
    }
    let wire_path = req.uri.path();
    // Only the configured service prefix can extend a matched route.
    let prefix = match root {
        TraceRoot::Endpoint { service, .. } => wire_path
            .strip_suffix(path)
            .filter(|prefix| prefix.strip_prefix('/') == Some(service)),
        _ => None,
    };
    let span_route = route.map(|route| match prefix {
        Some(prefix) => Cow::Owned(format!("{prefix}{route}")),
        None => Cow::Borrowed(route),
    });
    let builder = tracer
        .span_builder(span_name(method, span_route.as_deref()))
        .with_kind(SpanKind::Server)
        .with_start_time(received)
        .with_attributes(attrs);
    let span = http_span(tracer, builder, req, root, sampling);
    EdgeSpan {
        span,
        gateway: gateway.map(str::to_owned),
        test_id,
        error_type: None,
        cors_refusal: Default::default(),
        tracer: tracer.clone(),
        credentials: Credentials::Redacted,
        redacted_headers: Arc::from([]),
        exchange: None,
        upstream: None,
        upstream_name: None,
        attempts: 0,
        duration: None,
        routes: EndpointRoutes::default(),
        path: path.to_string(),
        endpoint: endpoint.map(str::to_string),
        endpoint_capture,
        route: route.map(str::to_string),
        sensitive,
        template,
        capture: Capture::Nothing,
        tap: None,
    }
}

/// The caller's span, as its `traceparent` and `tracestate` say.
fn caller(req: &RequestHeader) -> Option<SpanContext> {
    header_str(req, TRACEPARENT)
        .and_then(|tp| SpanContext::parse_traceparent(tp, header_str(req, TRACESTATE)))
}

/// The endpoint of `service` that `req`'s `x-encore-meta-callee`
/// (`service.endpoint`) names, if it names one of `service`.
fn callee_endpoint<'r>(req: &'r RequestHeader, service: &str) -> Option<&'r str> {
    let (callee_service, endpoint) = header_str(req, CALLEE_HEADER)?.split_once('.')?;
    (callee_service == service && !endpoint.is_empty()).then_some(endpoint)
}

/// The header a calling runtime names the endpoint it calls in.
const CALLEE_HEADER: &str = "x-encore-meta-callee";

/// How a request's sampling decision treats its parent.
#[derive(Clone, Copy)]
enum Sampling {
    Force,
    Trust,
    Ignore,
}

/// Applies sampling without discarding parent IDs or tracestate.
fn http_span(
    tracer: &Tracer,
    builder: SpanBuilder,
    req: &RequestHeader,
    root: TraceRoot<'_>,
    sampling: Sampling,
) -> Span {
    let parent = caller(req).map(|client| {
        let flags = match sampling {
            Sampling::Force => TraceFlags::SAMPLED,
            Sampling::Trust => client.trace_flags(),
            Sampling::Ignore => tracer
                .pipeline()
                .head_sampler()
                .client_flags(client.trace_id(), root),
        };
        SpanContext::new(
            client.trace_id(),
            client.span_id(),
            flags,
            true,
            client.trace_state().clone(),
        )
    });
    let parent = parent
        .map(|p| Context::new().with_remote_span_context(p))
        .unwrap_or_default();
    if matches!(sampling, Sampling::Force) {
        tracer.build_sampled(builder, &parent)
    } else {
        tracer.build_with_root(builder, &parent, root)
    }
}

/// A request's `SERVER` span at a hop. Ends when [`Self::end`]ed or dropped.
#[derive(Debug)]
pub struct EdgeSpan {
    span: Span,
    gateway: Option<String>,
    /// The id of the test the request is made for, under test: on the
    /// spans of its attempts too.
    test_id: Option<String>,
    error_type: Option<&'static str>,
    /// Why a browser refuses the gateway's CORS answer, if it does, set as
    /// the span ends: the answer is given where the span is lent only to
    /// read ([`Self::cors_refused`]).
    cors_refusal: std::sync::Mutex<Option<String>>,
    tracer: Tracer,
    /// How its credential headers are recorded.
    credentials: Credentials,
    /// The headers redacted besides [`REDACTED_HEADERS`], lowercase.
    redacted_headers: Arc<[String]>,
    /// The bodies captured; none when not capturing.
    exchange: Option<Box<Exchange>>,
    /// The span of the attempt to send the request upstream, while open.
    upstream: Option<UpstreamSpan>,
    upstream_name: Option<String>,
    /// How many attempts were started.
    attempts: u32,
    /// None without meters.
    duration: Option<RequestDuration>,
    /// What names the endpoint of a service in the hop's container it is
    /// sent to.
    routes: EndpointRoutes,
    /// The path it addresses.
    path: String,
    /// The endpoint it matched, when handed to a service here.
    endpoint: Option<String>,
    /// What may be recorded of it, as the endpoint it matched says.
    endpoint_capture: Option<Arc<EndpointCapture>>,
    /// The template of the route it matched, if it did.
    route: Option<String>,
    /// The route template of the Sensitive Endpoint it matched, if it did:
    /// no headers or payloads are recorded.
    sensitive: Option<String>,
    /// The route template standing in for its path, with no query: a
    /// Sensitive Endpoint's, or that of a request relayed to another
    /// container.
    template: Option<String>,
    /// What it records of its exchange.
    capture: Capture,
    /// What it reads of its request's protocol; none when not sampled.
    tap: Option<protocol::Tap>,
}

/// The `CLIENT` span of one attempt to send a request upstream.
#[derive(Debug)]
enum UpstreamSpan {
    /// An unsampled attempt propagates its own span ID.
    Propagating(SpanContext),
    Recording {
        span: Span,
        /// The upstream's response status; 0 before one.
        status: u16,
    },
}

impl EdgeSpan {
    /// Overrides the names of this hop and each of its upstream attempts.
    pub(crate) fn name_hop(&mut self, name: String, upstream_name: String) {
        self.span.update_name(name);
        self.upstream_name = Some(upstream_name);
    }

    /// The span with `req`'s headers, redacted per `edge`, capturing its
    /// exchange's bodies when sampled, its pipeline exports payload events,
    /// and the endpoint it matched says they may be ([`Exchange::new`]), as
    /// far as `capture` says. A Sensitive Endpoint's has neither.
    fn capturing(mut self, req: &RequestHeader, edge: &EdgeTracer, capture: Capture) -> Self {
        // Leave capture at Nothing so response headers are skipped too.
        if !self.span.is_recording() {
            return self;
        }
        self.credentials = edge.credentials;
        self.redacted_headers = edge.redacted_headers.clone();
        self.routes = edge.inner.routes.clone();
        self.capture = capture;
        if self.sensitive.is_none()
            && capture != Capture::Nothing
            && req.headers.contains_key(header::USER_AGENT)
            && self.redacted(header::USER_AGENT.as_str())
        {
            self.span
                .set_attribute(KeyValue::new(attr::USER_AGENT_ORIGINAL, REDACTED));
        }
        // What it records of a GraphQL request's values, it records of
        // any request's.
        let record = self.sensitive.is_none() && capture == Capture::Exchange;
        self.tap = Some(protocol::Tap::new(req, record));
        if capture != Capture::Exchange {
            return self;
        }
        self.record_headers(REQUEST_HEADER_PREFIX, &req.headers);
        if !self.tracer.pipeline().exports_payloads() {
            return self;
        }
        self.exchange = Exchange::new(
            self.endpoint_capture.as_deref(),
            &req.headers,
            MAX_PAYLOAD_SIZE,
            self.credentials,
            &self.redacted_headers,
        );
        self
    }

    /// Sets `headers` as attributes named `prefix` and the header's name;
    /// none for a Sensitive Endpoint.
    fn record_headers(&mut self, prefix: &str, headers: &HeaderMap) {
        if self.sensitive.is_some() {
            return;
        }
        let params = self.endpoint_capture.as_ref().map(|c| &c.params);
        let sensitive = |name: &str| {
            params.is_some_and(|p| match prefix {
                REQUEST_HEADER_PREFIX => p.request_headers.iter().any(|n| n == name),
                _ => p.response_headers.iter().any(|n| n == name),
            })
        };
        let cookies = params.map_or(&[][..], |p| p.cookies.as_slice());
        for name in headers.keys() {
            let values: Vec<StringValue> =
                if self.redacted(name.as_str()) || sensitive(name.as_str()) {
                    vec![REDACTED.into()]
                } else {
                    headers
                        .get_all(name)
                        .iter()
                        .map(|v| {
                            let value = String::from_utf8_lossy(v.as_bytes());
                            match *name {
                                header::COOKIE => redact_cookies(&value, cookies, false),
                                header::SET_COOKIE => redact_cookies(&value, cookies, true),
                                _ => value.into_owned(),
                            }
                            .into()
                        })
                        .collect()
                };
            self.span.set_attribute(KeyValue::new(
                format!("{prefix}{name}"),
                Value::Array(values.into()),
            ));
        }
    }

    /// Whether the header `name` (lowercase) is recorded as [`REDACTED`].
    fn redacted(&self, name: &str) -> bool {
        self.credentials == Credentials::Redacted
            && (REDACTED_HEADERS.contains(&name)
                || encore_reqauth::reqctx::is_field_header(name)
                || self.redacted_headers.iter().any(|n| n == name))
    }

    /// Captures `chunk`, the next of the request's body.
    pub fn request_body(&mut self, chunk: &[u8]) {
        if let Some(e) = &mut self.exchange {
            e.request_body(chunk);
        }
        if let Some(tap) = &mut self.tap {
            tap.request_body(chunk);
        }
    }

    /// Captures `chunk`, the next of the response's body.
    pub fn response_body(&mut self, chunk: &[u8]) {
        if let Some(e) = &mut self.exchange {
            e.response_body(chunk);
        }
        if let Some(tap) = &mut self.tap {
            tap.response_body(chunk);
        }
    }

    /// Reads the response's trailers: a gRPC call's status.
    pub fn response_trailers(&mut self, trailers: &HeaderMap) {
        if let Some(tap) = &mut self.tap {
            tap.response_trailers(trailers);
        }
    }

    /// Records the end of the exchange, once: the headers of `resp`, the
    /// response sent if any, and the payload events of the bodies captured.
    pub fn record_exchange(&mut self, resp: Option<&ResponseHeader>) {
        if let (Some(resp), Some(tap)) = (resp, &mut self.tap) {
            tap.response_headers(&resp.headers);
        }
        if let (Some(resp), Capture::Exchange) = (resp, self.capture) {
            self.record_headers(RESPONSE_HEADER_PREFIX, &resp.headers);
        }
        let Some(mut exchange) = self.exchange.take() else {
            return;
        };
        self.payload(PayloadKind::Request, exchange.request());
        if resp.is_some() {
            self.payload(PayloadKind::Response, exchange.response());
        }
    }

    /// Emits a payload event of `kind` in the span's context with `body`,
    /// `truncated` when the body had more. Nothing for a body with no bytes.
    fn payload(&self, kind: PayloadKind, body: Recorded) {
        let (body, truncated, withheld) = match body {
            Recorded::Nothing => return,
            Recorded::Content { body, truncated } => (body, truncated, None),
            Recorded::Withheld(why) => (Vec::new(), false, Some(why)),
        };
        if body.is_empty() && !truncated && withheld.is_none() {
            return;
        }
        let ctx = self.span_context();
        let mut attrs: Vec<(Key, AnyValue)> = vec![
            (attr::ENCORE_PAYLOAD_KIND.into(), kind.as_str().into()),
            (
                attr::ENCORE_PAYLOAD_TRUNCATED.into(),
                AnyValue::Boolean(truncated),
            ),
        ];
        if let Some(withheld) = withheld {
            attrs.push((
                attr::ENCORE_PAYLOAD_WITHHELD.into(),
                withheld.as_str().into(),
            ));
        }
        self.tracer.pipeline().emit_payload_event(LogRecord {
            body: payload_body(body, truncated),
            attrs,
            trace_context: Some(TraceContext {
                trace_id: ctx.trace_id(),
                span_id: ctx.span_id(),
                trace_flags: Some(ctx.trace_flags()),
            }),
            ..Default::default()
        });
    }

    pub fn span_context(&self) -> &SpanContext {
        &self.span.start().ctx
    }

    /// Names the span's trace in `resp`'s [`TRACE_ID_HEADER`], replacing any
    /// the upstream sent.
    pub fn name_trace(&self, resp: &mut ResponseHeader) -> pingora::Result<()> {
        let ctx = self.span_context();
        if ctx.is_valid() {
            resp.insert_header(TRACE_ID_HEADER, ctx.trace_id().to_string())?;
        }
        Ok(())
    }

    /// The context the upstream is sent: the open attempt's span's, else
    /// the edge span's.
    fn upstream_context(&self) -> &SpanContext {
        match &self.upstream {
            Some(UpstreamSpan::Propagating(ctx)) => ctx,
            Some(UpstreamSpan::Recording { span, .. }) => &span.start().ctx,
            None => self.span_context(),
        }
    }

    /// The `traceparent` the upstream is sent.
    pub fn traceparent(&self) -> String {
        self.upstream_context().to_traceparent()
    }

    /// The `tracestate` the upstream is sent: the client's, with the trace
    /// it belongs to; none for a new trace.
    pub fn tracestate(&self) -> Option<String> {
        let header = self.upstream_context().trace_state().header();
        (!header.is_empty()).then_some(header)
    }

    /// A context with the edge span current, for the gateway's own log
    /// lines about the request.
    pub fn context(&self) -> Context {
        Context::new().with_remote_span_context(self.span_context().clone())
    }

    /// Sets the context the upstream is sent on its request: `traceparent`,
    /// and `tracestate` with a continued trace only.
    pub fn inject(&self, upstream: &mut RequestHeader) -> pingora::Result<()> {
        upstream.insert_header(TRACEPARENT, self.traceparent())?;
        match self.tracestate() {
            Some(state) => upstream.insert_header(TRACESTATE, state)?,
            None => _ = upstream.remove_header(TRACESTATE),
        }
        Ok(())
    }

    /// Starts the `CLIENT` span of the next attempt to send the request
    /// upstream, to `service` when known, in the hop's container when
    /// `co_hosted`: `method` to `authority` (`host[:port]`), over TLS when
    /// `tls`, for `path_and_query`. Ends the previous attempt's, if open.
    pub fn start_upstream(
        &mut self,
        method: &str,
        service: Option<&str>,
        co_hosted: bool,
        tls: bool,
        authority: &str,
        path_and_query: &str,
    ) {
        self.end_upstream(None);
        if !self.span.is_recording() {
            let parent = self.span_context();
            self.upstream = Some(UpstreamSpan::Propagating(SpanContext::new(
                parent.trace_id(),
                encore_telemetry::ids::random_span_id(),
                parent.trace_flags(),
                false,
                parent.trace_state().clone(),
            )));
            return;
        }
        let target_route = if co_hosted {
            service.and_then(|service| self.routes.endpoint(service, method, &self.path))
        } else {
            None
        };
        let endpoint = if co_hosted && service.is_some() {
            self.endpoint
                .clone()
                .or_else(|| target_route.as_ref().and_then(|e| e.name.clone()))
        } else {
            None
        };
        let route = target_route.as_ref().map(|e| e.route.as_str()).or_else(|| {
            let path = path_and_query.split('?').next().unwrap_or_default();
            (path == self.path)
                .then_some(self.route.as_deref())
                .flatten()
        });
        let method = known_method(method);
        let scheme = if tls { "https" } else { "http" };
        let path_and_query = match (&self.template, &self.route, &self.endpoint_capture) {
            (Some(route), ..) => Cow::Borrowed(route.as_str()),
            (None, Some(route), Some(capture)) => {
                let (path, query) = match path_and_query.split_once('?') {
                    Some((path, query)) => (path, Some(query)),
                    None => (path_and_query, None),
                };
                let path = redact_path_params(path, route, &capture.params.path_params);
                let joined = match query {
                    Some(query) => format!("{path}?{query}"),
                    None => path.into_owned(),
                };
                Cow::Owned(redact_query_with(&joined, &capture.params.query).into_owned())
            }
            _ => redact_query(path_and_query),
        };
        let mut attrs = vec![KeyValue::new(attr::HTTP_REQUEST_METHOD, method)];
        if self.capture != Capture::Relay {
            attrs.push(KeyValue::new(
                attr::URL_FULL,
                format!("{scheme}://{authority}{path_and_query}"),
            ));
        }
        if let Some(service) = service {
            attrs.push(KeyValue::new(
                attr::ENCORE_TARGET_SERVICE_NAME,
                service.to_owned(),
            ));
        }
        if let Some(gateway) = &self.gateway {
            attrs.push(KeyValue::new(attr::ENCORE_GATEWAY_NAME, gateway.clone()));
        }
        if let Ok(authority) = authority.parse::<http::uri::Authority>() {
            let host = authority.host();
            let host = host
                .strip_prefix('[')
                .and_then(|h| h.strip_suffix(']'))
                .unwrap_or(host);
            let port = authority.port_u16().unwrap_or(if tls { 443 } else { 80 });
            attrs.push(KeyValue::new(attr::SERVER_ADDRESS, host.to_string()));
            attrs.push(KeyValue::new(attr::SERVER_PORT, i64::from(port)));
        }
        if let Some(endpoint) = endpoint {
            attrs.push(KeyValue::new(attr::ENCORE_ENDPOINT_NAME, endpoint));
        }
        if let Some(test_id) = &self.test_id {
            attrs.push(KeyValue::new(attr::ENCORE_TEST_ID, test_id.clone()));
        }
        if self.attempts > 0 {
            // A retry resends the request's body through the body filter.
            if let Some(e) = &mut self.exchange {
                e.resend();
            }
            attrs.push(KeyValue::new(
                attr::HTTP_REQUEST_RESEND_COUNT,
                i64::from(self.attempts),
            ));
        }
        self.attempts += 1;
        let tracer = self
            .tracer
            .pipeline()
            .scoped_tracer(RUNTIME, env!("CARGO_PKG_VERSION"));
        let builder = tracer
            .span_builder(
                self.upstream_name
                    .clone()
                    .unwrap_or_else(|| span_name(method, route)),
            )
            .with_kind(SpanKind::Client)
            .with_attributes(attrs);
        let span = tracer.build_with_context(builder, &self.context());
        self.upstream = Some(UpstreamSpan::Recording { span, status: 0 });
    }

    /// Records the upstream's response to the open attempt: its status, and
    /// its headers, which say how its body is recorded.
    pub fn upstream_response(&mut self, resp: &ResponseHeader) {
        if let Some(UpstreamSpan::Recording { status, .. }) = &mut self.upstream {
            *status = resp.status.as_u16();
        }
        if let Some(e) = &mut self.exchange {
            e.response_start(&resp.headers);
        }
        if let Some(tap) = &mut self.tap {
            tap.response_start(&resp.headers);
        }
    }

    /// Ends the open attempt's span, failed with `failure` if any. A failure
    /// on the client's side of the exchange is not the upstream's.
    pub fn end_upstream(&mut self, failure: Option<&pingora::Error>) {
        let Some(UpstreamSpan::Recording { mut span, status }) = self.upstream.take() else {
            return;
        };
        if status > 0 {
            span.set_attribute(KeyValue::new(
                attr::HTTP_RESPONSE_STATUS_CODE,
                i64::from(status),
            ));
        }
        let error_type: Option<Cow<'static, str>> = failure
            .filter(|e| *e.esource() != ErrorSource::Downstream)
            .map(failure_type)
            .or_else(|| (status >= 400).then(|| Cow::Owned(status.to_string())));
        if let Some(error_type) = error_type {
            span.set_attribute(KeyValue::new(attr::ERROR_TYPE, error_type.to_string()));
            span.set_status(Status::error(error_type));
        }
        span.end();
    }

    /// Records how the call carried its request's context.
    pub fn propagation(&mut self, verdict: Verdict) {
        self.span
            .set_attribute(KeyValue::new(attr::ENCORE_PROPAGATION, verdict.as_str()));
    }

    /// Records that the gateway rejected the request, as `error_type`.
    pub fn reject(&mut self, error_type: &'static str) {
        self.error_type = Some(error_type);
    }

    /// Records why a browser refuses the gateway's CORS answer to the
    /// request (`encore.cors.refusal`): the last answer's, if given twice.
    pub fn cors_refused(&self, refusal: String) {
        *self
            .cors_refusal
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(refusal);
    }

    /// Records that the Middleware `by` answered the request: by deciding
    /// to, or by failing, closed, with `failure`.
    pub fn reject_by_middleware(&mut self, by: &str, failure: Option<&Failure>) {
        self.error_type = Some(match failure {
            Some(_) => rejection::MIDDLEWARE_FAILED,
            None => rejection::MIDDLEWARE_REJECTED,
        });
        self.span
            .set_attribute(KeyValue::new(attr::ENCORE_MIDDLEWARE, by.to_string()));
        if let Some(failure) = failure {
            self.span.set_attribute(KeyValue::new(
                attr::ENCORE_MIDDLEWARE_FAILURE,
                failure.kind.name(),
            ));
        }
    }

    /// Sets attributes supplied by middleware.
    pub fn set_attributes(&mut self, attributes: &[(String, AttributeValue)]) {
        if !self.span.is_recording() {
            return;
        }
        for (key, value) in attributes {
            let value = match value {
                AttributeValue::String(s) => Value::from(s.clone()),
                AttributeValue::Int(i) => Value::from(*i),
                AttributeValue::Float(f) => Value::from(*f),
                AttributeValue::Bool(b) => Value::from(*b),
            };
            self.span.set_attribute(KeyValue::new(key.clone(), value));
        }
    }

    /// Records each of `calls`, Middleware hooks called for the request, as
    /// a child span, `middleware <name> <hook>`, over the time it took.
    pub fn record_hook_calls(&self, calls: Vec<HookCall>) {
        if calls.is_empty() || !self.span.is_recording() {
            return;
        }
        let tracer = self
            .tracer
            .pipeline()
            .scoped_tracer(RUNTIME, env!("CARGO_PKG_VERSION"));
        for call in calls {
            let mut attrs = vec![
                KeyValue::new(attr::ENCORE_MIDDLEWARE, call.middleware.to_string()),
                KeyValue::new(attr::ENCORE_MIDDLEWARE_HOOK, call.hook.name()),
            ];
            if let Some(gateway) = &self.gateway {
                attrs.push(KeyValue::new(attr::ENCORE_GATEWAY_NAME, gateway.clone()));
            }
            match &call.outcome {
                HookOutcome::Ok => {}
                HookOutcome::Responded { status } => attrs.push(KeyValue::new(
                    attr::HTTP_RESPONSE_STATUS_CODE,
                    i64::from(*status),
                )),
                HookOutcome::Failed(failure) => {
                    attrs.push(KeyValue::new(attr::ERROR_TYPE, failure.kind.name()));
                    attrs.push(KeyValue::new(
                        attr::ENCORE_MIDDLEWARE_FAILURE,
                        failure.kind.name(),
                    ));
                }
            }
            let builder = tracer
                .span_builder(format!(
                    "middleware {} {}",
                    call.middleware,
                    call.hook.name()
                ))
                .with_kind(SpanKind::Internal)
                .with_start_time(call.start)
                .with_attributes(attrs);
            let mut span = tracer.build_with_context(builder, &self.context());
            if let HookOutcome::Failed(failure) = &call.outcome {
                span.set_status(Status::error(failure.message.clone()));
            }
            span.end_with_timestamp(call.start + call.duration);
        }
    }

    /// Ends the span with the response's `status` (0: none was sent) and the
    /// error the request failed with, if any, ending the open attempt's
    /// span with that error first.
    pub fn end(mut self, status: u16, failure: Option<&pingora::Error>) {
        self.end_upstream(failure);
        let refusal = self
            .cors_refusal
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(refusal) = refusal {
            self.span
                .set_attribute(KeyValue::new(attr::ENCORE_CORS_REFUSAL, refusal));
        }
        if status > 0 {
            self.span.set_attribute(KeyValue::new(
                attr::HTTP_RESPONSE_STATUS_CODE,
                i64::from(status),
            ));
        }
        let mut grpc_failure = None;
        if let Some(tap) = self.tap.take() {
            let (attrs, failed) = tap.finish();
            for kv in attrs {
                self.span.set_attribute(kv);
            }
            grpc_failure = failed;
        }
        let error_type: Option<Cow<'static, str>> = self
            .error_type
            .map(Cow::Borrowed)
            .or_else(|| failure.map(failure_type))
            .or_else(|| (status >= 500).then(|| Cow::Owned(status.to_string())))
            .or_else(|| grpc_failure.map(|f| Cow::Borrowed(f.0)));
        if let Some(error_type) = &error_type {
            self.span
                .set_attribute(KeyValue::new(attr::ERROR_TYPE, error_type.to_string()));
        }
        if let Some(duration) = self.duration.take() {
            duration.record(self.context(), status, error_type.as_deref());
        }
        if status >= 500 || grpc_failure.is_some() {
            self.span
                .set_status(Status::error(error_type.unwrap_or_default()));
        }
        self.span.end();
    }
}

/// The run proxy hands every request it forwards to a service: its span is
/// a request's handed to a service here, under that service's resource.
impl encore_runtime_proxy::CallTracer for EdgeTracer {
    fn start(
        &self,
        req: &RequestHeader,
        service: &str,
        path: &str,
        client: Option<IpAddr>,
        received: SystemTime,
    ) -> Option<Box<dyn encore_runtime_proxy::CallSpan>> {
        Some(Box::new(self.start_call(
            req,
            self.call_resource(service),
            path,
            client,
            received,
        )))
    }

    fn start_entry(
        &self,
        req: &RequestHeader,
        service: &str,
        path: &str,
        client: Option<IpAddr>,
        received: SystemTime,
    ) -> Option<Box<dyn encore_runtime_proxy::CallSpan>> {
        Some(Box::new(EdgeTracer::start_entry(
            self,
            req,
            self.call_resource(service),
            path,
            client,
            received,
        )))
    }

    fn count_broken(&self, verdict: Verdict, callee: &str) {
        EdgeTracer::count_broken(self, verdict, self.call_resource(callee))
    }
}

impl encore_runtime_proxy::CallSpan for EdgeSpan {
    fn trace_id(&self) -> String {
        self.span_context().trace_id().to_string()
    }

    fn inject(&self, upstream: &mut RequestHeader) -> pingora::Result<()> {
        EdgeSpan::inject(self, upstream)
    }

    fn in_scope(&self, f: &mut dyn FnMut()) {
        in_context(Some(self.context()), f)
    }

    fn request_body(&mut self, chunk: &[u8]) {
        EdgeSpan::request_body(self, chunk)
    }

    fn response_body(&mut self, chunk: &[u8]) {
        EdgeSpan::response_body(self, chunk)
    }

    fn record_exchange(&mut self, resp: Option<&ResponseHeader>) {
        EdgeSpan::record_exchange(self, resp)
    }

    fn response_trailers(&mut self, trailers: &HeaderMap) {
        EdgeSpan::response_trailers(self, trailers)
    }

    fn start_upstream(
        &mut self,
        method: &str,
        service: &str,
        tls: bool,
        authority: &str,
        path_and_query: &str,
    ) {
        EdgeSpan::start_upstream(
            self,
            method,
            Some(service),
            true,
            tls,
            authority,
            path_and_query,
        )
    }

    fn upstream_response(&mut self, resp: &ResponseHeader) {
        EdgeSpan::upstream_response(self, resp)
    }

    fn end_upstream(&mut self, failure: Option<&pingora::Error>) {
        EdgeSpan::end_upstream(self, failure)
    }

    fn end(self: Box<Self>, status: u16, failure: Option<&pingora::Error>) {
        EdgeSpan::end(*self, status, failure)
    }

    fn propagation(&mut self, verdict: Verdict) {
        EdgeSpan::propagation(self, verdict)
    }

    fn held(
        &self,
        from: SystemTime,
        to: SystemTime,
        failure: Option<&encore_runtime_proxy::ResolveError>,
    ) {
        record_hold(
            &self
                .tracer
                .pipeline()
                .scoped_tracer(RUNTIME, env!("CARGO_PKG_VERSION")),
            &self.context(),
            self.test_id.as_deref(),
            from,
            to,
            failure,
        )
    }
}

/// The name of the span of a request held while its service starts.
const HOLD_SPAN: &str = "encore.service.start";

/// Records a request held from `from` to `to` while its service started, or
/// failed to as `failure`: a [`HOLD_SPAN`] of `tracer`, the service's, under
/// `parent`, an error for a failure; the request's test's too, under test,
/// as `test_id`.
fn record_hold(
    tracer: &Tracer,
    parent: &Context,
    test_id: Option<&str>,
    from: SystemTime,
    to: SystemTime,
    failure: Option<&encore_runtime_proxy::ResolveError>,
) {
    let mut attributes = Vec::new();
    if let Some(test_id) = test_id {
        attributes.push(KeyValue::new(attr::ENCORE_TEST_ID, test_id.to_string()));
    }
    if let Some(err) = failure {
        attributes.push(KeyValue::new(attr::ERROR_TYPE, err.error_type()));
    }
    let builder = tracer
        .span_builder(HOLD_SPAN)
        .with_kind(SpanKind::Internal)
        .with_start_time(from)
        .with_attributes(attributes);
    let mut span = tracer.build_with_context(builder, parent);
    if let Some(err) = failure {
        span.set_status(Status::error(err.to_string()));
    }
    span.end_with_timestamp(to);
}

/// `body` as a payload event's, its buffer moved in: text when UTF-8, a
/// character cut at the end of a `truncated` one left out; bytes otherwise;
/// none when empty.
fn payload_body(mut body: Vec<u8>, truncated: bool) -> Option<Body> {
    if body.is_empty() {
        return None;
    }
    match std::str::from_utf8(&body) {
        Ok(_) => {}
        Err(e) if truncated && e.error_len().is_none() => body.truncate(e.valid_up_to()),
        Err(_) => return Some(Body::Bytes(body)),
    }
    Some(match String::from_utf8(body) {
        Ok(text) => Body::Text(text),
        Err(e) => Body::Bytes(e.into_bytes()),
    })
}

/// `e`, an error proxying to `peer`, as pingora's own `error_while_proxy`
/// leaves it: with the peer in its context, retried only on a reused
/// connection with the request still buffered.
pub fn proxy_error(
    peer: &pingora::upstreams::peer::HttpPeer,
    session: &pingora::proxy::Session,
    e: Box<pingora::Error>,
    client_reused: bool,
) -> Box<pingora::Error> {
    let mut e = e.more_context(format!("Peer: {peer}"));
    e.retry
        .decide_reuse(client_reused && !session.as_ref().retry_buffer_truncated());
    e
}

/// Runs `f` with `cx` current, so the log lines it writes carry its span.
pub fn in_context<R>(cx: Option<Context>, f: impl FnOnce() -> R) -> R {
    let _guard = cx.map(Context::attach);
    f()
}

/// HTTP span names use a configured route template, never a concrete path.
fn span_name(method: &str, route: Option<&str>) -> String {
    let method = match method {
        http_request_method::OTHER => "HTTP",
        m => m,
    };
    match route {
        Some(route) => format!("{method} {route}"),
        None => method.to_string(),
    }
}

/// The method as `http.request.method` has it: `_OTHER` for one HTTP
/// semantic conventions do not know.
fn known_method(method: &str) -> &'static str {
    use http_request_method::*;
    [
        CONNECT, DELETE, GET, HEAD, OPTIONS, PATCH, POST, PUT, TRACE, QUERY,
    ]
    .into_iter()
    .find(|m| *m == method)
    .unwrap_or(OTHER)
}

/// `network.protocol.version` of an HTTP `version`.
fn protocol_version(version: http::Version) -> Option<&'static str> {
    match version {
        http::Version::HTTP_09 => Some("0.9"),
        http::Version::HTTP_10 => Some("1.0"),
        http::Version::HTTP_11 => Some("1.1"),
        http::Version::HTTP_2 => Some("2"),
        http::Version::HTTP_3 => Some("3"),
        _ => None,
    }
}

/// The scheme the client used: the first `x-forwarded-proto`, set by a load
/// balancer in front, when `http` or `https`, else `http`, which the gateway
/// serves.
fn scheme(req: &RequestHeader) -> &'static str {
    let forwarded = header_str(req, "x-forwarded-proto").and_then(|v| v.split(',').next());
    match forwarded.map(str::trim) {
        Some(v) if v.eq_ignore_ascii_case("https") => "https",
        _ => "http",
    }
}

/// The host the request is for, without its port: the first
/// `x-forwarded-host`, which a proxy in front names it by and the gateway is
/// picked by, else `Host`, or HTTP/2's `:authority`.
fn server_address(req: &RequestHeader) -> Option<String> {
    let forwarded = header_str(req, "x-forwarded-host")
        .and_then(|v| v.split(',').next())
        .map(str::trim)
        .filter(|h| !h.is_empty());
    let authority = match forwarded.or_else(|| header_str(req, header::HOST.as_str())) {
        Some(host) => host.parse::<http::uri::Authority>().ok()?,
        None => req.uri.authority()?.clone(),
    };
    let host = authority.host();
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    Some(host.to_ascii_lowercase())
}

/// The client behind any proxies: the first `x-forwarded-for`, else the peer.
fn client_address(req: &RequestHeader, peer: Option<IpAddr>) -> Option<String> {
    header_str(req, "x-forwarded-for")
        .and_then(|v| v.split(',').next())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .or_else(|| peer.map(|ip| ip.to_string()))
}

/// The low-cardinality `error.type` of a failure: the status a gateway error
/// answers with, else pingora's error type.
fn failure_type(e: &pingora::Error) -> Cow<'static, str> {
    match e.etype() {
        ErrorType::HTTPStatus(code) => Cow::Owned(code.to_string()),
        etype => Cow::Borrowed(etype.as_str()),
    }
}

fn header_str<'r>(req: &'r RequestHeader, name: &str) -> Option<&'r str> {
    req.headers.get(name).and_then(|v| v.to_str().ok())
}

/// A request's `tracestate`: its every `tracestate` header, joined, as W3C
/// Trace Context has them read; none without one.
fn tracestate_of(headers: &HeaderMap) -> Option<String> {
    let values: Vec<&str> = headers
        .get_all(TRACESTATE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();
    (!values.is_empty()).then(|| values.join(","))
}

/// Whether a request carries any Request Context field.
fn carries_context(headers: &HeaderMap) -> bool {
    headers
        .keys()
        .any(|name| propagation::is_context_header(name.as_str()))
}

#[cfg(test)]
mod tests;

/// Edge spans recorded in memory, by resource.
#[cfg(test)]
pub(crate) mod testing {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use encore_telemetry::metrics::{HistogramValue, NumberValue, Point};
    use encore_telemetry::otlp::logs::v1::LogRecord;
    use encore_telemetry::otlp::trace::v1::Span;
    use encore_telemetry::semconv::{attr, metric};
    use encore_telemetry::testing::{collect, histogram_points, point_attrs, sum_points};
    use encore_telemetry::{CollectingExporter, Item, MeterProvider, Pipeline, Resource};

    use super::{EdgeTracer, RUNTIME};

    /// `SPAN_KIND_SERVER` in OTLP.
    pub(crate) const SERVER: i32 = 2;
    /// `SPAN_KIND_CLIENT` in OTLP.
    pub(crate) const CLIENT: i32 = 3;

    /// The one `SERVER` span of `spans`.
    pub(crate) fn server(spans: &[Span]) -> &Span {
        let servers: Vec<&Span> = spans.iter().filter(|s| s.kind == SERVER).collect();
        let [server] = servers.as_slice() else {
            panic!("not one server span: {spans:?}")
        };
        server
    }

    /// The `CLIENT` spans of `spans`, by start.
    pub(crate) fn clients(spans: &[Span]) -> Vec<&Span> {
        let mut clients: Vec<&Span> = spans.iter().filter(|s| s.kind == CLIENT).collect();
        clients.sort_by_key(|s| s.start_time_unix_nano);
        clients
    }

    /// What an [`EdgeTracer`] from [`tracer`] recorded.
    #[derive(Default)]
    pub(crate) struct Recorded {
        by_service: Mutex<BTreeMap<String, Arc<CollectingExporter>>>,
        meters: Mutex<BTreeMap<String, MeterProvider>>,
    }

    impl Recorded {
        pub fn meter_resources(&self) -> usize {
            self.meters.lock().unwrap().len()
        }

        /// Every request duration, with the `service.name` of the resource
        /// it was recorded under, since the previous call.
        pub fn durations(&self) -> Vec<(String, Point<HistogramValue>)> {
            let meters = self.meters.lock().unwrap().clone();
            let mut durations = Vec::new();
            for (service, provider) in meters {
                let scopes = collect(&provider);
                if scopes.is_empty() {
                    continue;
                }
                for scope in scopes {
                    for m in scope
                        .metrics
                        .iter()
                        .filter(|m| m.name == metric::HTTP_SERVER_REQUEST_DURATION)
                    {
                        assert!(matches!(scope.scope.name(), RUNTIME));
                        assert_eq!(m.unit, "s");
                        for point in histogram_points(m) {
                            durations.push((service.clone(), point.clone()));
                        }
                    }
                }
            }
            durations
        }

        /// Every count of `encore.propagation.broken`, with the
        /// `service.name` of its resource and its attributes, since the
        /// previous call. Only for a test that records no durations: a
        /// collection takes both.
        pub fn broken_calls(&self) -> Vec<(String, BTreeMap<String, String>, u64)> {
            let meters = self.meters.lock().unwrap().clone();
            let mut counts = Vec::new();
            for (service, provider) in meters {
                let scopes = collect(&provider);
                let found = scopes
                    .iter()
                    .flat_map(|s| &s.metrics)
                    .filter(|m| m.name == metric::ENCORE_PROPAGATION_BROKEN);
                for m in found {
                    for point in sum_points(m) {
                        let NumberValue::U64(n) = point.value else {
                            panic!("{point:?} is not a u64 count")
                        };
                        counts.push((service.clone(), point_attrs(point), n));
                    }
                }
            }
            counts.sort();
            counts
        }

        fn exporters(&self) -> Vec<(String, Arc<CollectingExporter>)> {
            let by_service = self.by_service.lock().unwrap();
            by_service
                .iter()
                .map(|(s, e)| (s.clone(), Arc::clone(e)))
                .collect()
        }

        pub fn items(&self) -> Vec<Item> {
            self.exporters()
                .into_iter()
                .flat_map(|(_, e)| e.items())
                .collect()
        }

        /// Every span.
        pub fn spans(&self) -> Vec<Span> {
            self.exporters()
                .into_iter()
                .flat_map(|(_, e)| e.spans())
                .collect()
        }

        /// Every payload event.
        pub fn logs(&self) -> Vec<LogRecord> {
            self.exporters()
                .into_iter()
                .flat_map(|(_, e)| e.logs())
                .collect()
        }

        pub fn drain(&self) {
            for (_, e) in self.exporters() {
                e.drain();
            }
        }

        /// The `service.name` of the resource `span` was recorded under.
        pub fn service_of(&self, span: &Span) -> Option<String> {
            self.exporters()
                .into_iter()
                .find(|(_, e)| {
                    e.items()
                        .iter()
                        .any(|i| i.span().is_some_and(|s| s.span.span_id == span.span_id))
                })
                .map(|(service, _)| service)
        }

        /// The scope the exporter received for `span`.
        pub fn scope_of(&self, span: &Span) -> String {
            self.items()
                .iter()
                .filter_map(Item::span)
                .find(|item| item.span.span_id == span.span_id)
                .expect("recorded span")
                .scope
                .name()
                .to_string()
        }
    }

    fn service_name(resource: &Resource) -> String {
        resource
            .get(attr::SERVICE_NAME)
            .map(|v| v.as_str().into_owned())
            .unwrap_or_default()
    }

    /// An edge tracer recording in memory what `head` decides to (a ratio,
    /// or a [`HeadSampler`](encore_telemetry::HeadSampler)), capturing
    /// payloads, request durations too.
    pub(crate) fn tracer(
        head: impl Into<encore_telemetry::HeadSampler>,
    ) -> (EdgeTracer, Arc<Recorded>) {
        tracer_of(Default::default(), head)
    }

    /// [`tracer`], of a hop whose resource is `resource`: an environment's.
    pub(crate) fn tracer_of(
        resource: encore_telemetry::ResourceConfig,
        head: impl Into<encore_telemetry::HeadSampler>,
    ) -> (EdgeTracer, Arc<Recorded>) {
        let head = head.into();
        let recorded = Arc::new(Recorded::default());
        let into = Arc::clone(&recorded);
        let meters = Arc::clone(&recorded);
        let tracer = EdgeTracer::new(resource, move |resource| {
            let service = service_name(&resource);
            let (pipeline, exporter) = Pipeline::for_test_with_resource(resource, head.clone());
            into.by_service.lock().unwrap().insert(service, exporter);
            pipeline
        })
        .with_meters(move |resource| {
            let provider = MeterProvider::new();
            let service = service_name(&resource);
            meters
                .meters
                .lock()
                .unwrap()
                .insert(service, provider.clone());
            provider
        });
        (tracer, recorded)
    }
}
