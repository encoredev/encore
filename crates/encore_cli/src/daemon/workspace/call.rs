//! Calling an app on a client's behalf: `Workspaces.Call`, and the MCP
//! server's `call` tool.
//!
//! A call goes the way any request does — to the app's service proxy, or to one
//! of its gateways — so it is held while a cold service starts, it is traced,
//! and it shows in every attached client's feed like any other request. What
//! the caller gets on top of the response is what a person would go looking for
//! next: the request's entry in the feed, with the lines it logged and the
//! calls and cold starts under it.
//!
//! The caller needs no ceremony. An app that is not open is opened; a service
//! that is not running is started by the request itself.

use std::collections::BTreeMap;
use std::hash::{BuildHasher, Hasher};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tonic::Status;

use super::codec::{self, id_hex};
use super::{Registry, Workspace, query};
use crate::daemon::pb::{self, run_message::Msg};
use crate::daemon::run;
use crate::daemon::trace::{LogQuery, TraceStore, now_nanos};
use encore_gateway::edge::redact_query;
use encore_telemetry::otlp::common::v1::{InstrumentationScope, any_value::Value};
use encore_telemetry::otlp::items::{Item, Origin, SpanItem};
use encore_telemetry::otlp::trace::v1::{Span, Status as SpanStatus, span::SpanKind, status};
use encore_telemetry::{Resource, ResourceConfig, scope, semconv::attr};

/// How long a call may take when it does not say.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

/// How long to wait, after the response, for the proxy to report the request
/// as ended. The proxy reports it once the response is written, which is a
/// moment after the caller has read it.
const SETTLE: Duration = Duration::from_millis(1500);

/// How long to wait, after the response, for the request to show up at all.
/// The proxy reports a request as started before it forwards it, so one that
/// has not shown by now never reached the proxy — a gateway turned it away.
const APPEAR: Duration = Duration::from_millis(250);

/// How many records of the request's entry are returned, at most.
const MAX_ENTRIES: u32 = 500;

/// A random id of `N` bytes, as hex. Not all zeroes, which W3C trace context
/// reads as "no id".
pub(super) fn random_hex<const N: usize>() -> String {
    id_hex(&random_bytes::<N>())
}

/// A random id of `N` bytes, not all zeroes.
fn random_bytes<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    for chunk in bytes.chunks_mut(8) {
        // Each `RandomState` is seeded from the OS, which is all the
        // randomness an id for a local trace needs.
        let word = std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish()
            .to_ne_bytes();
        chunk.copy_from_slice(&word[..chunk.len()]);
    }
    if bytes.iter().all(|b| *b == 0) {
        bytes[N - 1] = 1;
    }
    bytes
}

/// The client name the dashboard calls with.
const DASHBOARD_CLIENT: &str = "dashboard";

/// The client name of a call for an MCP client, named `name` when it gave
/// its name.
pub fn mcp_client(name: Option<&str>) -> String {
    match name {
        Some(name) => format!("mcp ({name})"),
        None => "mcp".to_string(),
    }
}

/// What made a call, read off its client name: the dashboard, an MCP client
/// ([`mcp_client`]), else the CLI or another client of the daemon's API.
/// Returns its `encore.call.client.kind` and its `encore.call.client.name`,
/// empty for the dashboard and an MCP client that gave no name.
fn client_of(client: &str) -> (&'static str, &str) {
    use encore_telemetry::semconv::value::encore_call_client_kind as kind;
    if client == DASHBOARD_CLIENT {
        return (kind::DASHBOARD, "");
    }
    if client == "mcp" {
        return (kind::MCP, "");
    }
    if let Some(name) = client
        .strip_prefix("mcp (")
        .and_then(|n| n.strip_suffix(')'))
    {
        return (kind::MCP, name);
    }
    (kind::CLI, client)
}

/// The span of a call: the `CLIENT` span its trace is rooted at, whose
/// context the request carries, so that the trace has an id known up front
/// and every span in it its parent. Named `call {method} {path}`, with the
/// standard HTTP client attributes, its query redacted as the gateway's
/// are, and what it was made for ([`client_of`]), under the daemon's
/// resource in `encore.runtime`. A 4xx, 5xx or failed request is an error.
pub(super) struct CallSpan {
    span: Span,
    resource: ResourceConfig,
}

