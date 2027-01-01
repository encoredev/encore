//! `Telemetry`: what a workspace's app has done, read from the store it is
//! kept in.

use connectrpc::{
    ConnectError, RequestContext, Response, ServiceRequest, ServiceResult, ServiceStream,
};
use encore_daemon_api as v3;

use super::workspaces::stored;
use super::{Api, Target, down, relay, status};
use crate::daemon::pb;
use crate::daemon::trace::{self, MetricKind, PointValue};
use crate::daemon::{open_telemetry, open_trace_store, parse_trace_id, workspace};
use v3::__buffa::oneof::metric_value::Value;

/// A stored trace, its spans and logs in the telemetry crate's OTLP types, as
/// this API's typed messages: the two are the same on the wire.
pub(super) fn typed(trace: trace::StoredTrace) -> Result<v3::Trace, ConnectError> {
    use buffa::Message as _;
    use encore_telemetry::otlp::collector as stored;
    use prost::Message as _;
    use v3::otlp::collector::{
        logs::v1::ExportLogsServiceRequest, trace::v1::ExportTraceServiceRequest,
    };

    let spans = stored::trace::v1::ExportTraceServiceRequest {
        resource_spans: trace.resource_spans,
    }
    .encode_to_vec();
    let logs = stored::logs::v1::ExportLogsServiceRequest {
        resource_logs: trace.resource_logs,
    }
    .encode_to_vec();
    let spans = ExportTraceServiceRequest::decode_from_slice(&spans)
        .map_err(|err| ConnectError::internal(format!("decode the trace's spans: {err}")))?;
    let logs = ExportLogsServiceRequest::decode_from_slice(&logs)
        .map_err(|err| ConnectError::internal(format!("decode the trace's logs: {err}")))?;
    Ok(v3::Trace {
        resource_spans: spans.resource_spans,
        resource_logs: logs.resource_logs,
        ..Default::default()
    })
}

#[allow(refining_impl_trait)]
impl v3::Telemetry for Api {
    async fn query(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::QueryEventsRequest>,
    ) -> ServiceResult<v3::QueryEventsResponse> {
        Response::ok(self.telemetry_query(request.to_owned_message()).await?)
    }

    async fn follow(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::FollowEventsRequest>,
    ) -> ServiceResult<ServiceStream<v3::Event>> {
        Ok(Response::stream(
            self.telemetry_follow(request.to_owned_message()).await?,
        ))
    }

    async fn list_traces(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ListTracesRequest>,
    ) -> ServiceResult<v3::ListTracesResponse> {
        Response::ok(
            self.telemetry_list_traces(request.to_owned_message())
                .await?,
        )
    }

    async fn get_trace(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::GetTraceRequest>,
    ) -> ServiceResult<v3::Trace> {
        Response::ok(self.telemetry_get_trace(request.to_owned_message()).await?)
    }

    async fn list_metrics(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ListMetricsRequest>,
    ) -> ServiceResult<v3::ListMetricsResponse> {
        Response::ok(
            self.telemetry_list_metrics(request.to_owned_message())
                .await?,
        )
    }

    async fn get_metric(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::GetMetricRequest>,
    ) -> ServiceResult<v3::GetMetricResponse> {
        Response::ok(
            self.telemetry_get_metric(request.to_owned_message())
                .await?,
        )
    }

    async fn list_attributes(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ListAttributesRequest>,
    ) -> ServiceResult<v3::ListAttributesResponse> {
        Response::ok(
            self.telemetry_list_attributes(request.to_owned_message())
                .await?,
        )
    }

    async fn get_attribute(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::GetAttributeRequest>,
    ) -> ServiceResult<v3::GetAttributeResponse> {
        Response::ok(
            self.telemetry_get_attribute(request.to_owned_message())
                .await?,
        )
    }

    async fn clear(
        &self,
        _ctx: RequestContext,
        request: ServiceRequest<'_, v3::ClearTelemetryRequest>,
    ) -> ServiceResult<v3::ClearTelemetryResponse> {
        let request = request.to_owned_message();
        let target = self.target(&request.workspace)?;
        clear(&target).await?;
        Response::ok(v3::ClearTelemetryResponse::default())
    }
}

/// The handlers' work, for callers in the daemon that are not clients of
/// the API over the wire: the MCP server.
impl Api {
    pub(crate) async fn telemetry_query(
        &self,
        request: v3::QueryEventsRequest,
    ) -> Result<v3::QueryEventsResponse, ConnectError> {
        let target = self.target(&request.workspace)?;
        let read = workspace::query::read_history(
            &pb::QueryLogsRequest {
                app_root: target.root(),
                namespace: target.namespace.clone(),
                filter: request.filter.as_option().map(down),
                after: request.after,
                before: request.before,
                since_unix_ms: request.since_unix_ms,
                limit: request.limit,
                newest: request.newest,
                run: request.session,
            },
            target.test_session,
        )
        .await
        .map_err(status)?;
        Ok(v3::QueryEventsResponse {
            events: read.entries.iter().filter_map(stored).collect(),
            cursor: read.cursor,
            first: read.first,
            truncated: read.truncated,
            older: read.older,
            ..Default::default()
        })
    }

    pub(crate) async fn telemetry_follow(
        &self,
        request: v3::FollowEventsRequest,
    ) -> Result<ServiceStream<v3::Event>, ConnectError> {
        let target = self.target(&request.workspace)?;
        let (store, checkout) = open_telemetry(
            &target.root(),
            target.namespace.as_deref(),
            target.test_session,
        )
        .await
        .map_err(status)?;
        let following = workspace::query::follow(
            store,
            checkout,
            request.cursor,
            request.filter.as_option().map(down),
            self.daemon.shutdown.clone(),
        )
        .map_err(status)?;
        Ok(relay(
            tokio_stream::wrappers::ReceiverStream::new(following),
            |entry| stored(&entry),
        ))
    }

    pub(crate) async fn telemetry_list_traces(
        &self,
        request: v3::ListTracesRequest,
    ) -> Result<v3::ListTracesResponse, ConnectError> {
        let target = self.target(&request.workspace)?;
        let before = match request.before.as_str() {
            "" => None,
            cursor => Some(
                cursor
                    .parse::<trace::TraceCursor>()
                    .map_err(|e| ConnectError::invalid_argument(e.to_string()))?,
            ),
        };
        let asked = request.filter.as_option().cloned().unwrap_or_default();
        let filter = trace::TraceFilter {
            service: set(asked.service),
            routes: asked.routes,
            errors_only: asked.errors_only,
            min_duration_nanos: Some(asked.min_duration_nanos).filter(|&d| d > 0),
            trace_id: set(asked.trace_id),
            attributes: asked
                .attributes
                .into_iter()
                .map(|a| (a.key, a.value))
                .collect(),
            since_unix_nanos: None,
        };
        // This checkout's, as its logs are, unless another namespace was
        // asked for.
        let (store, checkout) = open_telemetry(
            &target.root(),
            target.namespace.as_deref(),
            target.test_session,
        )
        .await
        .map_err(status)?;
        let limit = request.limit;
        let page = tokio::task::spawn_blocking(move || {
            store.list_traces(&trace::TraceQuery {
                limit,
                workspace: checkout.as_deref(),
                filter,
                before,
            })
        })
        .await
        .map_err(|e| ConnectError::internal(e.to_string()))?
        .map_err(|e| ConnectError::internal(format!("list traces: {e}")))?;
        Ok(v3::ListTracesResponse {
            traces: page
                .traces
                .into_iter()
                .map(|row| v3::TraceSummary {
                    trace_id: row.trace_id.to_string(),
                    root_name: Some(row.root_name),
                    started_at_unix_nanos: row.started_at_unix_nanos,
                    duration_nanos: row.duration_nanos,
                    is_error: row.is_error,
                    span_count: row.span_count,
                    service_name: Some(row.service_name),
                    log_count: row.log_count,
                    payload_count: row.payload_count,
                    status_code: row.status_code,
                    route: row.route,
                    kind: trace_kind(row.kind).into(),
                    method: row.method,
                    path: row.path,
                    grpc_status_code: row.grpc_status_code,
                    graphql: row
                        .graphql
                        .map(|g| v3::GraphQLOperation {
                            r#type: g.operation_type,
                            name: g.name,
                            error_count: g.error_count,
                            ..Default::default()
                        })
                        .into(),
                    gateway: row.gateway,
                    caller: row
                        .caller
                        .map(|c| v3::TraceCaller {
                            kind: caller_kind(c.kind).into(),
                            name: c.name,
                            user_agent: c.user_agent,
                            ..Default::default()
                        })
                        .into(),
                    ..Default::default()
                })
                .collect(),
            next_cursor: page.next.map(|c| c.to_string()).unwrap_or_default(),
            ..Default::default()
        })
    }