impl CallSpan {
    /// Starts the span of a `method` request to `url`, made for `client`.
    pub(super) fn start(method: &reqwest::Method, url: &str, client: &str) -> Self {
        let parsed = reqwest::Url::parse(url).ok();
        let path = parsed
            .as_ref()
            .map_or_else(String::new, |url| match url.query() {
                Some(query) => format!("{}?{query}", url.path()),
                None => url.path().to_string(),
            });
        let path = redact_query(&path);
        let mut attributes = vec![
            codec::attr(
                attr::HTTP_REQUEST_METHOD,
                Value::StringValue(method.to_string()),
            ),
            codec::attr(
                attr::URL_FULL,
                Value::StringValue(redact_query(url).into_owned()),
            ),
        ];
        let (kind, name) = client_of(client);
        attributes.push(codec::attr(
            attr::ENCORE_CALL_CLIENT_KIND,
            Value::StringValue(kind.to_string()),
        ));
        if !name.is_empty() {
            attributes.push(codec::attr(
                attr::ENCORE_CALL_CLIENT_NAME,
                Value::StringValue(name.to_string()),
            ));
        }
        if let Some(url) = &parsed {
            if let Some(host) = url.host_str() {
                attributes.push(codec::attr(
                    attr::SERVER_ADDRESS,
                    Value::StringValue(host.to_string()),
                ));
            }
            if let Some(port) = url.port_or_known_default() {
                attributes.push(codec::attr(attr::SERVER_PORT, Value::IntValue(port.into())));
            }
        }
        CallSpan {
            span: Span {
                trace_id: random_bytes::<16>().to_vec(),
                span_id: random_bytes::<8>().to_vec(),
                name: format!("call {method} {path}"),
                kind: SpanKind::Client as i32,
                start_time_unix_nano: now_nanos(),
                attributes,
                ..Default::default()
            },
            resource: crate::daemon::telemetry_resource(),
        }
    }

    /// Attributes the call to the daemon in this run's app and environment.
    fn for_workspace(mut self, workspace: &Workspace, service: &str) -> Self {
        use encore_telemetry::semconv::value::encore_env_type;

        let (env_name, env_type) = match workspace.id.mode {
            run::Mode::Run => ("local", encore_env_type::DEVELOPMENT),
            run::Mode::Test => ("test", encore_env_type::TEST),
        };
        self.resource.app_slug = run::namespace::app_dir_name(&workspace.id.app_root);
        self.resource.env_name = env_name.into();
        self.resource.env_type = env_type.into();
        self.resource.deploy_id = "local".into();
        if !service.is_empty() {
            self.span.attributes.push(codec::attr(
                attr::ENCORE_TARGET_SERVICE_NAME,
                Value::StringValue(service.into()),
            ));
        }
        self
    }

    /// Its trace's id, as hex.
    pub(super) fn trace_id(&self) -> String {
        id_hex(&self.span.trace_id)
    }

    /// The `traceparent` naming it, sampled.
    pub(super) fn traceparent(&self) -> String {
        format!(
            "00-{}-{}-01",
            id_hex(&self.span.trace_id),
            id_hex(&self.span.span_id)
        )
    }

    /// Ends the span with the response's `status`, or the kind of error the
    /// request failed with and why, and stores it in `store` for `checkout`.
    pub(super) async fn end(
        mut self,
        store: &TraceStore,
        checkout: &str,
        outcome: Result<u16, (&str, String)>,
    ) {
        let span = &mut self.span;
        span.end_time_unix_nano = now_nanos().max(span.start_time_unix_nano);
        let failure = match outcome {
            Ok(code) => {
                span.attributes.push(codec::attr(
                    attr::HTTP_RESPONSE_STATUS_CODE,
                    Value::IntValue(code.into()),
                ));
                (code >= 400).then(|| (code.to_string(), String::new()))
            }
            Err((kind, why)) => Some((kind.to_string(), why)),
        };
        if let Some((kind, message)) = failure {
            span.attributes
                .push(codec::attr(attr::ERROR_TYPE, Value::StringValue(kind)));
            span.status = Some(SpanStatus {
                code: status::StatusCode::Error as i32,
                message,
            });
        }
        let origin = Arc::new(Origin::new(
            Some(Resource::new(&self.resource).to_otlp()),
            String::new(),
            Some(InstrumentationScope {
                name: scope::RUNTIME.into(),
                ..Default::default()
            }),
            String::new(),
        ));
        let Some(item) = SpanItem::new(origin, self.span) else {
            return;
        };
        let (store, checkout) = (store.clone(), checkout.to_string());
        let stored =
            tokio::task::spawn_blocking(move || store.insert_for(&checkout, &[Item::Span(item)]))
                .await;
        if let Ok(Err(err)) = stored {
            tracing::warn!(error = %err, "telemetry store: could not write a call's span");
        }
    }
}

/// Why the app can't be used: the errors its run reported since it was
/// opened, which is where a parse error or a failed start is explained.
pub async fn why_closed(workspace: &Workspace) -> String {
    let store = workspace.store().clone();
    let query = LogQuery {
        workspace: Some(workspace.hub().workspace().to_string()),
        after: Some(workspace.opened_cursor()),
        min_severity: codec::severity(pb::RunLogLevel::Error),
        limit: 20,
        ..Default::default()
    };
    let rows = tokio::task::spawn_blocking(move || store.query_logs(&query))
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    let mut said: Vec<String> = rows
        .iter()
        .filter_map(codec::decode)
        .filter_map(|msg| match msg.msg? {
            Msg::Diagnostic(d) if !d.rendered.is_empty() => Some(d.rendered),
            Msg::Diagnostic(d) => Some(d.summary),
            Msg::Problem(p) => Some(format!("{}\n{}", p.summary, p.detail)),
            Msg::Output(o) if !o.stderr.is_empty() => {
                Some(String::from_utf8_lossy(&o.stderr).trim_end().to_string())
            }
            _ => None,
        })
        .map(|text| super::plain(&text))
        .collect();
    said.dedup();
    match said.is_empty() {
        true => "the app did not start".to_string(),
        false => format!("the app did not start:\n{}", said.join("\n")),
    }
}

/// Asks for a rebuild of whatever is stale and waits for the new builds to
/// take over, or to fail. Returns the services still on an older build
/// afterwards: the ones whose build failed, or had not finished by `deadline`.
pub async fn rebuild_and_wait(workspace: &Workspace, deadline: Instant) -> Vec<String> {
    let Some(rebuilding) = workspace.control().rebuild(Vec::new()).await else {
        return Vec::new();
    };
    match tokio::time::timeout_at(deadline.into(), rebuilding.outcome).await {
        Ok(Ok(failed)) => failed,
        // The run ended: nothing is running, on any build.
        Ok(Err(_)) => Vec::new(),
        // Out of time: what was being built may not have taken over.
        Err(_) => rebuilding.started,
    }
}

/// Carries out a `Call`.
pub async fn call(
    registry: &Arc<Registry>,
    req: pb::CallRequest,
) -> Result<pb::CallResponse, Status> {
    if !req.path.starts_with('/') {
        return Err(Status::invalid_argument(format!(
            "the path {:?} must start with '/'",
            req.path
        )));
    }
    let method = match req.method.as_str() {
        "" => reqwest::Method::GET,
        method => reqwest::Method::from_bytes(method.to_ascii_uppercase().as_bytes())
            .map_err(|_| Status::invalid_argument(format!("invalid method {method:?}")))?,
    };
    let timeout = match req.timeout_seconds {
        0 => DEFAULT_TIMEOUT,
        secs => Duration::from_secs(secs.into()),
    };
    let began = Instant::now();
    let deadline = began + timeout;

    let app_root = std::path::PathBuf::from(&req.app_root);
    let name = match req.client.as_str() {
        "" => "call",
        name => name,
    };
    let (workspace, client) = attach_caller(registry, &app_root, &req.environ, name).await?;
    let result = send(&workspace, &req, method, deadline).await;
    workspace.detach(client).await;
    let mut response = result?;
    response.duration_ms = began.elapsed().as_millis() as u64;
    Ok(response)
}

/// Makes the request `req` asks for of the open session `workspace`, as
/// [`call`] does, but never opening one: a session that has closed is an
/// error. `req.method` is a method's name, `req.client` the caller's.
pub(super) async fn call_open(
    registry: &Registry,
    workspace: &Workspace,
    req: pb::CallRequest,
    method: reqwest::Method,
    timeout: Duration,
) -> Result<pb::CallResponse, Status> {
    let began = Instant::now();
    let client = attach_to(registry, workspace, &req.environ, &req.client).await?;
    let result = send(workspace, &req, method, began + timeout).await;
    workspace.detach(client).await;
    let mut response = result?;
    response.duration_ms = began.elapsed().as_millis() as u64;
    Ok(response)
}

/// Opens the app if it is not, and attaches a caller to it named `name`.
/// Returns the workspace and the caller's client id, which the caller detaches
/// with once its call is done.
///
/// The caller is attached for as long as its call takes: that is what has the
/// source parsed if it changed while nobody was there, and what supplies the
/// environment if the call is what starts the app's first service. It keeps
/// nothing up — the request itself starts what it needs.
pub(super) async fn attach_caller(
    registry: &Arc<Registry>,
    app_root: &Path,
    environ: &[String],
    name: &str,
) -> Result<(Arc<Workspace>, u64), Status> {
    let (workspace, _) = registry.open(app_root).await?;
    let client = attach_to(registry, &workspace, environ, name).await?;
    Ok((workspace, client))
}