    pub(crate) async fn telemetry_get_trace(
        &self,
        request: v3::GetTraceRequest,
    ) -> Result<v3::Trace, ConnectError> {
        let target = self.target(&request.workspace)?;
        let trace_id = parse_trace_id(&request.trace_id).ok_or_else(|| {
            ConnectError::invalid_argument(format!("invalid trace id {:?}", request.trace_id))
        })?;
        let store = open_trace_store(
            &target.root(),
            target.namespace.as_deref(),
            target.test_session,
        )
        .await
        .map_err(status)?;
        let trace = tokio::task::spawn_blocking(move || store.get_trace(&trace_id))
            .await
            .map_err(|e| ConnectError::internal(e.to_string()))?
            .map_err(|e| ConnectError::internal(format!("read trace: {e}")))?
            .ok_or_else(|| ConnectError::not_found(format!("trace {trace_id} not found")))?;
        typed(trace)
    }

    pub(crate) async fn telemetry_list_metrics(
        &self,
        request: v3::ListMetricsRequest,
    ) -> Result<v3::ListMetricsResponse, ConnectError> {
        let target = self.target(&request.workspace)?;
        let (store, checkout) = open(&target).await?;
        // An app that does not parse declares none.
        let declared = self.parsed(&target).await.ok();
        let app_wide = app_wide(declared.as_ref());
        let names = declared_names(declared.as_ref());
        let window = window(request.since_unix_ms, request.trend_buckets);
        let rows =
            blocking(move || store.list_metrics(checkout.as_deref(), &app_wide, &window)).await?;
        let mut metrics: Vec<v3::MetricSummary> = rows
            .into_iter()
            .map(|row| v3::MetricSummary {
                built_in: built_in(&row.metric.name, &row.scopes, &names),
                metric: Some(descriptor(row.metric, row.services, row.scopes)).into(),
                series_count: row.series_count,
                attributes: row.attributes.into_iter().map(series_attribute).collect(),
                stats: stats(row.stats, &window).into(),
                ..Default::default()
            })
            .collect();
        metrics.extend(declared_without_data(declared.as_ref(), &metrics));
        metrics.sort_by_cached_key(|m| {
            let metric = m.metric.as_option().cloned().unwrap_or_default();
            (metric.name, metric.services)
        });
        Ok(v3::ListMetricsResponse {
            metrics,
            ..Default::default()
        })
    }

    pub(crate) async fn telemetry_get_metric(
        &self,
        request: v3::GetMetricRequest,
    ) -> Result<v3::GetMetricResponse, ConnectError> {
        let target = self.target(&request.workspace)?;
        let (store, checkout) = open(&target).await?;
        let declared = self.parsed(&target).await.ok();
        let window = window(request.since_unix_ms, request.trend_buckets);
        let query = trace::MetricQuery {
            workspace: checkout,
            name: request.name,
            labels: request
                .attributes
                .into_iter()
                .map(|l| (l.key, l.value))
                .collect(),
            window,
            group_by: request.group_by.as_option().map(|g| g.keys.clone()),
            points: request.points,
            app_wide: app_wide(declared.as_ref()),
        };
        let series = blocking(move || store.get_metric(&query)).await?;
        Ok(v3::GetMetricResponse {
            series: series.into_iter().map(|s| series_of(s, &window)).collect(),
            ..Default::default()
        })
    }