/// Attaches a caller named `name` to the open session `workspace`, for as
/// long as its call takes (see [`attach_caller`]). Returns its client id.
async fn attach_to(
    registry: &Registry,
    workspace: &Workspace,
    environ: &[String],
    name: &str,
) -> Result<u64, Status> {
    let env = Arc::new(crate::daemon::app_environment(
        &workspace.id.app_root,
        environ,
    ));
    if workspace.is_closed() {
        return Err(Status::failed_precondition(why_closed(workspace).await));
    }
    if let Some(why) = workspace.unserved().await {
        return Err(Status::failed_precondition(why));
    }
    let client = registry.client_id();
    let attached = workspace
        .attach(
            name,
            run::Attach {
                client,
                service_set: None,
                frontends: false,
                env: Some(env),
                reset: false,
                redact: None,
            },
        )
        .await;
    if attached.is_none() {
        return Err(Status::failed_precondition(why_closed(workspace).await));
    }
    Ok(client)
}

/// The host of `url` if it is a name on the app port (`api.localhost`).
fn named_host(url: &str) -> Option<String> {
    let authority = url.split("://").nth(1)?.split(['/', '?']).next()?;
    let host = authority
        .rsplit_once(':')
        .map_or(authority, |(host, _)| host);
    host.ends_with(".localhost").then(|| host.to_string())
}

async fn send(
    workspace: &Workspace,
    req: &pb::CallRequest,
    method: reqwest::Method,
    deadline: Instant,
) -> Result<pb::CallResponse, Status> {
    let stale = match req.rebuild {
        true => rebuild_and_wait(workspace, deadline).await,
        false => workspace.hub().with_state(|s| s.stale_services().to_vec()),
    };

    // Where the request goes: straight to a service through the app port, or
    // through a gateway as a browser would, by its name on the app port.
    let (url, app_port) = workspace.hub().with_state(|state| {
        let app_port = state.proxy_url().and_then(super::url_addr);
        if !req.service.is_empty() {
            let base = state
                .proxy_url()
                .ok_or_else(|| Status::unavailable("the app's service proxy is not up"))?;
            return Ok((format!("{base}/{}{}", req.service, req.path), app_port));
        }
        let gateways = state
            .gateways()
            .ok_or_else(|| Status::unavailable("the app's gateways are not up"))?;
        // A call naming no gateway goes to the app's only one: an app has no
        // default gateway (parser ADR 0020), so one with several needs a name.
        let name = match req.gateway.as_str() {
            "" if gateways.default_gateway.is_empty() && gateways.urls.len() > 1 => {
                let mut known: Vec<&str> = gateways.urls.keys().map(String::as_str).collect();
                known.sort_unstable();
                return Err(Status::invalid_argument(format!(
                    "this app has multiple gateways; specify one to call (available: {})",
                    known.join(", ")
                )));
            }
            "" => gateways.default_gateway.as_str(),
            name => name,
        };
        let base = gateways.urls.get(name).ok_or_else(|| {
            let mut known: Vec<&str> = gateways.urls.keys().map(String::as_str).collect();
            known.sort_unstable();
            Status::not_found(format!(
                "gateway {name:?} not found (available: {})",
                known.join(", ")
            ))
        })?;
        Ok::<_, Status>((format!("{base}{}", req.path), app_port))
    })?;

    // A trace id of the caller's choosing: the proxy continues a trace it is
    // handed, so the request can be found afterwards by an id known up front.
    let span = CallSpan::start(&method, &url, &req.client).for_workspace(workspace, &req.service);
    let trace_id = span.trace_id();
    let before = workspace.store().cursor();

    let mut client = encore_platform::tls::http_client()
        // The app is on this machine; a proxy in the daemon's environment has
        // no business between them.
        .no_proxy();
    // A name on the app port is the app port's, whether or not the system
    // resolves `*.localhost` (macOS's does only from 26).
    if let (Some(host), Some(addr)) = (named_host(&url), app_port) {
        client = client.resolve(&host, addr);
    }
    let client = client
        .build()
        .map_err(|e| Status::internal(format!("build http client: {e}")))?;
    // A request from outside the app, handed to it as a gateway hands one:
    // with the propagation mark, so the service proxy does not report it as
    // a call between services that lost its context (encore_gateway ADR 0003).
    let carries_context = (req.headers.keys())
        .any(|k| encore_telemetry::propagation::is_context_header(&k.to_ascii_lowercase()));
    let mut request = client
        .request(method, &url)
        .timeout(deadline.saturating_duration_since(Instant::now()))
        .header("traceparent", span.traceparent())
        .header(
            "tracestate",
            encore_telemetry::propagation::with_mark(None, carries_context),
        );
    for (key, value) in &req.headers {
        request = request.header(key, value);
    }
    if !req.body.is_empty() {
        request = request.body(req.body.clone());
    }
    let checkout = workspace.hub().workspace().to_string();
    let (status, header_list, body) =
        exchange(span, workspace.store(), &checkout, &url, request).await?;
    let headers: BTreeMap<String, String> = header_list
        .iter()
        .map(|header| (header.name.clone(), header.value.clone()))
        .collect();

    let caused = caused(workspace.store(), &checkout, &trace_id, before).await;
    Ok(pb::CallResponse {
        status,
        headers: headers.into_iter().collect(),
        body,
        trace_id,
        entry: caused.entry,
        entries: caused.entries,
        cursor: caused.cursor,
        stale,
        duration_ms: 0,
        problems: workspace
            .hub()
            .with_state(|state| state.problems().cloned().collect()),
        header_list,
    })
}

/// Sends `request` to `url`, and ends `span` with how it went, stored in
/// `store` for `checkout`. Returns the response's status, headers and body.
async fn exchange(
    span: CallSpan,
    store: &TraceStore,
    checkout: &str,
    url: &str,
    request: reqwest::RequestBuilder,
) -> Result<(u32, Vec<pb::CallHeader>, Vec<u8>), Status> {
    // What is said of the request: its query redacted, as its span's is.
    let shown = redact_query(url);
    let response = match request.send().await {
        Ok(response) => response,
        Err(err) => {
            let timeout = err.is_timeout();
            let kind = match timeout {
                true => "timeout",
                false => "_OTHER",
            };
            let why = causes(&err.without_url());
            span.end(store, checkout, Err((kind, why.clone()))).await;
            return Err(match timeout {
                true => Status::deadline_exceeded(format!("the call to {shown} timed out")),
                false => Status::unavailable(format!("the call to {shown} failed: {why}")),
            });
        }
    };
    let status = response.status().as_u16() as u32;
    let header_list: Vec<pb::CallHeader> = response
        .headers()
        .iter()
        .map(|(key, value)| pb::CallHeader {
            name: key.to_string(),
            value: String::from_utf8_lossy(value.as_bytes()).into_owned(),
        })
        .collect();
    let body = match response.bytes().await {
        Ok(body) => body.to_vec(),
        Err(err) => {
            let why = format!("read the response from {shown}: {}", err.without_url());
            span.end(store, checkout, Err(("_OTHER", why.clone())))
                .await;
            return Err(Status::unavailable(why));
        }
    };
    span.end(store, checkout, Ok(status as u16)).await;
    Ok((status, header_list, body))
}

/// An error with what caused it, down to the root: reqwest's own message
/// stops at "error sending request", which says nothing of why.
fn causes(err: &dyn std::error::Error) -> String {
    let mut out = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        out.push_str(&format!(": {cause}"));
        source = cause.source();
    }
    out
}

/// What a request caused.
#[derive(Debug, Default)]
struct Caused {
    /// Its entry; empty when it showed up in none.
    entry: String,
    /// The records of its entry.
    entries: Vec<pb::LogEntry>,
    /// The cursor just before its entry's first record, or `before` without
    /// one: what follows it is the request's records and what came after.
    cursor: u64,
}