    pub(crate) async fn telemetry_list_attributes(
        &self,
        request: v3::ListAttributesRequest,
    ) -> Result<v3::ListAttributesResponse, ConnectError> {
        let target = self.target(&request.workspace)?;
        let (store, checkout) = open(&target).await?;
        let query = trace::AttributeQuery {
            workspace: checkout,
            signal: signal(request.signal)?,
            metric: set(request.metric),
            prefix: set(request.prefix),
            since_unix_nanos: attributes_since(request.since_unix_ms),
            limit: request.limit as usize,
            after: attribute_cursor(&request.after)?,
        };
        let page = blocking(move || store.list_attributes(&query)).await?;
        Ok(v3::ListAttributesResponse {
            keys: page.keys.into_iter().map(attribute_key).collect(),
            next_cursor: page.next.map(|n| n.to_string()).unwrap_or_default(),
            ..Default::default()
        })
    }

    pub(crate) async fn telemetry_get_attribute(
        &self,
        request: v3::GetAttributeRequest,
    ) -> Result<v3::GetAttributeResponse, ConnectError> {
        if request.key.is_empty() {
            return Err(ConnectError::invalid_argument(
                "specify the attribute key to inspect",
            ));
        }
        let target = self.target(&request.workspace)?;
        let (store, checkout) = open(&target).await?;
        let query = trace::AttributeQuery {
            workspace: checkout,
            signal: signal(request.signal)?,
            metric: set(request.metric),
            prefix: set(request.prefix),
            since_unix_nanos: attributes_since(request.since_unix_ms),
            limit: request.limit as usize,
            after: attribute_cursor(&request.after)?,
        };
        let key = request.key;
        let page = blocking(move || store.get_attribute(&query, &key)).await?;
        Ok(v3::GetAttributeResponse {
            key: Some(attribute_key(page.key)).into(),
            next_cursor: page.next.map(|n| n.to_string()).unwrap_or_default(),
            ..Default::default()
        })
    }
}

/// `s`, unless it is empty.
fn set(s: String) -> Option<String> {
    Some(s).filter(|s| !s.is_empty())
}

/// The signal whose attributes a request asks for.
fn signal(signal: buffa::EnumValue<v3::Signal>) -> Result<trace::Signal, ConnectError> {
    use v3::Signal as S;
    match signal.as_known() {
        Some(S::SIGNAL_LOGS) => Ok(trace::Signal::Logs),
        Some(S::SIGNAL_SPANS) => Ok(trace::Signal::Spans),
        Some(S::SIGNAL_METRICS) => Ok(trace::Signal::Metrics),
        _ => Err(ConnectError::invalid_argument(
            "specify which signal to inspect: logs, spans, or metrics",
        )),
    }
}

/// The start of the window attributes are read over: `since_unix_ms`, or
/// the default's.
fn attributes_since(since_unix_ms: Option<u64>) -> u64 {
    since_unix_ms
        .map(|ms| ms.saturating_mul(1_000_000))
        .unwrap_or_else(|| trace::Window::last(DEFAULT_ATTRIBUTES_NANOS, 0).from_unix_nanos)
}

/// The cursor `after` is; `None` for none.
fn attribute_cursor(after: &str) -> Result<Option<trace::AttributeCursor>, ConnectError> {
    if after.is_empty() {
        return Ok(None);
    }
    after
        .parse()
        .map(Some)
        .map_err(|err: trace::InvalidAttributeCursor| {
            ConnectError::invalid_argument(err.to_string())
        })
}