/// What the request with `trace_id` caused in `checkout`: its entry, and the
/// records of it stored after `before`. Waits a moment for the request to be
/// reported as ended, and returns what there is if it is not.
async fn caused(store: &TraceStore, checkout: &str, trace_id: &str, before: u64) -> Caused {
    let none = || Caused {
        cursor: before,
        ..Default::default()
    };
    let Some(trace) = query::trace_id_bytes(trace_id) else {
        return none();
    };
    let read = |query: LogQuery| {
        let store = store.clone();
        async move {
            tokio::task::spawn_blocking(move || store.query_logs(&query))
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or_default()
        }
    };
    let checkout = Some(checkout.to_string());
    let mut committed = store.subscribe();
    let give_up = Instant::now() + SETTLE;
    let appear_by = Instant::now() + APPEAR;
    loop {
        // The request's start carries the trace id; its entry is how
        // everything else under it is found.
        let starts = read(LogQuery {
            workspace: checkout.clone(),
            after: Some(before),
            trace_id: Some(trace.clone()),
            events: vec![codec::REQUEST_START.to_string()],
            limit: 1,
            ..Default::default()
        })
        .await;
        let entry = starts.first().map(|row| row.entry.clone());
        // Until when there is something to wait for: the request showing up,
        // or, once it has, its end.
        let wake = match entry.filter(|entry| !entry.is_empty()) {
            Some(entry) => {
                // Keep the tail of a long cold start: compiler output can fill
                // the entire window before the application logs or request end.
                let mut rows = read(LogQuery {
                    workspace: checkout.clone(),
                    after: Some(before),
                    entry: Some(entry.clone()),
                    limit: MAX_ENTRIES,
                    newest_first: true,
                    ..Default::default()
                })
                .await;
                rows.reverse();
                // Preserve the request that opened a truncated entry, so the renderer
                // can still attribute the final application events to that request.
                let truncated = rows.len() == MAX_ENTRIES as usize && rows[0].seq > starts[0].seq;
                if truncated {
                    rows[0] = starts[0].clone();
                }
                // The entry is whole once every request in it has ended: the
                // one that opened it, and the calls it made, which are
                // requests too.
                // A truncated tail can contain a child end whose start was omitted.
                // Count request boundaries alone across the entry up to this same
                // snapshot. An entry that exhausts this bound uses the settle timeout.
                let boundaries = if truncated {
                    Some(
                        read(LogQuery {
                            workspace: checkout.clone(),
                            after: Some(before),
                            before: rows.last().map(|row| row.seq + 1),
                            entry: Some(entry.clone()),
                            events: vec![
                                codec::REQUEST_START.to_string(),
                                codec::REQUEST_END.to_string(),
                            ],
                            limit: MAX_ENTRIES + 1,
                            ..Default::default()
                        })
                        .await,
                    )
                } else {
                    None
                };
                let requests = boundaries.as_deref().unwrap_or(&rows);
                let count = |event: &str| {
                    requests
                        .iter()
                        .filter(|row| row.event_name == event)
                        .count()
                };
                let ends = count(codec::REQUEST_END);
                let ended = requests.len() <= MAX_ENTRIES as usize
                    && ends > 0
                    && ends >= count(codec::REQUEST_START);
                if ended || Instant::now() >= give_up {
                    let first = rows.first().map(|row| row.seq);
                    return Caused {
                        entry,
                        entries: rows.iter().filter_map(query::entry).collect(),
                        cursor: first.map_or(before, |seq| seq - 1),
                    };
                }
                give_up
            }
            None if Instant::now() >= appear_by => return none(),
            None => appear_by,
        };
        tokio::select! {
            _ = tokio::time::sleep_until(wake.into()) => {}
            _ = committed.changed() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_hex_of_the_right_length_and_differ() {
        let trace = random_hex::<16>();
        let span = random_hex::<8>();
        assert_eq!(trace.len(), 32);
        assert_eq!(span.len(), 16);
        assert!(trace.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(trace, random_hex::<16>());
        assert!(query::trace_id_bytes(&trace).is_some());
    }

    #[test]
    fn a_calls_span_redacts_what_the_gateways_do_in_its_query() {
        let call = CallSpan::start(
            &reqwest::Method::GET,
            "http://127.0.0.1:4000/files?name=a&sig=secret",
            "dashboard",
        );
        let url = call
            .span
            .attributes
            .iter()
            .find(|kv| kv.key == attr::URL_FULL)
            .and_then(|kv| match kv.value.as_ref()?.value.as_ref()? {
                Value::StringValue(url) => Some(url.as_str()),
                _ => None,
            });
        assert_eq!(url, Some("http://127.0.0.1:4000/files?name=a&sig=REDACTED"));
        assert_eq!(call.span.name, "call GET /files?name=a&sig=REDACTED");
    }

    #[test]
    fn a_calls_span_says_who_it_was_made_for() {
        use encore_telemetry::semconv::value::encore_call_client_kind as kind;
        let client = |client: &str| {
            let call = CallSpan::start(&reqwest::Method::GET, "http://127.0.0.1:4000/", client);
            let text = |key| {
                call.span
                    .attributes
                    .iter()
                    .find(|kv| kv.key == key)
                    .and_then(|kv| match kv.value.as_ref()?.value.as_ref()? {
                        Value::StringValue(s) => Some(s.clone()),
                        _ => None,
                    })
            };
            (
                text(attr::ENCORE_CALL_CLIENT_KIND),
                text(attr::ENCORE_CALL_CLIENT_NAME),
            )
        };
        let some = |s: &str| Some(s.to_string());
        assert_eq!(client("dashboard"), (some(kind::DASHBOARD), None));
        assert_eq!(
            client(&mcp_client(Some("claude-code"))),
            (some(kind::MCP), some("claude-code"))
        );
        assert_eq!(client(&mcp_client(None)), (some(kind::MCP), None));
        assert_eq!(
            client("encore migrate"),
            (some(kind::CLI), some("encore migrate"))
        );
        assert_eq!(client(""), (some(kind::CLI), None));
    }

    /// The status message of a call's span, stored once a GET to `url` has
    /// failed.
    async fn failed_calls_status(url: &str) -> String {
        use encore_telemetry::otlp::items::TraceId;
        let store = TraceStore::in_memory().await.unwrap();
        let span = CallSpan::start(&reqwest::Method::GET, url, "");
        let trace_id = span.trace_id();
        // As `main` does: rustls cannot pick a provider when both are built.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let request = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(url);
        assert!(
            exchange(span, &store, "default", url, request)
                .await
                .is_err()
        );
        let id = TraceId::from_slice(&query::trace_id_bytes(&trace_id).unwrap()).unwrap();
        let trace = store.get_trace(&id).unwrap().unwrap();
        let span = &trace.resource_spans[0].scope_spans[0].spans[0];
        span.status.as_ref().unwrap().message.clone()
    }

    #[tokio::test]
    async fn a_calls_span_redacts_its_query_when_reading_the_response_fails() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = conn.read(&mut buf).await;
            // Fewer bytes than promised, then gone.
            let _ = conn
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\nshort")
                .await;
        });
        let message =
            failed_calls_status(&format!("http://127.0.0.1:{port}/files?name=a&sig=secret")).await;
        assert!(!message.contains("secret"), "{message}");
        assert!(message.contains("sig=REDACTED"), "{message}");
    }

    #[tokio::test]
    async fn a_calls_span_redacts_its_query_when_sending_fails() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let message =
            failed_calls_status(&format!("http://127.0.0.1:{port}/files?name=a&sig=secret")).await;
        assert!(!message.contains("secret"), "{message}");
    }

    #[tokio::test]
    async fn a_calls_trace_has_every_spans_parent() {
        use crate::daemon::trace::TraceQuery;
        use encore_telemetry::otlp::common::v1::InstrumentationScope;
        use encore_telemetry::otlp::items::{Item, Origin, SpanItem, TraceId};
        use encore_telemetry::otlp::trace::v1::span::SpanKind;
        let store = TraceStore::in_memory().await.unwrap();
        let call = CallSpan::start(&reqwest::Method::GET, "http://127.0.0.1:4000/users", "");
        let trace_id = call.trace_id();
        // The gateway continues the trace it is handed, under the span the
        // `traceparent` names.
        let traceparent = call.traceparent();
        let parent: Vec<&str> = traceparent.split('-').collect();
        assert_eq!(parent[1], trace_id);
        let gateway = Arc::new(Origin::new(
            None,
            String::new(),
            Some(InstrumentationScope {
                name: scope::GATEWAY_LEGACY.into(),
                ..Default::default()
            }),
            String::new(),
        ));
        let edge = Span {
            trace_id: query::trace_id_bytes(&trace_id).unwrap(),
            span_id: vec![7; 8],
            parent_span_id: (0..8)
                .map(|i| u8::from_str_radix(&parent[2][i * 2..i * 2 + 2], 16).unwrap())
                .collect(),
            name: "GET /users".into(),
            kind: SpanKind::Server as i32,
            start_time_unix_nano: 1,
            end_time_unix_nano: 2,
            ..Default::default()
        };
        store
            .insert_for(
                "default",
                &[Item::Span(SpanItem::new(gateway, edge).unwrap())],
            )
            .unwrap();
        call.end(&store, "default", Ok(200)).await;

        let id = TraceId::from_slice(&query::trace_id_bytes(&trace_id).unwrap()).unwrap();
        let trace = store.get_trace(&id).unwrap().unwrap();
        let synthetic = trace
            .resource_spans
            .iter()
            .find(|r| r.resource.is_some())
            .unwrap();
        let identity = crate::daemon::telemetry_resource();
        let attrs = &synthetic.resource.as_ref().unwrap().attributes;
        let text = |key| {
            attrs
                .iter()
                .find(|kv| kv.key == key)
                .and_then(|kv| kv.value.as_ref()?.value.as_ref())
        };
        assert_eq!(
            text(attr::SERVICE_NAME),
            Some(&Value::StringValue("encore.daemon".into()))
        );
        assert_eq!(
            text(attr::SERVICE_INSTANCE_ID),
            Some(&Value::StringValue(identity.instance_id))
        );
        assert_eq!(
            synthetic.scope_spans[0].scope.as_ref().unwrap().name,
            "encore.runtime"
        );
        let spans: Vec<&Span> = trace
            .resource_spans
            .iter()
            .flat_map(|rs| &rs.scope_spans)
            .flat_map(|ss| &ss.spans)
            .collect();
        for span in &spans {
            assert!(
                span.parent_span_id.is_empty()
                    || spans.iter().any(|s| s.span_id == span.parent_span_id),
                "{} has its parent {} missing",
                span.name,
                id_hex(&span.parent_span_id)
            );
        }
        let listed = store.list_traces(&TraceQuery::default()).unwrap().traces;
        assert_eq!(listed[0].root_name, "call GET /users");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_workspace_call_shares_the_run_proxys_resource() {
        use crate::daemon::trace::TraceQuery;
        use encore_telemetry::otlp::items::TraceId;

        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let app = tempfile::Builder::new()
            .prefix("encore_call_")
            .tempdir()
            .unwrap();
        let dir = app.path();
        std::fs::write(dir.join("encore.app.json"), "{}").unwrap();
        let service = dir.join("users");
        std::fs::create_dir(&service).unwrap();
        std::fs::write(
            service.join("encore.service.json"),
            r#"{"name":"users","lang":"typescript","dev":{"cmd":["true"]}}"#,
        )
        .unwrap();
        let registry = Registry::for_tests();
        let (workspace, _) = registry.open(dir).await.unwrap();
        let response = call(
            &registry,
            pb::CallRequest {
                app_root: dir.to_string_lossy().into_owned(),
                service: "users".into(),
                path: "/profile".into(),
                client: "dashboard".into(),
                timeout_seconds: 10,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        // The fixture's service exits without listening. The proxy still
        // reports its inbound span, but no handler span is needed.
        assert_eq!(response.status, 502);
        workspace.stop().await;
        let store = workspace.store();
        let id = TraceId::from_slice(&query::trace_id_bytes(&response.trace_id).unwrap()).unwrap();
        let trace = store.get_trace(&id).unwrap().unwrap();
        let listed = store.list_traces(&TraceQuery::default()).unwrap().traces;
        let trace_db = workspace.id.trace_db_path();
        drop(workspace);
        drop(registry);
        let _ = std::fs::remove_dir_all(trace_db.parent().unwrap());
        let spans = || {
            trace.resource_spans.iter().flat_map(|rs| {
                rs.scope_spans.iter().flat_map(move |ss| {
                    ss.spans
                        .iter()
                        .map(move |span| (rs.resource.as_ref(), ss, span))
                })
            })
        };
        let (resource, scope, call) = spans()
            .find(|(_, _, span)| span.parent_span_id.is_empty())
            .unwrap();
        let (proxy_resource, _, _) = spans()
            .find(|(_, _, span)| {
                span.kind() == SpanKind::Server && span.parent_span_id == call.span_id
            })
            .expect("the proxy continues the call's trace");
        assert_eq!(resource, proxy_resource);
        assert_eq!(scope.scope.as_ref().unwrap().name, "encore.runtime");
        assert_eq!(call.kind(), SpanKind::Client);
        let attrs = |key| call.attributes.iter().find(|kv| kv.key == key);
        assert_eq!(
            attrs("encore.target.service.name"),
            Some(&codec::attr(
                "encore.target.service.name",
                Value::StringValue("users".into())
            ))
        );
        assert!(attrs("encore.gateway.name").is_none());
        assert!(attrs("encore.proxy").is_none());

        let row = listed.iter().find(|row| row.trace_id == id).unwrap();
        assert_eq!(row.root_name, "call GET /users/profile");
        assert_eq!(row.service_name, "encore.daemon");
    }

    #[tokio::test]
    async fn a_calls_cursor_is_before_its_first_event() {
        use crate::daemon::trace::NewLog;
        let store = TraceStore::in_memory().await.unwrap();
        let trace_id = random_hex::<16>();
        let line = |event: &str, entry: &str| NewLog {
            workspace: "default".into(),
            time_unix_nanos: 1,
            event_name: event.into(),
            trace_id: (!entry.is_empty()).then(|| query::trace_id_bytes(&trace_id).unwrap()),
            entry: entry.into(),
            ..Default::default()
        };
        store.append_logs(&[line("", "")]).unwrap();
        let before = store.cursor();
        // Something else, then the request.
        store.append_logs(&[line("", "")]).unwrap();
        let first = store.cursor() + 1;
        store
            .append_logs(&[
                line(codec::REQUEST_START, "req/1"),
                line("", "req/1"),
                line("", ""),
                line(codec::REQUEST_START, "req/1"),
            ])
            .unwrap();
        let noise: Vec<_> = (0..MAX_ENTRIES)
            .map(|_| line(codec::OUTPUT, "req/1"))
            .collect();
        store.append_logs(&noise).unwrap();
        // Only the downstream end is in the tail. Wait for the root's final log and end.
        store
            .append_logs(&[line(codec::REQUEST_END, "req/1")])
            .unwrap();
        let last_application_log = store.cursor() + 1;
        let pending = caused(&store, "default", &trace_id, before);
        tokio::pin!(pending);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut pending)
                .await
                .is_err()
        );
        store.append_logs(&[line("", "req/1")]).unwrap();
        store
            .append_logs(&[line(codec::REQUEST_END, "req/1")])
            .unwrap();
        let caused = pending.await;
        assert_eq!(caused.entry, "req/1");
        assert_eq!(caused.entries.last().unwrap().seq, last_application_log);
        // What follows it is the request's events and what came after.
        assert_eq!(caused.cursor, first - 1);
    }
}