/// A key the store found, as the API has it.
fn attribute_key(row: trace::AttributeKeyRow) -> v3::AttributeKey {
    v3::AttributeKey {
        key: row.key,
        scopes: row.scopes.iter().map(|s| s.as_str().to_string()).collect(),
        count: row.count,
        distinct: row.distinct,
        values: row
            .values
            .into_iter()
            .map(|(value, count)| v3::AttributeValue {
                value,
                count,
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

/// The window attributes are listed over when none is asked for.
const DEFAULT_ATTRIBUTES_NANOS: u64 = 60 * 60 * 1_000_000_000;

/// Discards what the checkout `target` keeps in its store: its logs, traces
/// and metrics. Other checkouts that share the infra namespace share the store,
/// and keep theirs. An app with no store has nothing to discard, and is not
/// given one for the asking.
async fn clear(target: &Target) -> Result<(), ConnectError> {
    let cluster =
        crate::daemon::cluster_id_with_namespace(&target.app_root, target.namespace.as_deref());
    let path = match target.test_session {
        false => crate::daemon::run::resources::trace_db_path_for(&cluster),
        true => crate::daemon::run::resources::test_trace_db_path(&cluster),
    };
    if !path.exists() {
        return Ok(());
    }
    let store = crate::daemon::open_trace_store(
        &target.root(),
        target.namespace.as_deref(),
        target.test_session,
    )
    .await
    .map_err(status)?;
    // Named as its records name it (see the workspace's hub).
    let workspace = crate::daemon::workspace::WorkspaceId::resolve(&target.app_root).worktree;
    tokio::task::spawn_blocking(move || store.clear(&workspace))
        .await
        .map_err(|err| ConnectError::internal(err.to_string()))?
        .map_err(|err| ConnectError::internal(format!("clear the telemetry store: {err}")))
}

/// The store `target` reads, and the checkout whose data to read in it: its
/// own, unless another namespace was asked for.
async fn open(target: &Target) -> Result<(trace::TraceStore, Option<String>), ConnectError> {
    crate::daemon::open_telemetry(
        &target.root(),
        target.namespace.as_deref(),
        target.test_session,
    )
    .await
    .map_err(status)
}

/// Runs a read of the store off the async runtime.
async fn blocking<T: Send + 'static>(
    read: impl FnOnce() -> Result<T, trace::TraceStoreError> + Send + 'static,
) -> Result<T, ConnectError> {
    tokio::task::spawn_blocking(read)
        .await
        .map_err(|err| ConnectError::internal(err.to_string()))?
        .map_err(|err| ConnectError::internal(format!("read the telemetry store: {err}")))
}

/// The names of the shared and global metrics `app` declares: those merged
/// across the services recording them.
fn app_wide(app: Option<&encore_parser::AppProto>) -> std::collections::BTreeSet<String> {
    use encore_lib::metapb::metric::Scope;
    let Some(resources) = app.and_then(|app| app.data.resources.as_ref()) else {
        return Default::default();
    };
    resources
        .metrics
        .values()
        .filter(|m| matches!(m.scope, Some(Scope::Shared(_) | Scope::Global(_))))
        .map(|m| m.name.clone())
        .collect()
}

/// The window stats are over when none is asked for.
const DEFAULT_WINDOW_NANOS: u64 = 5 * 60 * 1_000_000_000;

/// The window from `since_unix_ms`, or the default's start, to now.
fn window(since_unix_ms: Option<u64>, buckets: u32) -> trace::Window {
    let mut window = trace::Window::last(DEFAULT_WINDOW_NANOS, buckets);
    if let Some(ms) = since_unix_ms {
        window.from_unix_nanos = ms.saturating_mul(1_000_000);
    }
    window
}

/// The exported names of every Encore metric `app` declares.
fn declared_names(app: Option<&encore_parser::AppProto>) -> std::collections::BTreeSet<String> {
    app.and_then(|app| app.data.resources.as_ref())
        .map(|resources| resources.metrics.values().map(|m| m.name.clone()).collect())
        .unwrap_or_default()
}

/// Whether every scope of `name` is Encore-owned and not an app declaration.
fn built_in(name: &str, scopes: &[String], declared: &std::collections::BTreeSet<String>) -> bool {
    !scopes.is_empty()
        && scopes.iter().all(|scope| {
            if trace::is_encore_scope(scope) {
                !declared.contains(name)
            } else {
                matches!(
                    scope.as_str(),
                    encore_telemetry::scope::GATEWAY_EDGE
                        | encore_telemetry::scope::PLATFORM_GATEWAY
                        | encore_telemetry::scope::PLATFORM_SUPERVISOR
                ) || scope.starts_with("encore-")
            }
        })
}

/// A label a listed metric's series are told apart by, counting series.
fn series_attribute(a: trace::SeriesAttribute) -> v3::AttributeKey {
    v3::AttributeKey {
        key: a.key,
        count: a.series,
        distinct: a.distinct,
        values: a
            .values
            .into_iter()
            .map(|(value, count)| v3::AttributeValue {
                value,
                count,
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

/// The Encore metrics `app` declares that `listed` has no data of, each as a
/// metric with no series.
fn declared_without_data(
    app: Option<&encore_parser::AppProto>,
    listed: &[v3::MetricSummary],
) -> Vec<v3::MetricSummary> {
    use encore_lib::metapb::metric::{Kind, Scope};
    let Some(resources) = app.and_then(|app| app.data.resources.as_ref()) else {
        return Vec::new();
    };
    resources
        .metrics
        .values()
        .filter(|declared| {
            !listed.iter().any(|m| {
                m.metric.as_option().is_some_and(|m| {
                    m.name == declared.name && m.scopes.iter().any(|s| trace::is_encore_scope(s))
                })
            })
        })
        .map(|declared| {
            let (kind, monotonic) = match declared.kind {
                Some(Kind::Counter(_)) => (v3::MetricKind::METRIC_KIND_SUM, true),
                Some(Kind::UpDownCounter(_)) => (v3::MetricKind::METRIC_KIND_SUM, false),
                Some(Kind::Histogram(_)) => (v3::MetricKind::METRIC_KIND_HISTOGRAM, false),
                Some(Kind::Gauge(_)) | None => (v3::MetricKind::METRIC_KIND_GAUGE, false),
            };
            let services = match &declared.scope {
                Some(Scope::Service(s)) => vec![s.service.clone()],
                _ => Vec::new(),
            };
            v3::MetricSummary {
                metric: Some(v3::MetricDescriptor {
                    scope: trace::ENCORE_SCOPE.into(),
                    scopes: vec![trace::ENCORE_SCOPE.into()],
                    name: declared.name.clone(),
                    kind: kind.into(),
                    unit: declared.unit.clone().unwrap_or_default(),
                    description: declared.description.clone().unwrap_or_default(),
                    monotonic,
                    services,
                    ..Default::default()
                })
                .into(),
                ..Default::default()
            }
        })
        .collect()
}

fn descriptor(
    metric: trace::MetricDescriptor,
    services: Vec<String>,
    scopes: Vec<String>,
) -> v3::MetricDescriptor {
    let kind = match metric.kind {
        MetricKind::Gauge => v3::MetricKind::METRIC_KIND_GAUGE,
        MetricKind::Sum => v3::MetricKind::METRIC_KIND_SUM,
        MetricKind::Histogram => v3::MetricKind::METRIC_KIND_HISTOGRAM,
        MetricKind::ExponentialHistogram => v3::MetricKind::METRIC_KIND_EXPONENTIAL_HISTOGRAM,
        MetricKind::Summary => v3::MetricKind::METRIC_KIND_SUMMARY,
    };
    v3::MetricDescriptor {
        service: metric.service,
        scope: metric.scope,
        name: metric.name,
        kind: kind.into(),
        unit: metric.unit,
        description: metric.description,
        // OTLP's values.
        temporality: buffa::EnumValue::from(metric.temporality),
        monotonic: metric.monotonic,
        services,
        scopes,
        ..Default::default()
    }
}

fn value(value: PointValue) -> v3::MetricValue {
    v3::MetricValue {
        value: Some(match value {
            PointValue::Number(n) => Value::Number(n),
            PointValue::Distribution(d) => Value::from(distribution(d)),
        }),
        ..Default::default()
    }
}

fn distribution(d: trace::Distribution) -> v3::Distribution {
    v3::Distribution {
        count: d.count,
        sum: d.sum,
        min: d.min,
        max: d.max,
        p50: d.quantile(0.5),
        p95: d.quantile(0.95),
        p99: d.quantile(0.99),
        ..Default::default()
    }
}

/// `stats` over `window` as the API has them, a count per span a rate, the
/// rate over the part of the window points are kept for; `None` with no
/// value in it.
fn stats(stats: trace::WindowStats, window: &trace::Window) -> Option<v3::MetricStats> {
    let kept = window.kept_secs();
    let per_sec = |n: f64| if kept > 0.0 { Some(n / kept) } else { None };
    let span = window.secs() / window.buckets.max(1) as f64;
    let adds = stats.increase.is_some() || stats.distribution.is_some();
    if !adds && stats.last.is_none() {
        return None;
    }
    let count = stats.distribution.as_ref().map(|d| d.count as f64);
    Some(v3::MetricStats {
        increase: stats.increase,
        rate: stats.increase.or(count).and_then(per_sec),
        last: stats.last,
        min: stats.min,
        max: stats.max,
        distribution: stats
            .distribution
            .map(|d| {
                // The window's measurements' bounds, rather than the
                // cumulative minimum and maximum.
                let (min, max) = (d.quantile(0.0), d.quantile(1.0));
                let mut value = distribution(d);
                value.min = min;
                value.max = max;
                value
            })
            .into(),
        trend: stats
            .trend
            .into_iter()
            .map(|n| if adds && span > 0.0 { n / span } else { n })
            .collect(),
        trace_id: hex(stats.exemplar.and_then(|e| e.trace_id)),
        ..Default::default()
    })
}

fn hex(id: Option<Vec<u8>>) -> String {
    id.map(|id| id.iter().map(|b| format!("{b:02x}")).collect())
        .unwrap_or_default()
}

fn series_of(series: trace::SeriesRow, window: &trace::Window) -> v3::MetricSeries {
    v3::MetricSeries {
        metric: Some(descriptor(series.metric, series.services, series.scopes)).into(),
        stats: stats(series.stats, window).into(),
        attributes: series
            .labels
            .into_iter()
            .map(|(key, value)| v3::Attribute {
                key,
                value,
                ..Default::default()
            })
            .collect(),
        points: series
            .points
            .into_iter()
            .map(|point| v3::MetricPoint {
                start_unix_nanos: point.start_unix_nanos,
                time_unix_nanos: point.time_unix_nanos,
                value: point.value.map(value).into(),
                exemplars: point
                    .exemplars
                    .into_iter()
                    .map(|e| v3::MetricExemplar {
                        time_unix_nanos: e.time_unix_nanos,
                        value: e.value,
                        trace_id: hex(e.trace_id),
                        span_id: hex(e.span_id),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

/// `kind` as the daemon's API says it.
fn caller_kind(kind: trace::CallerKind) -> v3::TraceCallerKind {
    match kind {
        trace::CallerKind::External => v3::TraceCallerKind::TRACE_CALLER_KIND_EXTERNAL,
        trace::CallerKind::Dashboard => v3::TraceCallerKind::TRACE_CALLER_KIND_DASHBOARD,
        trace::CallerKind::Mcp => v3::TraceCallerKind::TRACE_CALLER_KIND_MCP,
        trace::CallerKind::Cli => v3::TraceCallerKind::TRACE_CALLER_KIND_CLI,
    }
}

/// `kind` as the daemon's API says it.
fn trace_kind(kind: trace::TraceKind) -> v3::TraceKind {
    match kind {
        trace::TraceKind::Unspecified => v3::TraceKind::TRACE_KIND_UNSPECIFIED,
        trace::TraceKind::Http => v3::TraceKind::TRACE_KIND_HTTP,
        trace::TraceKind::Grpc => v3::TraceKind::TRACE_KIND_GRPC,
        trace::TraceKind::Graphql => v3::TraceKind::TRACE_KIND_GRAPHQL,
        trace::TraceKind::Pubsub => v3::TraceKind::TRACE_KIND_PUBSUB,
    }
}

#[cfg(test)]
mod tests {
    use super::{built_in, series_of, stats, window};
    use crate::daemon::trace;

    #[test]
    fn a_series_carries_its_attributes() {
        let pair = |k: &str, v: &str| (k.to_string(), v.to_string());
        let series = trace::SeriesRow {
            metric: trace::MetricDescriptor {
                service: String::new(),
                scope: String::new(),
                name: "orders".into(),
                kind: trace::MetricKind::Sum,
                temporality: 2,
                monotonic: true,
                unit: String::new(),
                description: String::new(),
            },
            services: vec!["billing".into(), "orders".into()],
            scopes: vec!["encore".into(), "shop".into()],
            labels: vec![
                pair("otel.scope.name", "shop"),
                pair("service.name", "orders"),
            ],
            stats: Default::default(),
            points: Vec::new(),
        };
        let series = series_of(series, &window(None, 0));
        let attributes: Vec<_> = series
            .attributes
            .iter()
            .map(|l| (l.key.as_str(), l.value.as_str()))
            .collect();
        assert_eq!(
            attributes,
            [("otel.scope.name", "shop"), ("service.name", "orders")]
        );
        let metric = series.metric.as_option().unwrap();
        assert_eq!(metric.services, ["billing", "orders"]);
        assert_eq!(metric.scopes, ["encore", "shop"]);
    }

    #[test]
    fn a_rate_is_over_the_window_the_store_keeps() {
        const HOUR: u64 = 3600 * 1_000_000_000;
        let to = 10 * HOUR;
        let stats = |from| {
            let window = trace::Window {
                from_unix_nanos: from,
                to_unix_nanos: to,
                buckets: 0,
            };
            let increase = trace::WindowStats {
                increase: Some(3600.0),
                ..Default::default()
            };
            stats(increase, &window).unwrap().rate
        };
        assert_eq!(stats(to - 2 * HOUR), Some(1.0));
        assert_eq!(stats(to - HOUR / 2), Some(2.0));
    }

    #[test]
    fn a_trend_has_at_most_200_spans() {
        assert_eq!(window(None, u32::MAX).buckets, 200);
        assert_eq!(window(None, 10).buckets, 10);
    }

    #[test]
    fn a_metric_is_built_in_when_each_of_its_scopes_is_the_runtimes() {
        let scopes = |names: &[&str]| names.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let declared = ["placed".to_string()].into();
        let built_in = |name, names: &[&str]| built_in(name, &scopes(names), &declared);
        assert!(built_in("db.client.operation.duration", &["encore"]));
        assert!(built_in(
            "http.server.request.duration",
            &["encore", "encore-gateway"]
        ));
        assert!(built_in(
            "db.client.operation.duration",
            &["encore.runtime", "encore.sdk"]
        ));
        assert!(built_in(
            "http.server.request.duration",
            &["encore.gateway.edge", "encore.platform.gateway"]
        ));
        assert!(built_in(
            "encore.process.cpu.time",
            &["encore.platform.supervisor"]
        ));
        // The app records it too.
        assert!(!built_in(
            "http.server.request.duration",
            &["app", "encore-gateway"]
        ));
        // Declared by the app.
        assert!(!built_in("placed", &["encore"]));
        assert!(!built_in("placed", &["encore.sdk"]));
        assert!(!built_in("other", &["encorex"]));
        assert!(!built_in("other", &[]));
    }
}
