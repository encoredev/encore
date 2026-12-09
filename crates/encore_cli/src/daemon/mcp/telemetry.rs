//! The telemetry tools: what the app has done, read from its store through
//! the API's `Telemetry` service. Each answers with one JSON object, its
//! structured result and its text both, which its `outputSchema` describes:
//! the records, cut to fit, and where to go on from: a cursor, or that the
//! answer was cut short.

use std::time::Duration;

use encore_daemon_api as v3;
use encore_telemetry::otlp::common::v1::KeyValue;
use encore_telemetry::otlp::logs::v1::{LogRecord, ResourceLogs};
use encore_telemetry::otlp::trace::v1::{ResourceSpans, Span, status};
use serde_json::{Map, Value, json};
use tokio_stream::StreamExt as _;

use super::{MAX_TEXT, MAX_WAIT, Tools, apps, clip, number, plain, said, text};
use crate::daemon::api;
use crate::daemon::trace::{ALL_VALUES_UP_TO, VALUES_PER_KEY, value_json};
use crate::daemon::workspace::codec;

/// How many records `logs` returns when it is not told.
const DEFAULT_LOGS: u64 = 500;

/// How long `logs` keeps collecting once something has arrived, so that a
/// burst is one answer rather than its first line.
const SETTLE: Duration = Duration::from_millis(300);

/// The longest a value in a record is before it is cut short.
const MAX_VALUE: usize = 2048;

/// How many bytes of [`MAX_TEXT`] an answer's records may take: the rest is
/// for the object around them.
const BUDGET: usize = MAX_TEXT - 256;

impl Tools {
    /// The checkout a tool reads the telemetry of, and which of its
    /// sessions': the test session's with `test_session`.
    fn telemetry_ref(
        &self,
        args: &Map<String, Value>,
    ) -> Result<buffa::MessageField<v3::WorkspaceRef>, String> {
        let mut workspace = self.workspace_ref()?;
        if let Some(workspace) = workspace.as_option_mut() {
            workspace.test_session = super::flag(args, "test_session").unwrap_or(false);
        }
        Ok(workspace)
    }

    // ---- logs -------------------------------------------------------------

    pub(super) async fn logs(&self, args: &Map<String, Value>) -> Result<Value, String> {
        let workspace = self.telemetry_ref(args)?;
        let request = logs_request(args)?;
        let (filter, after, limit) = (request.filter.clone(), request.after, request.limit);
        let latest = request.newest;
        let all = super::flag(args, "all").unwrap_or(false);

        let read = self
            .api
            .telemetry_query(v3::QueryEventsRequest {
                workspace: workspace.clone(),
                ..request
            })
            .await
            .map_err(said)?;
        let mut events = read.events;
        let mut cursor = read.cursor;
        let mut truncated = read.truncated;
        let older = read.older;

        let wait = number(args, "wait_seconds")
            .map(Duration::from_secs)
            .unwrap_or_default()
            .min(MAX_WAIT);
        if events.is_empty() && after.is_some() && !wait.is_zero() {
            let mut following = self
                .api
                .telemetry_follow(v3::FollowEventsRequest {
                    workspace: workspace.clone(),
                    cursor: Some(cursor),
                    filter: filter.clone(),
                    ..Default::default()
                })
                .await
                .map_err(said)?;
            let deadline = tokio::time::Instant::now() + wait;
            let mut until = deadline;
            while let Ok(Some(event)) = tokio::time::timeout_at(until, following.next()).await {
                let event = event.map_err(said)?;
                cursor = cursor.max(event.seq);
                events.push(event);
                if events.len() >= limit as usize {
                    truncated = true;
                    break;
                }
                // Something came: wait only a moment more for the rest of it.
                until = (tokio::time::Instant::now() + SETTLE).min(deadline);
            }
            if events.is_empty() {
                // Nothing matched, but time passed: the next call need not
                // read what this one already has.
                let read = self
                    .api
                    .telemetry_query(v3::QueryEventsRequest {
                        workspace,
                        filter,
                        after: Some(cursor),
                        limit: 1,
                        ..Default::default()
                    })
                    .await
                    .map_err(said)?;
                if read.events.is_empty() && !read.truncated {
                    cursor = cursor.max(read.cursor);
                }
            }
        }

        let stamped: Vec<Stored> = events
            .iter()
            .filter_map(|event| {
                let message = api::down::<_, crate::daemon::pb::RunMessage>(event);
                Some((
                    event.seq,
                    crate::run_ui::to_event(message)?,
                    event.entry.clone(),
                ))
            })
            .collect();
        Ok(logs_json(&stamped, all, cursor, truncated, older, latest))
    }
}

/// The query a `logs` call's arguments ask for, of no workspace: without
/// `after`, the most recent records, before `before` if given.
fn logs_request(args: &Map<String, Value>) -> Result<v3::QueryEventsRequest, String> {
    let after = number(args, "after");
    let before = number(args, "before");
    let since = match text(args, "since") {
        Some(since) => Some(crate::run_log::parse_since(&since)?),
        None => None,
    };
    Ok(v3::QueryEventsRequest {
        filter: Some(log_filter(args)?).into(),
        after,
        before,
        since_unix_ms: since
            .map(|since| crate::run_log::now_ms().saturating_sub(since.as_millis() as u64)),
        // Neither a cursor nor a time: the current session.
        session: (after.is_none() && before.is_none() && since.is_none()).then_some(0),
        limit: number(args, "limit")
            .unwrap_or(DEFAULT_LOGS)
            .clamp(1, u32::MAX.into()) as u32,
        newest: after.is_none(),
        ..Default::default()
    })
}

/// A `logs` answer: the records of as many of `events` as fit, the newest
/// for `latest`, else the oldest, and the cursor after them: `cursor` if all
/// of them do or they are the newest. For `latest`, `older` is where the
/// records left out end: the store's `older` (0: none), or the oldest shown
/// when not all fit.
fn logs_json(
    events: &[Stored],
    all: bool,
    mut cursor: u64,
    mut truncated: bool,
    mut older: u64,
    latest: bool,
) -> Value {
    let (records, shown) = fitted(events, all, BUDGET, latest);
    if shown < events.len() {
        truncated = true;
        match latest {
            true => older = events[events.len() - shown].0,
            false => cursor = events[shown - 1].0,
        }
    }
    let mut out = json!({ "records": records, "cursor": cursor });
    if truncated {
        out["truncated"] = json!(true);
    }
    if latest && older > 0 {
        out["older"] = json!(older);
    }
    out
}

/// The filter a `logs` call's arguments ask for.
fn log_filter(args: &Map<String, Value>) -> Result<v3::Filter, String> {
    let mut filter = v3::Filter {
        trace_id: text(args, "trace_id").unwrap_or_default(),
        service: text(args, "service").unwrap_or_default(),
        text: text(args, "text").unwrap_or_default(),
        attributes: attributes(args),
        ..Default::default()
    };
    if let Some(level) = text(args, "level") {
        use v3::LogLevel as L;
        filter.min_level = match level.to_ascii_lowercase().as_str() {
            "trace" => L::LOG_LEVEL_TRACE,
            "debug" => L::LOG_LEVEL_DEBUG,
            "info" => L::LOG_LEVEL_INFO,
            "warn" | "warning" => L::LOG_LEVEL_WARN,
            "error" => L::LOG_LEVEL_ERROR,
            other => {
                return Err(format!(
                    "unknown level {other:?}; use debug, info, warn, or error"
                ));
            }
        }
        .into();
    }
    if let Some(Value::Array(kinds)) = args.get("kinds") {
        for kind in kinds.iter().filter_map(Value::as_str) {
            filter.events.extend(
                match kind {
                    // A line has no event name; raw output is stored under
                    // one.
                    "logs" => &["", codec::OUTPUT][..],
                    "requests" => &[codec::REQUEST_START, codec::REQUEST_END],
                    "problems" => &[
                        "encore.problem",
                        "encore.problem.resolved",
                        "encore.diagnostic",
                    ],
                    "units" => &[
                        "encore.unit.state",
                        "encore.database.state",
                        "encore.infra.state",
                    ],
                    "reloads" => &["encore.reload", "encore.stale"],
                    "propagation" => &[codec::PROPAGATION_BROKEN],
                    "policy" => &[codec::POLICY_REPORT],
                    other => {
                        return Err(format!(
                            "unknown kind {other:?}; use logs, requests, problems, units, \
                             reloads, propagation, or policy"
                        ));
                    }
                }
                .iter()
                .map(|name| name.to_string()),
            );
        }
    }
    Ok(filter)
}

/// The `attributes` argument, as the API takes them: each value as text.
fn attributes(args: &Map<String, Value>) -> Vec<v3::Attribute> {
    let Some(Value::Object(pairs)) = args.get("attributes") else {
        return Vec::new();
    };
    pairs
        .iter()
        .map(|(key, value)| v3::Attribute {
            key: key.clone(),
            value: plain(value),
            ..Default::default()
        })
        .collect()
}

/// A stored event: its cursor, the event, and the entry the store attributed
/// it to.
type Stored = (u64, encore_run_model::Stamped, String);

/// The records of the most of `events` whose JSON fits `budget` bytes, the
/// newest for `latest`, else the oldest, and how many of the events that is:
/// all of them, or as many as fit, at least one. Routine records are left
/// out but for `all`.
fn fitted(events: &[Stored], all: bool, budget: usize, latest: bool) -> (Vec<Value>, usize) {
    let render = |n: usize| {
        let kept = match latest {
            true => &events[events.len() - n..],
            false => &events[..n],
        };
        let stamped = kept.iter().map(|(_, e, entry)| (e, entry.as_str()));
        let mut out = Vec::new();
        for record in crate::run_log::records_in(stamped) {
            if !all && crate::run_log::routine(&record) {
                continue;
            }
            let mut value: Value = serde_json::from_str(&record.to_json()).unwrap_or_default();
            clip_values(&mut value, MAX_VALUE);
            out.push(value);
        }
        out
    };
    let size = |records: &[Value]| json_len(records);
    let whole = render(events.len());
    if size(&whole) <= budget || events.len() <= 1 {
        return (whole, events.len());
    }
    // The most events whose records fit: records are attributed across
    // events, so the part kept is rendered whole each time.
    let (mut fits, mut over) = (1, events.len());
    while over - fits > 1 {
        let mid = (fits + over) / 2;
        match size(&render(mid)) <= budget {
            true => fits = mid,
            false => over = mid,
        }
    }
    (render(fits), fits)
}

/// How long `items` are as a JSON array.
fn json_len(items: &[Value]) -> usize {
    1 + items.iter().map(|v| v.to_string().len() + 1).sum::<usize>()
}

/// Cuts each string in `value` longer than `max` bytes short, saying how much
/// is left out.
pub(super) fn clip_values(value: &mut Value, max: usize) {
    match value {
        Value::String(text) if text.len() > max => *text = clip(text, max),
        Value::Array(items) => items.iter_mut().for_each(|v| clip_values(v, max)),
        Value::Object(fields) => fields.values_mut().for_each(|v| clip_values(v, max)),
        _ => {}
    }
}

impl Tools {
    // ---- traces -----------------------------------------------------------

    pub(super) async fn traces_list(&self, args: &Map<String, Value>) -> Result<Value, String> {
        let listed = self
            .api
            .telemetry_list_traces(v3::ListTracesRequest {
                workspace: self.telemetry_ref(args)?,
                limit: trace_limit(args),
                filter: Some(trace_filter(args)).into(),
                before: text(args, "before").unwrap_or_default(),
                ..Default::default()
            })
            .await
            .map_err(said)?;
        Ok(traces_json(&listed, BUDGET))
    }

    pub(super) async fn traces_get(&self, args: &Map<String, Value>) -> Result<Value, String> {
        let trace_id = text(args, "trace_id").ok_or("`trace_id` is required: 32 hex digits")?;
        let trace = self
            .api
            .telemetry_get_trace(v3::GetTraceRequest {
                workspace: self.telemetry_ref(args)?,
                trace_id: trace_id.clone(),
                ..Default::default()
            })
            .await
            .map_err(said)?;
        let spans: Vec<ResourceSpans> = trace.resource_spans.iter().map(api::down).collect();
        let logs: Vec<ResourceLogs> = trace.resource_logs.iter().map(api::down).collect();
        let headers = super::flag(args, "headers").unwrap_or(false);
        Ok(Flat::of(&spans, &logs).json(&trace_id, BUDGET, headers))
    }
}

/// A `traces_list` answer: the listed traces whose JSON fits `budget`
/// bytes, and where the next page starts if there is one.
fn traces_json(listed: &v3::ListTracesResponse, budget: usize) -> Value {
    let mut traces = Vec::new();
    let mut size = 1;
    let mut next = listed.next_cursor.clone();
    for (i, trace) in listed.traces.iter().enumerate() {
        let row = summary_json(trace);
        size += row.to_string().len() + 1;
        if i > 0 && size > budget {
            // The next page starts after the last one shown.
            next = cursor_after(&listed.traces[i - 1]);
            break;
        }
        traces.push(row);
    }
    let mut out = json!({ "traces": traces });
    if !next.is_empty() {
        out["next"] = json!(next);
    }
    out
}

/// How many traces a `traces_list` call's arguments ask for: 20 unless told,
/// at most [`u32::MAX`].
fn trace_limit(args: &Map<String, Value>) -> u32 {
    number(args, "limit").map_or(20, |n| u32::try_from(n).unwrap_or(u32::MAX))
}

/// The filter a `traces_list` call's arguments ask for. A minimum duration
/// too long to count in nanoseconds is the longest that can be: no trace took
/// it.
fn trace_filter(args: &Map<String, Value>) -> v3::TraceFilter {
    let routes = match args.get("routes") {
        Some(Value::Array(routes)) => routes
            .iter()
            .filter_map(Value::as_str)
            .map(String::from)
            .collect(),
        _ => Vec::new(),
    };
    v3::TraceFilter {
        service: text(args, "service").unwrap_or_default(),
        routes,
        errors_only: super::flag(args, "errors").unwrap_or(false),
        min_duration_nanos: number(args, "min_duration_ms")
            .map_or(0, |ms| ms.saturating_mul(1_000_000)),
        trace_id: text(args, "trace_id").unwrap_or_default(),
        attributes: attributes(args),
        ..Default::default()
    }
}

/// Where the page after the one ending with `trace` starts.
fn cursor_after(trace: &v3::TraceSummary) -> String {
    match crate::daemon::parse_trace_id(&trace.trace_id) {
        Some(trace_id) => crate::daemon::trace::TraceCursor {
            started_at_unix_nanos: trace.started_at_unix_nanos,
            trace_id,
        }
        .to_string(),
        None => String::new(),
    }
}

/// A listed trace, as `traces_list` writes it: its root's HTTP status as
/// `status_code` when it has one, and what it was (`kind`, `method`,
/// `path`, a gRPC call's `grpc_status_code`, a GraphQL request's `graphql`)
/// and how its request came in (`gateway`, `caller`) where known.
fn summary_json(trace: &v3::TraceSummary) -> Value {
    let mut row = json!({
        "trace_id": trace.trace_id,
        "service": trace.service_name.clone().unwrap_or_default(),
        "route": trace.route,
        "root": trace.root_name.clone().unwrap_or_default(),
        "started": encore_run_model::to_rfc3339(trace.started_at_unix_nanos / 1_000_000),
        "duration_ms": ms(trace.duration_nanos as f64),
        "spans": trace.span_count,
        "logs": trace.log_count,
        "payloads": trace.payload_count,
        "error": trace.is_error,
    });
    if trace.status_code != 0 {
        row["status_code"] = json!(trace.status_code);
    }
    let kind = match trace.kind.as_known() {
        Some(v3::TraceKind::TRACE_KIND_HTTP) => "http",
        Some(v3::TraceKind::TRACE_KIND_GRPC) => "grpc",
        Some(v3::TraceKind::TRACE_KIND_GRAPHQL) => "graphql",
        Some(v3::TraceKind::TRACE_KIND_PUBSUB) => "pubsub",
        _ => "",
    };
    if !kind.is_empty() {
        row["kind"] = json!(kind);
    }
    if !trace.method.is_empty() {
        row["method"] = json!(trace.method);
    }
    if !trace.path.is_empty() {
        row["path"] = json!(trace.path);
    }
    if let Some(code) = trace.grpc_status_code {
        row["grpc_status_code"] = json!(code);
    }
    if let Some(op) = trace.graphql.as_option() {
        let mut graphql = json!({});
        if !op.r#type.is_empty() {
            graphql["type"] = json!(op.r#type);
        }
        if !op.name.is_empty() {
            graphql["name"] = json!(op.name);
        }
        if let Some(count) = op.error_count {
            graphql["error_count"] = json!(count);
        }
        row["graphql"] = graphql;
    }
    if !trace.gateway.is_empty() {
        row["gateway"] = json!(trace.gateway);
    }
    if let Some(caller) = trace.caller.as_option() {
        let kind = match caller.kind.as_known() {
            Some(v3::TraceCallerKind::TRACE_CALLER_KIND_DASHBOARD) => "dashboard",
            Some(v3::TraceCallerKind::TRACE_CALLER_KIND_MCP) => "mcp",
            Some(v3::TraceCallerKind::TRACE_CALLER_KIND_CLI) => "cli",
            _ => "external",
        };
        let mut by = json!({ "kind": kind });
        if !caller.name.is_empty() {
            by["name"] = json!(caller.name);
        }
        if !caller.user_agent.is_empty() {
            by["user_agent"] = json!(caller.user_agent);
        }
        row["caller"] = by;
    }
    row
}

/// Nanoseconds as milliseconds, to the microsecond.
fn ms(nanos: f64) -> f64 {
    (nanos / 1_000.0).round() / 1_000.0
}

/// The most spans `traces_get` returns.
const MAX_SPANS: usize = 2000;

/// A trace as `traces_get` reads it: its distinct resources, and its spans
/// and log records, each with its resource's place among them.
struct Flat<'a> {
    resources: Vec<&'a [KeyValue]>,
    /// By start.
    spans: Vec<FlatSpan<'a>>,
    /// By time.
    logs: Vec<FlatLog<'a>>,
    /// Where times are counted from: the start of the root span, or of the
    /// earliest span without one, or of the earliest log record without
    /// spans.
    origin: u64,
}

struct FlatSpan<'a> {
    resource: usize,
    scope: &'a str,
    span: &'a Span,
}

struct FlatLog<'a> {
    resource: usize,
    /// Its instrumentation scope's name: a line's logger.
    scope: &'a str,
    record: &'a LogRecord,
}

impl<'a> Flat<'a> {
    fn of(spans: &'a [ResourceSpans], logs: &'a [ResourceLogs]) -> Self {
        let mut resources: Vec<&'a [KeyValue]> = Vec::new();
        let mut place =
            |attributes: &'a [KeyValue]| match resources.iter().position(|r| *r == attributes) {
                Some(i) => i,
                None => {
                    resources.push(attributes);
                    resources.len() - 1
                }
            };
        let of = |r: &'a Option<encore_telemetry::otlp::resource::v1::Resource>| {
            r.as_ref().map_or(&[][..], |r| r.attributes.as_slice())
        };
        let mut flat_spans = Vec::new();
        for rs in spans {
            let resource = place(of(&rs.resource));
            for ss in &rs.scope_spans {
                let scope = ss.scope.as_ref().map_or("", |s| s.name.as_str());
                flat_spans.extend(ss.spans.iter().map(|span| FlatSpan {
                    resource,
                    scope,
                    span,
                }));
            }
        }
        let mut flat_logs = Vec::new();
        for rl in logs {
            let resource = place(of(&rl.resource));
            for sl in &rl.scope_logs {
                let scope = sl.scope.as_ref().map_or("", |s| s.name.as_str());
                flat_logs.extend(sl.log_records.iter().map(|record| FlatLog {
                    resource,
                    scope,
                    record,
                }));
            }
        }
        flat_spans.sort_by_key(|s| s.span.start_time_unix_nano);
        flat_logs.sort_by_key(|l| log_time(l.record));
        let origin = flat_spans
            .iter()
            .find(|s| s.span.parent_span_id.is_empty())
            .or(flat_spans.first())
            .map(|s| s.span.start_time_unix_nano)
            .or_else(|| flat_logs.first().map(|l| log_time(l.record)))
            .unwrap_or_default();
        Flat {
            resources,
            spans: flat_spans,
            logs: flat_logs,
            origin,
        }
    }

    /// Milliseconds from [`Flat::origin`] to `nanos`.
    fn at(&self, nanos: u64) -> f64 {
        ms(nanos as f64 - self.origin as f64)
    }

    /// How the spans nest, and which span each record is in.
    fn tree(&self) -> Tree {
        let n = self.spans.len();
        let by_id: std::collections::HashMap<&[u8], usize> = self
            .spans
            .iter()
            .enumerate()
            .map(|(i, s)| (s.span.span_id.as_slice(), i))
            .collect();
        let mut tree = Tree {
            roots: Vec::new(),
            children: vec![Vec::new(); n],
            parent_missing: vec![false; n],
            records: vec![Vec::new(); n],
            loose: Vec::new(),
            descendants: vec![0; n],
        };
        let mut parent = vec![None; n];
        for (i, s) in self.spans.iter().enumerate() {
            let id = s.span.parent_span_id.as_slice();
            match by_id.get(id) {
                Some(&p) if p != i => {
                    parent[i] = Some(p);
                    tree.children[p].push(i);
                }
                Some(_) => tree.roots.push(i),
                None => {
                    tree.parent_missing[i] = !id.is_empty();
                    tree.roots.push(i);
                }
            }
        }
        // Each span in preorder from the roots; a span in a cycle of parents
        // becomes a root.
        let mut order = Vec::with_capacity(n);
        let mut seen = vec![false; n];
        let walk = |root: usize, tree: &Tree, order: &mut Vec<usize>, seen: &mut [bool]| {
            let mut stack = vec![root];
            while let Some(i) = stack.pop() {
                seen[i] = true;
                order.push(i);
                stack.extend(tree.children[i].iter().rev());
            }
        };
        for r in 0..tree.roots.len() {
            walk(tree.roots[r], &tree, &mut order, &mut seen);
        }
        for i in 0..n {
            if !seen[i] {
                if let Some(p) = parent[i] {
                    tree.children[p].retain(|&c| c != i);
                }
                tree.roots.push(i);
                walk(i, &tree, &mut order, &mut seen);
            }
        }
        tree.roots.sort_unstable();
        for &i in order.iter().rev() {
            tree.descendants[i] = tree.children[i]
                .iter()
                .map(|&c| 1 + tree.descendants[c])
                .sum();
        }
        for (r, l) in self.logs.iter().enumerate() {
            match by_id.get(l.record.span_id.as_slice()) {
                Some(&i) => tree.records[i].push(r),
                None => tree.loose.push(r),
            }
        }
        tree
    }

    /// The trace as `traces_get` writes it: when it started and how long it
    /// took, its resources, its root spans, each with its records and its
    /// children, and the records in no stored span; of the first
    /// [`MAX_SPANS`] spans depth first, and their records, those whose JSON
    /// fits `budget` bytes less what the resources take; spans' HTTP headers
    /// only with `headers`.
    fn json(&self, trace_id: &str, budget: usize, headers: bool) -> Value {
        let resources: Vec<Value> = self
            .resources
            .iter()
            .enumerate()
            .map(|(id, attributes)| {
                let mut resource = json!({ "id": id, "attributes": attribute_map(*attributes) });
                clip_values(&mut resource, MAX_VALUE);
                resource
            })
            .collect();
        let tree = self.tree();
        let mut fill = Fill {
            size: json_len(&resources),
            budget,
            spans: 0,
            full: false,
        };
        let spans: Vec<Value> = tree
            .roots
            .iter()
            .filter_map(|&i| self.span_tree(i, &tree, &mut fill, headers))
            .collect();
        let (lines, payloads) = self.records(&tree.loose, &mut fill, false);
        let end = self
            .spans
            .iter()
            .map(|s| s.span.end_time_unix_nano)
            .chain(self.logs.iter().map(|l| log_time(l.record)))
            .max()
            .unwrap_or(self.origin);
        let mut out = json!({
            "trace_id": trace_id,
            "started": encore_run_model::to_rfc3339(self.origin / 1_000_000),
            "duration_ms": self.at(end),
            "resources": resources,
            "spans": spans,
        });
        put_records(&mut out, lines, payloads);
        if fill.full {
            out["truncated"] = json!(true);
        }
        out
    }

    /// Span `i` with its records and children, or none if it does not fit
    /// `fill`.
    fn span_tree(&self, i: usize, tree: &Tree, fill: &mut Fill, headers: bool) -> Option<Value> {
        if fill.full || fill.spans >= MAX_SPANS {
            fill.full = true;
            return None;
        }
        let mut line = self.span_json(i, tree, headers);
        if !fill.take(line.to_string().len() + SPAN_KEYS) {
            return None;
        }
        fill.spans += 1;
        let (lines, payloads) = self.records(&tree.records[i], fill, true);
        put_records(&mut line, lines, payloads);
        let (mut children, mut omitted) = (Vec::new(), 0);
        for &c in &tree.children[i] {
            match self.span_tree(c, tree, fill, headers) {
                Some(child) => children.push(child),
                None => omitted += 1 + tree.descendants[c],
            }
        }
        if !children.is_empty() {
            line["children"] = children.into();
        }
        if omitted > 0 {
            line["omitted"] = omitted.into();
        }
        Some(line)
    }

    /// The log lines and payloads of `records` that fit `fill`; without
    /// their span ids if `nested` in their span.
    fn records(
        &self,
        records: &[usize],
        fill: &mut Fill,
        nested: bool,
    ) -> (Vec<Value>, Vec<Value>) {
        let (mut lines, mut payloads) = (Vec::new(), Vec::new());
        for &r in records {
            let log = &self.logs[r];
            let line = self.log_json(log, nested);
            if !fill.take(line.to_string().len() + 1) {
                break;
            }
            match is_payload(log.record) {
                true => payloads.push(line),
                false => lines.push(line),
            }
        }
        (lines, payloads)
    }

    fn span_json(&self, i: usize, tree: &Tree, headers: bool) -> Value {
        let s = &self.spans[i];
        let span = s.span;
        let (status, message) = match &span.status {
            Some(st) if st.code == status::StatusCode::Error as i32 => {
                ("error", st.message.as_str())
            }
            Some(st) if st.code == status::StatusCode::Ok as i32 => ("ok", st.message.as_str()),
            _ => ("unset", ""),
        };
        let children = tree.children[i].iter().map(|&c| self.spans[c].span);
        let mut line = json!({
            "resource": s.resource,
            "scope": s.scope,
            "span_id": hex(&span.span_id),
            "name": span.name,
            "kind": span_kind(span.kind),
            "start_ms": self.at(span.start_time_unix_nano),
            "duration_ms": ms(span.end_time_unix_nano.saturating_sub(span.start_time_unix_nano) as f64),
            "self_ms": ms(self_nanos(span, children) as f64),
            "status": status,
            "attributes": attribute_map(
                span.attributes
                    .iter()
                    .filter(|kv| headers || !is_header(&kv.key))
            ),
        });
        if !message.is_empty() {
            line["status_message"] = json!(message);
        }
        if tree.parent_missing[i] {
            line["parent_missing"] = json!(true);
        }
        if !span.events.is_empty() {
            line["events"] = span
                .events
                .iter()
                .map(|e| {
                    json!({
                        "name": e.name,
                        "time_ms": self.at(e.time_unix_nano),
                        "attributes": attribute_map(&e.attributes),
                    })
                })
                .collect();
        }
        clip_values(&mut line, MAX_VALUE);
        line
    }

    /// A record; with its span id unless `nested` in its span.
    fn log_json(&self, l: &FlatLog<'_>, nested: bool) -> Value {
        let record = l.record;
        let mut line = json!({
            "resource": l.resource,
            "time_ms": self.at(log_time(record)),
            "level": level(record.severity_number),
            "body": record.body.as_ref().map(value_json).unwrap_or_default(),
            "attributes": attribute_map(&record.attributes),
        });
        if !l.scope.is_empty() {
            line["scope"] = json!(l.scope);
        }
        if !nested && !record.span_id.is_empty() {
            line["span_id"] = json!(hex(&record.span_id));
        }
        clip_values(&mut line, MAX_VALUE);
        line
    }
}

/// How a [`Flat`] trace's spans nest, by their places in it.
struct Tree {
    /// The spans without a stored parent, by start.
    roots: Vec<usize>,
    /// Each span's children, by start.
    children: Vec<Vec<usize>>,
    /// Whether each span's parent is set but not stored.
    parent_missing: Vec<bool>,
    /// The records in each span, by time.
    records: Vec<Vec<usize>>,
    /// The records in no stored span, by time.
    loose: Vec<usize>,
    /// How many spans are under each.
    descendants: Vec<usize>,
}

/// What of `budget` bytes and [`MAX_SPANS`] spans an answer has taken, and
/// whether something did not fit: once not, nothing more does.
struct Fill {
    size: usize,
    budget: usize,
    spans: usize,
    full: bool,
}

impl Fill {
    /// Takes `bytes` if they fit.
    fn take(&mut self, bytes: usize) -> bool {
        match !self.full && self.size + bytes <= self.budget {
            true => self.size += bytes,
            false => self.full = true,
        }
        !self.full
    }
}

/// The most a span's JSON takes beyond its own fields: the keys of its
/// records, children and `omitted`, and its place in its list.
const SPAN_KEYS: usize = 64;

/// Puts `lines` and `payloads` in `into`, those there are.
fn put_records(into: &mut Value, lines: Vec<Value>, payloads: Vec<Value>) {
    if !lines.is_empty() {
        into["logs"] = lines.into();
    }
    if !payloads.is_empty() {
        into["payloads"] = payloads.into();
    }
}

/// How long `span` took outside `children`, each clipped to it: its
/// duration less what their union covers.
fn self_nanos<'a>(span: &Span, children: impl Iterator<Item = &'a Span>) -> u64 {
    let start = span.start_time_unix_nano;
    let end = span.end_time_unix_nano.max(start);
    let mut covered: Vec<(u64, u64)> = children
        .map(|c| {
            (
                c.start_time_unix_nano.max(start),
                c.end_time_unix_nano.min(end),
            )
        })
        .filter(|(from, to)| from < to)
        .collect();
    covered.sort_unstable();
    let (mut union, mut reach) = (0, start);
    for (from, to) in covered {
        let from = from.max(reach);
        if to > from {
            union += to - from;
            reach = to;
        }
    }
    end - start - union
}

/// Whether `record` is a payload event: content a span captured.
fn is_payload(record: &LogRecord) -> bool {
    record.event_name == encore_telemetry::semconv::event::ENCORE_PAYLOAD
}

/// The OTLP severity number of an error.
const SEVERITY_ERROR: i32 = 17;

/// A log record's time, or its observed time without one.
fn log_time(record: &LogRecord) -> u64 {
    match record.time_unix_nano {
        0 => record.observed_time_unix_nano,
        t => t,
    }
}

/// An OTLP severity number as a level.
fn level(severity: i32) -> &'static str {
    match severity {
        s if s >= SEVERITY_ERROR => "error",
        s if s >= 13 => "warn",
        s if s >= 9 => "info",
        s if s >= 5 => "debug",
        _ => "trace",
    }
}

fn span_kind(kind: i32) -> &'static str {
    use encore_telemetry::otlp::trace::v1::span::SpanKind;
    match SpanKind::try_from(kind).unwrap_or(SpanKind::Unspecified) {
        SpanKind::Internal => "internal",
        SpanKind::Server => "server",
        SpanKind::Client => "client",
        SpanKind::Producer => "producer",
        SpanKind::Consumer => "consumer",
        SpanKind::Unspecified => "unspecified",
    }
}

/// Whether `key` is an HTTP header's attribute.
fn is_header(key: &str) -> bool {
    key.starts_with("http.request.header.") || key.starts_with("http.response.header.")
}

/// `attributes` as a JSON object of their values.
fn attribute_map<'a>(attributes: impl IntoIterator<Item = &'a KeyValue>) -> Value {
    attributes
        .into_iter()
        .map(|kv| {
            let value = kv.value.as_ref().map(value_json).unwrap_or_default();
            (kv.key.clone(), value)
        })
        .collect::<Map<_, _>>()
        .into()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

impl Tools {
    // ---- metrics ----------------------------------------------------------

    pub(super) async fn metrics_list(&self, args: &Map<String, Value>) -> Result<Value, String> {
        let window = window(args)?;
        let since = since_unix_ms(window);
        let listed = self
            .api
            .telemetry_list_metrics(v3::ListMetricsRequest {
                workspace: self.telemetry_ref(args)?,
                since_unix_ms: Some(since),
                trend_buckets: LIST_TREND_BUCKETS,
                ..Default::default()
            })
            .await
            .map_err(said)?;
        let step_ms = window.as_millis() as u64 / u64::from(LIST_TREND_BUCKETS);
        let metrics = listed.metrics.iter().map(metric_json);
        Ok(trended(since, step_ms, "metrics", metrics))
    }

    pub(super) async fn metrics_get(&self, args: &Map<String, Value>) -> Result<Value, String> {
        let name = text(args, "name")
            .ok_or("`name` is required: pass a metric name from `metrics_list`")?;
        let window = window(args)?;
        let since = since_unix_ms(window);
        let step = match text(args, "step") {
            Some(step) => Some(crate::run_log::parse_since(&step)?),
            None => None,
        };
        let buckets = trend_buckets(window, step);
        let group_by = match args.get("group_by") {
            Some(Value::Array(keys)) => Some(v3::MetricGroupBy {
                keys: keys
                    .iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect(),
                ..Default::default()
            }),
            _ => None,
        };
        let read = self
            .api
            .telemetry_get_metric(v3::GetMetricRequest {
                workspace: self.telemetry_ref(args)?,
                name,
                attributes: attributes(args),
                since_unix_ms: Some(since),
                group_by: group_by.into(),
                trend_buckets: buckets,
                ..Default::default()
            })
            .await
            .map_err(said)?;
        let step_ms = window.as_millis() as u64 / u64::from(buckets.max(1));
        Ok(trended(
            since,
            step_ms,
            "series",
            read.series.iter().map(series_json),
        ))
    }
}

/// How many steps `metrics_list` asks each metric's trend in.
const LIST_TREND_BUCKETS: u32 = 20;

/// A metrics tool's answer: when its trends start and their step, and as
/// many of `items` as fit, under `key`.
fn trended(since_ms: u64, step_ms: u64, key: &str, items: impl Iterator<Item = Value>) -> Value {
    let (items, truncated) = budgeted(items, BUDGET);
    let mut out = json!({
        "start": encore_run_model::to_rfc3339(since_ms),
        "step_ms": step_ms,
    });
    out[key] = json!(items);
    if truncated {
        out["truncated"] = json!(true);
    }
    out
}

/// A metric as `metrics_list` writes it.
fn metric_json(listed: &v3::MetricSummary) -> Value {
    let mut metric = descriptor_json(listed.metric.as_option());
    metric["series"] = json!(listed.series_count);
    if !listed.attributes.is_empty() {
        let mut attributes: Value = listed
            .attributes
            .iter()
            .map(|key| {
                let line = json!({
                    "distinct": key.distinct,
                    "values": key
                        .values
                        .iter()
                        .map(|v| json!({ "value": v.value, "series": v.count }))
                        .collect::<Vec<_>>(),
                });
                (key.key.clone(), line)
            })
            .collect::<Map<_, _>>()
            .into();
        clip_values(&mut attributes, MAX_VALUE);
        metric["attributes"] = attributes;
    }
    metric["built_in"] = json!(listed.built_in);
    let stats = listed.stats.as_option();
    if let Some(stats) = stats {
        metric["stats"] = stats_json(stats);
    }
    metric["trend"] = trend_json(stats);
    metric
}

/// A series as `metrics_get` writes it, with its metric's unit.
fn series_json(series: &v3::MetricSeries) -> Value {
    let attributes: Map<String, Value> = series
        .attributes
        .iter()
        .map(|a| (a.key.clone(), json!(a.value)))
        .collect();
    let stats = series.stats.as_option();
    let mut line = json!({ "attributes": attributes });
    if let Some(unit) = series.metric.as_option().map(|m| &m.unit)
        && !unit.is_empty()
    {
        line["unit"] = json!(unit);
    }
    line["stats"] = stats.map(stats_json).unwrap_or_else(|| json!({}));
    line["trend"] = trend_json(stats);
    clip_values(&mut line, MAX_VALUE);
    line
}

/// A trend's values, null for NaN: before a series' first point. None
/// without stats.
fn trend_json(stats: Option<&v3::MetricStats>) -> Value {
    let trend = stats.map_or(&[][..], |st| st.trend.as_slice());
    trend
        .iter()
        .map(|n| json!(n.is_finite().then(|| significant(*n))))
        .collect()
}

/// `n` to at most six significant digits.
fn significant(n: f64) -> f64 {
    if n == 0.0 || !n.is_finite() {
        return n;
    }
    // Through the decimal text: scaling by a power of ten is not exact.
    format!("{n:.5e}").parse().unwrap_or(n)
}

/// How long a metrics tool's window is when it is not told.
const DEFAULT_METRICS_WINDOW: Duration = Duration::from_secs(5 * 60);

/// The shortest a trend's step is when it is not told.
const MIN_STEP: Duration = Duration::from_secs(5);

/// The window a metrics call's `since` asks for, up to now.
fn window(args: &Map<String, Value>) -> Result<Duration, String> {
    match text(args, "since") {
        Some(since) => crate::run_log::parse_since(&since),
        None => Ok(DEFAULT_METRICS_WINDOW),
    }
}

/// The start of a window as long as `window` that ends now.
fn since_unix_ms(window: Duration) -> u64 {
    crate::run_log::now_ms().saturating_sub(window.as_millis() as u64)
}

/// How many spans a trend of steps of `step` splits `window` into: by
/// default steps of a thirtieth of it, at least [`MIN_STEP`]; at most
/// [`MAX_TREND_BUCKETS`], at least one.
fn trend_buckets(window: Duration, step: Option<Duration>) -> u32 {
    let step = step.unwrap_or_else(|| (window / 30).max(MIN_STEP));
    let step = step.as_millis().max(1);
    let buckets = window.as_millis().div_ceil(step);
    buckets.clamp(1, MAX_TREND_BUCKETS as u128) as u32
}

/// The most spans a trend splits a window into.
const MAX_TREND_BUCKETS: u32 = 200;

/// A metric as the metrics tools write it, what does not apply left out.
fn descriptor_json(metric: Option<&v3::MetricDescriptor>) -> Value {
    let Some(metric) = metric else {
        return json!({});
    };
    use v3::MetricKind as K;
    use v3::MetricTemporality as T;
    let kind = match metric.kind.as_known() {
        Some(K::METRIC_KIND_GAUGE) => "gauge",
        Some(K::METRIC_KIND_SUM) => "sum",
        Some(K::METRIC_KIND_HISTOGRAM) => "histogram",
        Some(K::METRIC_KIND_EXPONENTIAL_HISTOGRAM) => "exponential_histogram",
        Some(K::METRIC_KIND_SUMMARY) => "summary",
        _ => "unspecified",
    };
    let mut line = json!({ "name": metric.name, "kind": kind });
    for (key, value) in [("unit", &metric.unit), ("description", &metric.description)] {
        if !value.is_empty() {
            line[key] = json!(value);
        }
    }
    match metric.temporality.as_known() {
        Some(T::METRIC_TEMPORALITY_DELTA) => line["temporality"] = json!("delta"),
        Some(T::METRIC_TEMPORALITY_CUMULATIVE) => line["temporality"] = json!("cumulative"),
        _ => {}
    }
    if kind == "sum" {
        line["monotonic"] = json!(metric.monotonic);
    }
    for (key, value) in [("services", &metric.services), ("scopes", &metric.scopes)] {
        if !value.is_empty() {
            line[key] = json!(value);
        }
    }
    line
}

/// A series' or metric's stats, what does not apply left out.
fn stats_json(stats: &v3::MetricStats) -> Value {
    let mut out = Map::new();
    for (key, value) in [
        ("increase", stats.increase),
        ("rate", stats.rate),
        ("last", stats.last),
        ("min", stats.min),
        ("max", stats.max),
    ] {
        if let Some(value) = value.filter(|v| v.is_finite()) {
            out.insert(key.into(), json!(significant(value)));
        }
    }
    if let Some(d) = stats.distribution.as_option() {
        let mut distribution = Map::new();
        distribution.insert("count".into(), json!(d.count));
        for (key, value) in [
            ("sum", d.sum),
            ("min", d.min),
            ("max", d.max),
            ("p50", d.p50),
            ("p95", d.p95),
            ("p99", d.p99),
        ] {
            if let Some(value) = value.filter(|v| v.is_finite()) {
                distribution.insert(key.into(), json!(significant(value)));
            }
        }
        out.insert("distribution".into(), distribution.into());
    }
    if !stats.trace_id.is_empty() {
        out.insert("exemplar_trace_id".into(), json!(stats.trace_id));
    }
    out.into()
}

/// As many of `items` as fit `budget` bytes as a JSON array, and whether
/// any did not.
fn budgeted(items: impl Iterator<Item = Value>, budget: usize) -> (Vec<Value>, bool) {
    let mut out = Vec::new();
    let mut size = 1;
    for item in items {
        size += item.to_string().len() + 1;
        if size > budget {
            return (out, true);
        }
        out.push(item);
    }
    (out, false)
}

impl Tools {
    // ---- attributes -------------------------------------------------------

    pub(super) async fn attributes_list(&self, args: &Map<String, Value>) -> Result<Value, String> {
        let listed = self
            .api
            .telemetry_list_attributes(v3::ListAttributesRequest {
                workspace: self.telemetry_ref(args)?,
                signal: attribute_signal(args)?.into(),
                metric: text(args, "metric").unwrap_or_default(),
                prefix: text(args, "prefix").unwrap_or_default(),
                since_unix_ms: Some(attributes_since(args)?),
                limit: page_limit(args),
                after: text(args, "after").unwrap_or_default(),
                ..Default::default()
            })
            .await
            .map_err(said)?;
        Ok(keys_json(&listed, BUDGET))
    }

    pub(super) async fn attributes_get(&self, args: &Map<String, Value>) -> Result<Value, String> {
        let signal = attribute_signal(args)?;
        let key = text(args, "key")
            .ok_or("`key` is required: pass an attribute key from `attributes_list`")?;
        let got = self
            .api
            .telemetry_get_attribute(v3::GetAttributeRequest {
                workspace: self.telemetry_ref(args)?,
                signal: signal.into(),
                metric: text(args, "metric").unwrap_or_default(),
                key,
                prefix: text(args, "prefix").unwrap_or_default(),
                since_unix_ms: Some(attributes_since(args)?),
                limit: page_limit(args),
                after: text(args, "after").unwrap_or_default(),
                ..Default::default()
            })
            .await
            .map_err(said)?;
        Ok(values_json(&got, BUDGET))
    }
}

/// The `signal` argument.
fn attribute_signal(args: &Map<String, Value>) -> Result<v3::Signal, String> {
    use v3::Signal as S;
    match text(args, "signal").as_deref() {
        Some("logs") => Ok(S::SIGNAL_LOGS),
        Some("spans") => Ok(S::SIGNAL_SPANS),
        Some("metrics") => Ok(S::SIGNAL_METRICS),
        Some(other) => Err(format!(
            "unknown signal {other:?}; use logs, spans, or metrics"
        )),
        None => Err("`signal` is required: use logs, spans, or metrics".into()),
    }
}

/// The window's start the `since` argument asks for.
fn attributes_since(args: &Map<String, Value>) -> Result<u64, String> {
    let since = match text(args, "since") {
        Some(since) => crate::run_log::parse_since(&since)?,
        None => DEFAULT_ATTRIBUTES_WINDOW,
    };
    Ok(since_unix_ms(since))
}

/// The `limit` argument; 0 for the API's default.
fn page_limit(args: &Map<String, Value>) -> u32 {
    number(args, "limit").map_or(0, |n| u32::try_from(n).unwrap_or(u32::MAX))
}

/// A key's values as JSON, each value cut short, and marked `clipped` if it
/// is.
fn values_of(key: &v3::AttributeKey) -> impl Iterator<Item = Value> + '_ {
    key.values.iter().map(|v| {
        let mut value = json!({ "value": v.value, "count": v.count });
        if v.value.len() > MAX_VALUE {
            value["clipped"] = json!(true);
        }
        clip_values(&mut value, MAX_VALUE);
        value
    })
}

/// Where a page ending with what `count` records carry, named `name`, goes
/// on from.
fn attribute_cursor(count: u64, name: &str) -> String {
    crate::daemon::trace::AttributeCursor {
        count,
        name: name.to_string(),
    }
    .to_string()
}

/// An `attributes_list` answer: the listed keys whose JSON fits `budget`
/// bytes, and where the next page starts if there is one.
fn keys_json(listed: &v3::ListAttributesResponse, budget: usize) -> Value {
    let mut keys = Vec::new();
    let mut size = 1;
    let mut next = listed.next_cursor.clone();
    for (i, key) in listed.keys.iter().enumerate() {
        let mut row = json!({
            "key": key.key,
            "scopes": key.scopes,
            "count": key.count,
            "distinct": key.distinct,
            "values": values_of(key).collect::<Vec<_>>(),
        });
        clip_values(&mut row["key"], MAX_VALUE);
        size += row.to_string().len() + 1;
        if i > 0 && size > budget {
            let last = &listed.keys[i - 1];
            next = attribute_cursor(last.count, &last.key);
            break;
        }
        keys.push(row);
    }
    let mut out = json!({ "keys": keys });
    if !next.is_empty() {
        out["next"] = json!(next);
    }
    out
}

/// An `attributes_get` answer: the key with the values whose JSON fits
/// `budget` bytes, and where the next page starts if there is one.
fn values_json(got: &v3::GetAttributeResponse, budget: usize) -> Value {
    let key = got.key.as_option().cloned().unwrap_or_default();
    let mut out = json!({
        "key": key.key,
        "scopes": key.scopes,
        "count": key.count,
        "distinct": key.distinct,
    });
    clip_values(&mut out["key"], MAX_VALUE);
    let mut values = Vec::new();
    let mut size = out.to_string().len() + 16;
    let mut next = got.next_cursor.clone();
    for (i, value) in values_of(&key).enumerate() {
        size += value.to_string().len() + 1;
        if i > 0 && size > budget {
            let last = &key.values[i - 1];
            next = attribute_cursor(last.count, &last.value);
            break;
        }
        values.push(value);
    }
    out["values"] = json!(values);
    if !next.is_empty() {
        out["next"] = json!(next);
    }
    out
}

/// How long the window the attributes tools read is when they are not told.
const DEFAULT_ATTRIBUTES_WINDOW: Duration = Duration::from_secs(60 * 60);

/// The telemetry tools, as `tools/list` describes them.
pub(super) fn tools() -> Vec<Value> {
    let read_only = json!({ "readOnlyHint": true, "openWorldHint": false });
    let truncated = |what: &str| json!({ "type": "boolean", "description": what });
    let attributes = json!({ "type": "object", "description": "By key, each value as JSON." });
    let record = json!({
        "type": "object",
        "properties": {
            "resource": { "type": "integer", "description": "Its resource's `id`." },
            "time_ms": { "type": "number" },
            "level": { "type": "string", "enum": ["trace", "debug", "info", "warn", "error"] },
            "body": { "description": "As JSON." },
            "attributes": attributes,
            "scope": { "type": "string", "description": "Its instrumentation scope: a line's logger." },
            "span_id": { "type": "string", "description": "The span this record belongs to, included when not already nested under that span." }
        },
        "required": ["resource", "time_ms", "level", "body", "attributes"]
    });
    let stats = json!({
        "type": "object",
        "description": "Summary statistics over the time window (only applicable fields are included).",
        "properties": {
            "increase": { "type": "number", "description": "A counter's increase." },
            "rate": { "type": "number", "description": "Per-second rate of counter increase or histogram observations." },
            "last": { "type": "number", "description": "A gauge's or up-down counter's newest value." },
            "min": { "type": "number" },
            "max": { "type": "number" },
            "distribution": {
                "type": "object",
                "description": "A histogram's or summary's measurements.",
                "properties": {
                    "count": { "type": "integer" },
                    "sum": { "type": "number" },
                    "min": { "type": "number" },
                    "max": { "type": "number" },
                    "p50": { "type": "number" },
                    "p95": { "type": "number" },
                    "p99": { "type": "number" }
                },
                "required": ["count"]
            },
            "exemplar_trace_id": { "type": "string", "description": "The trace of the largest measurement sampled." }
        }
    });
    let trend = json!({
        "type": "array",
        "items": { "type": ["number", "null"] },
        "description": "A value per step: the i-th at `start` + i·`step_ms`; null before the first point."
    });
    let start = json!({ "type": "string", "description": "The window's start, RFC 3339: where the trends start." });
    let step_ms = json!({ "type": "integer", "description": "Duration of each trend bucket in milliseconds." });
    let descriptor = json!({
        "name": { "type": "string" },
        "kind": { "type": "string", "enum": ["gauge", "sum", "histogram", "exponential_histogram", "summary", "unspecified"] },
        "unit": { "type": "string" },
        "description": { "type": "string" },
        "temporality": { "type": "string", "enum": ["delta", "cumulative"] },
        "monotonic": { "type": "boolean", "description": "For sum metrics, whether the value only increases (monotonic counter)." },
        "services": { "type": "array", "items": { "type": "string" } },
        "scopes": { "type": "array", "items": { "type": "string" } },
        "series": { "type": "integer", "description": "How many series it has." },
        "attributes": {
            "type": "object",
            "description": "Series attributes by key (matching `metrics_get`), including data point attributes plus `service.name` and `otel.scope.name` when they distinguish series. Omitted if empty.",
            "additionalProperties": {
                "type": "object",
                "properties": {
                    "distinct": { "type": "integer", "description": "How many values it has." },
                    "values": {
                        "type": "array",
                        "description": format!("Each of up to {ALL_VALUES_UP_TO}, or the {VALUES_PER_KEY} most frequent; the most series first."),
                        "items": {
                            "type": "object",
                            "properties": { "value": { "type": "string" }, "series": { "type": "integer", "description": "How many series have it." } },
                            "required": ["value", "series"]
                        }
                    }
                },
                "required": ["distinct", "values"]
            }
        },
        "built_in": { "type": "boolean", "description": "Whether the Encore runtime records it." },
        "stats": stats,
        "trend": trend
    });
    let signal = json!({ "type": "string", "enum": ["logs", "spans", "metrics"], "description": "Telemetry signal to inspect: logs, spans, or metrics." });
    let metric = json!({ "type": "string", "description": "Filter to a single metric's series (only used when `signal` is \"metrics\")." });
    let since = json!({ "type": "string", "description": "Lookback window up to now (e.g. \"30s\", \"5m\", \"2h\"). Defaults to 1h." });
    let after = json!({ "type": "string", "description": "Pagination cursor from the previous response's `next` field." });
    let next = json!({ "type": "string", "description": "Pagination cursor to pass as `after` to fetch the next page." });
    let scopes = json!({
        "type": "array",
        "items": { "type": "string", "enum": ["log", "point", "resource", "scope", "span"] },
        "description": "Where the attribute appears on matching records: on the record itself (`log`, `point`, `span`), its `resource`, or its instrumentation `scope`."
    });
    let count = json!({ "type": "integer", "description": "How many records carry it." });
    let distinct = json!({ "type": "integer", "description": "How many values it has." });
    let value = json!({
        "type": "object",
        "properties": {
            "value": { "type": "string", "description": "As text." },
            "count": { "type": "integer" },
            "clipped": { "type": "boolean", "description": "True if `value` was truncated; `attributes` filters match the full untruncated value." }
        },
        "required": ["value", "count"]
    });
    vec![
        json!({
            "name": "logs",
            "description": "Query the app's stored events, ordered oldest first. Returns the most \
                recent `limit` events, or older events before `before` for paging backward. With \
                `after`, returns events after that cursor and optionally waits up to \
                `wait_seconds` for new events (pass `call`'s cursor to read a request's events \
                and what followed).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "trace_id": { "type": "string", "description": "Only records of this trace (hex)." },
                    "service": { "type": "string", "description": "Only records concerning this service." },
                    "level": { "type": "string", "enum": ["debug", "info", "warn", "error"], "description": "Only records at least this severe." },
                    "text": { "type": "string", "description": "Case-insensitive substring match." },
                    "attributes": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Only records whose own or resource attributes have these values; `otel.scope.name` is a line's logger." },
                    "kinds": {
                        "type": "array",
                        "items": { "type": "string", "enum": ["logs", "requests", "problems", "units", "reloads", "propagation", "policy"] },
                        "description": "Filter to specific event kinds (omit for all). `propagation` reports inter-service calls that lost request context (see the `propagation` tool); `policy` reports policy results per parse (see `policy_check`)."
                    },
                    "since": { "type": "string", "description": "Lookback window (e.g. \"30s\", \"5m\", \"2h\"). Defaults to the current session when `after` and `before` are omitted." },
                    "after": { "type": "integer", "description": "Cursor from a previous response to fetch newer events." },
                    "before": { "type": "integer", "description": "Cursor from a previous response's `older` field to page backward." },
                    "wait_seconds": { "type": "integer", "description": "With `after`, wait up to this many seconds for new events (max 300)." },
                    "limit": { "type": "integer", "description": "At most this many events. Defaults to 500." },
                    "all": { "type": "boolean", "description": "Include routine startup output and daemon narration." }
                }
            },
            "outputSchema": {
                "type": "object",
                "properties": {
                    "records": {
                        "type": "array",
                        "description": "Matching records in chronological order, formatted like `encore run --json`: timestamp (`ts`), `entry` (a request, startup, etc.), nesting `depth`, event type (`ev`), and event-specific fields.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "ts": { "type": "string", "description": "RFC 3339." },
                                "entry": { "type": "string" },
                                "depth": { "type": "integer" },
                                "ev": { "type": "string" }
                            },
                            "required": ["ts", "entry", "depth", "ev"],
                            "additionalProperties": true
                        }
                    },
                    "cursor": { "type": "integer", "description": "The next call's `after`." },
                    "older": { "type": "integer", "description": "Cursor to pass as `before` to page backward when older records were omitted." },
                    "truncated": truncated("True if more records matched than could be returned; use `older` (as `before`) or `cursor` (as `after`) to fetch the rest.")
                },
                "required": ["records", "cursor"]
            },
            "annotations": read_only,
        }),
        json!({
            "name": "traces_list",
            "description": "Stored traces, newest first, a page at a time.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "service": { "type": "string", "description": "Only traces whose request entered this service." },
                    "routes": { "type": "array", "items": { "type": "string" }, "description": "Only traces with one of these routes." },
                    "errors": { "type": "boolean", "description": "Only traces that failed." },
                    "min_duration_ms": { "type": "integer", "description": "Only traces that took at least this long." },
                    "trace_id": { "type": "string", "description": "Only traces whose id contains this." },
                    "attributes": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Only traces with a span (or its resource) or a log line having these attributes." },
                    "limit": { "type": "integer", "description": "Defaults to 20." },
                    "before": { "type": "string", "description": "Pagination cursor from the previous response's `next` field." }
                }
            },
            "outputSchema": {
                "type": "object",
                "properties": {
                    "traces": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "trace_id": { "type": "string" },
                                "service": { "type": "string", "description": "The service that handled its request." },
                                "route": { "type": "string" },
                                "root": { "type": "string", "description": "The root span's name." },
                                "started": { "type": "string", "description": "RFC 3339." },
                                "duration_ms": { "type": "number" },
                                "spans": { "type": "integer" },
                                "logs": { "type": "integer" },
                                "payloads": { "type": "integer" },
                                "error": { "type": "boolean", "description": "True if any span failed with an error status (excluding client spans where a service returned a 4xx response)." },
                                "status_code": { "type": "integer", "description": "The request's HTTP status." },
                                "kind": { "type": "string", "enum": ["http", "grpc", "graphql", "pubsub"], "description": "Protocol handled by the root span; omitted if unknown." },
                                "method": { "type": "string", "description": "The request's HTTP method." },
                                "path": { "type": "string", "description": "The path requested, as the service that handled it saw it." },
                                "grpc_status_code": { "type": "integer", "description": "A gRPC call's status; 0 is OK." },
                                "graphql": {
                                    "type": "object",
                                    "description": "A GraphQL request's operation.",
                                    "properties": {
                                        "type": { "type": "string", "enum": ["query", "mutation", "subscription"] },
                                        "name": { "type": "string" },
                                        "error_count": { "type": "integer", "description": "The errors its response listed." }
                                    }
                                },
                                "gateway": { "type": "string", "description": "Gateway the request entered through; omitted if not routed via a gateway." },
                                "caller": {
                                    "type": "object",
                                    "description": "Origin of the request; omitted for non-request traces.",
                                    "properties": {
                                        "kind": { "type": "string", "enum": ["dashboard", "mcp", "cli", "external"] },
                                        "name": { "type": "string", "description": "An MCP client's name, or the CLI command that called." },
                                        "user_agent": { "type": "string" }
                                    }
                                }
                            },
                            "required": ["trace_id", "service", "route", "root", "started", "duration_ms", "spans", "logs", "payloads", "error"]
                        }
                    },
                    "next": { "type": "string", "description": "The next page's `before`." }
                },
                "required": ["traces"]
            },
            "annotations": read_only,
            "_meta": apps::tool_meta(apps::TRACE),
        }),
        json!({
            "name": "traces_get",
            "description": "Get a stored trace as a span tree, including nested child spans, log \
                lines, captured payloads (bodies and messages), and any unattached records. Spans \
                are ordered by start time and records chronologically, with timestamps in ms \
                relative to `started`; `self_ms` excludes time spent in child spans. `call` \
                returns the trace ID for the request it made.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "trace_id": { "type": "string", "description": "The trace (32 hex digits)." },
                    "headers": { "type": "boolean", "description": "Include spans' `http.request.header.*` and `http.response.header.*` attributes. Defaults to false." }
                },
                "required": ["trace_id"]
            },
            "outputSchema": {
                "type": "object",
                "$defs": {
                    "record": record,
                    "span": {
                        "type": "object",
                        "properties": {
                            "span_id": { "type": "string" },
                            "name": { "type": "string" },
                            "resource": { "type": "integer", "description": "Its resource's `id`." },
                            "scope": { "type": "string", "description": "Its instrumentation scope." },
                            "kind": { "type": "string", "enum": ["internal", "server", "client", "producer", "consumer", "unspecified"] },
                            "start_ms": { "type": "number" },
                            "duration_ms": { "type": "number" },
                            "self_ms": { "type": "number", "description": "Span duration minus time spent in child spans." },
                            "status": { "type": "string", "enum": ["ok", "error", "unset"] },
                            "status_message": { "type": "string" },
                            "attributes": attributes,
                            "events": {
                                "type": "array",
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "name": { "type": "string" },
                                        "time_ms": { "type": "number" },
                                        "attributes": attributes
                                    },
                                    "required": ["name", "time_ms", "attributes"]
                                }
                            },
                            "parent_missing": { "type": "boolean", "description": "A root whose parent span is not stored." },
                            "logs": { "type": "array", "items": { "$ref": "#/$defs/record" }, "description": "Log lines recorded in it." },
                            "payloads": { "type": "array", "items": { "$ref": "#/$defs/record" }, "description": "Content it captured: a body, a message." },
                            "children": { "type": "array", "items": { "$ref": "#/$defs/span" } },
                            "omitted": { "type": "integer", "description": "Number of descendant spans omitted due to size limits." }
                        },
                        "required": ["span_id", "name", "resource", "scope", "kind", "start_ms", "duration_ms", "self_ms", "status", "attributes"]
                    }
                },
                "properties": {
                    "trace_id": { "type": "string" },
                    "started": { "type": "string", "description": "RFC 3339." },
                    "duration_ms": { "type": "number" },
                    "resources": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": { "id": { "type": "integer" }, "attributes": attributes },
                            "required": ["id", "attributes"]
                        }
                    },
                    "spans": { "type": "array", "items": { "$ref": "#/$defs/span" }, "description": "The roots." },
                    "logs": { "type": "array", "items": { "$ref": "#/$defs/record" }, "description": "Log lines in no stored span." },
                    "payloads": { "type": "array", "items": { "$ref": "#/$defs/record" }, "description": "Captured content in no stored span." },
                    "truncated": truncated("True if trailing spans or records (depth-first) were omitted due to size limits.")
                },
                "required": ["trace_id", "started", "duration_ms", "resources", "spans"]
            },
            "annotations": read_only,
            "_meta": apps::tool_meta(apps::TRACE),
        }),
        json!({
            "name": "metrics_list",
            "description": format!("List metrics reported by the app's services and declared Encore \
                metrics (including built-ins), with kind, unit, services, series attributes, \
                window stats, and a {LIST_TREND_BUCKETS}-bucket trend. `rate` is per second over \
                the window (counter increase or histogram observations); gauges report their last \
                value, and `exemplar_trace_id` links to the trace with the largest sampled value."),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "since": { "type": "string", "description": "Lookback window up to now (e.g. \"30s\", \"5m\", \"1h\"). Defaults to 5m; metrics are retained for 1 hour." }
                }
            },
            "outputSchema": {
                "type": "object",
                "properties": {
                    "start": start,
                    "step_ms": step_ms,
                    "metrics": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": descriptor,
                            "required": ["name", "kind", "series", "built_in", "trend"]
                        }
                    },
                    "truncated": truncated("True if additional metrics were omitted (sorted by name).")
                },
                "required": ["start", "step_ms", "metrics"]
            },
            "annotations": read_only,
            "_meta": apps::tool_meta(apps::METRICS),
        }),
        json!({
            "name": "metrics_get",
            "description": "Get time series for a single metric, ordered most active first, with \
                unit, attributes, window stats (to 6 significant digits), and a bucketed trend \
                (`step_ms` from `start`, null before the first data point). Counter and histogram \
                rates/trends are per second; gauges report the last value in each step. \
                `exemplar_trace_id` links to the trace with the largest sampled value.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "The metric, as `metrics_list` names it." },
                    "attributes": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Only series with these attributes." },
                    "group_by": { "type": "array", "items": { "type": "string" }, "description": "Aggregate series while grouping by these attribute keys. Pass an empty array to combine all series; omit to keep series separated by service, scope, and point attributes." },
                    "since": { "type": "string", "description": "The window, up to now. Defaults to 5m." },
                    "step": { "type": "string", "description": "Trend bucket interval, e.g. \"30s\". Defaults to 1/30 of the window (minimum 5s, max 200 buckets)." }
                },
                "required": ["name"]
            },
            "outputSchema": {
                "type": "object",
                "properties": {
                    "start": start,
                    "step_ms": step_ms,
                    "series": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "attributes": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Distinguishing attributes for this series, with string values." },
                                "unit": { "type": "string" },
                                "stats": stats,
                                "trend": trend
                            },
                            "required": ["attributes", "stats", "trend"]
                        }
                    },
                    "truncated": truncated("True if less-active series were omitted due to size limits.")
                },
                "required": ["start", "step_ms", "series"]
            },
            "annotations": read_only,
            "_meta": apps::tool_meta(apps::METRICS),
        }),
        json!({
            "name": "attributes_list",
            "description": format!("List attribute keys recorded on logs, spans, or metric series \
                in a window, ordered by frequency (paginated), showing keys usable in \
                `attributes` filters. Includes up to {ALL_VALUES_UP_TO} values (or the top \
                {VALUES_PER_KEY} most frequent) and a `distinct` count; use `attributes_get` to \
                page through all values. Span HTTP headers are grouped under `http.request.header.*` and \
                `http.response.header.*` unless `prefix` targets a specific header."),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "signal": signal.clone(),
                    "metric": metric.clone(),
                    "prefix": { "type": "string", "description": "Only keys starting with this." },
                    "since": since.clone(),
                    "limit": { "type": "integer", "description": "Keys per page. Defaults to 50." },
                    "after": after.clone()
                },
                "required": ["signal"]
            },
            "outputSchema": {
                "type": "object",
                "properties": {
                    "keys": {
                        "type": "array",
                        "description": "The most carried first, then by key.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "key": { "type": "string" },
                                "scopes": scopes.clone(),
                                "count": count.clone(),
                                "distinct": distinct.clone(),
                                "values": {
                                    "type": "array",
                                    "description": format!("Each of up to {ALL_VALUES_UP_TO}, or the {VALUES_PER_KEY} most frequent; the most frequent first."),
                                    "items": value.clone()
                                }
                            },
                            "required": ["key", "scopes", "count", "distinct", "values"]
                        }
                    },
                    "next": next.clone()
                },
                "required": ["keys"]
            },
            "annotations": read_only,
        }),
        json!({
            "name": "attributes_get",
            "description": "Get paginated values for a single attribute key on logs, spans, or \
                metric series, ordered most frequent first. For header families \
                (`http.request.header.*` or `http.response.header.*`), returns the header names; \
                for a specific header key, returns its values.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "signal": signal,
                    "key": { "type": "string", "description": "The key, as `attributes_list` names it, or a header key." },
                    "metric": metric,
                    "prefix": { "type": "string", "description": "Only values starting with this." },
                    "since": since,
                    "limit": { "type": "integer", "description": "Values per page. Defaults to 100." },
                    "after": after
                },
                "required": ["signal", "key"]
            },
            "outputSchema": {
                "type": "object",
                "properties": {
                    "key": { "type": "string" },
                    "scopes": scopes,
                    "count": count,
                    "distinct": distinct,
                    "values": {
                        "type": "array",
                        "description": "The most frequent first, then by value.",
                        "items": value
                    },
                    "next": next
                },
                "required": ["key", "scopes", "count", "distinct", "values"]
            },
            "annotations": read_only,
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use encore_telemetry::otlp::common::v1::AnyValue;

    #[test]
    fn a_logs_filter_is_its_arguments() {
        let args = json!({
            "trace_id": "ab",
            "level": "warn",
            "kinds": ["requests"],
            "attributes": { "order.id": "7", "attempt": 2 },
        });
        let filter = log_filter(args.as_object().unwrap()).unwrap();
        assert_eq!(filter.trace_id, "ab");
        assert_eq!(
            filter.min_level.as_known(),
            Some(v3::LogLevel::LOG_LEVEL_WARN)
        );
        assert_eq!(filter.events, [codec::REQUEST_START, codec::REQUEST_END]);
        let attributes: Vec<_> = filter
            .attributes
            .iter()
            .map(|a| (a.key.as_str(), a.value.as_str()))
            .collect();
        assert_eq!(attributes, [("order.id", "7"), ("attempt", "2")]);

        let unknown = json!({ "kinds": ["nope"] });
        assert!(log_filter(unknown.as_object().unwrap()).is_err());
    }

    #[test]
    fn a_logs_call_reads_the_most_recent_unless_after() {
        let request = |args: Value| logs_request(args.as_object().unwrap()).unwrap();
        let latest = request(json!({ "limit": 5 }));
        assert!(latest.newest);
        assert_eq!(
            (latest.session, latest.after, latest.limit),
            (Some(0), None, 5)
        );
        let latest = request(json!({ "since": "5m" }));
        assert!(latest.newest);
        assert!(latest.session.is_none());
        let following = request(json!({ "after": 7 }));
        assert!(!following.newest);
        assert_eq!((following.session, following.after), (None, Some(7)));
        // Paging back: the newest before it, of any session.
        let older = request(json!({ "before": 7 }));
        assert!(older.newest);
        assert_eq!((older.session, older.before), (None, Some(7)));
    }

    /// A line logged at `seq`, its text starting with it.
    fn line(seq: u64) -> Stored {
        use crate::daemon::pb;
        let message = pb::RunMessage {
            ts_unix_ms: 1_000 + seq,
            msg: Some(pb::run_message::Msg::Log(pb::RunLog {
                service: "orders".into(),
                level: pb::RunLogLevel::Info as i32,
                message: format!("{seq} {}", "x".repeat(100)),
                ..Default::default()
            })),
        };
        (
            seq,
            crate::run_ui::to_event(message).unwrap(),
            String::new(),
        )
    }

    /// Whether `record` is of the line logged at `seq`.
    fn is_line(record: &Value, seq: u64) -> bool {
        record.to_string().contains(&format!("\"{seq} x"))
    }

    #[test]
    fn an_answer_holds_the_events_that_fit() {
        let events: Vec<_> = (1..=10).map(line).collect();
        for latest in [false, true] {
            let (whole, shown) = fitted(&events, true, MAX_TEXT, latest);
            assert_eq!(shown, 10);
            assert_eq!(whole.len(), 10);
            let (part, shown) = fitted(&events, true, 600, latest);
            assert!((1..10).contains(&shown), "{shown}");
            assert!(json_len(&part) <= 600, "{part:?}");
            assert_eq!(part.len(), shown);
            // The oldest after a cursor, else the newest.
            let (first, last) = match latest {
                false => (1, shown as u64),
                true => (11 - shown as u64, 10),
            };
            assert!(is_line(&part[0], first), "{latest}: {part:?}");
            assert!(is_line(&part[shown - 1], last), "{latest}: {part:?}");
            // One at least, whatever it takes.
            assert_eq!(fitted(&events, true, 1, latest).1, 1);
        }

        // The cursor is after the last shown.
        let answer = logs_json(&events, true, 99, false, 0, false);
        assert_eq!(answer["cursor"], 99);
        assert!(answer.get("truncated").is_none(), "{answer}");
        conforms("logs", &answer);
        let few: Vec<_> = (1..=400).map(line).collect();
        let answer = logs_json(&few, true, 999, false, 0, false);
        assert_eq!(answer["truncated"], true);
        let shown = answer["records"].as_array().unwrap().len() as u64;
        assert_eq!(answer["cursor"], shown, "{shown}");
        assert!(answer.to_string().len() <= MAX_TEXT);

        // The most recent: older ones are left out, and the cursor is after
        // the newest; `older` is the oldest shown, to page back from.
        let answer = logs_json(&few, true, 999, false, 0, true);
        assert_eq!(answer["truncated"], true);
        assert_eq!(answer["cursor"], 999);
        let records = answer["records"].as_array().unwrap();
        assert!(is_line(records.last().unwrap(), 400), "{answer}");
        assert_eq!(answer["older"], 401 - records.len() as u64, "{answer}");
        assert!(answer.to_string().len() <= MAX_TEXT);
        conforms("logs", &answer);
        // All shown, but the store left older ones out: its `older`.
        let answer = logs_json(&events, true, 99, true, 1, true);
        assert_eq!(answer["older"], 1);
        conforms("logs", &answer);
        // Nothing left out.
        let answer = logs_json(&events, true, 99, false, 0, true);
        assert!(answer.get("older").is_none(), "{answer}");
    }

    #[test]
    fn a_record_is_in_the_entry_the_store_put_it_in() {
        use crate::daemon::pb;
        let trace = "d5bdf04e000000000000000000000001";
        // A line read without the start of its request, which a filter left
        // out.
        let message = pb::RunMessage {
            ts_unix_ms: 1_000,
            msg: Some(pb::run_message::Msg::Log(pb::RunLog {
                service: "users".into(),
                level: pb::RunLogLevel::Info as i32,
                message: "signed in".into(),
                trace_id: trace.into(),
                span_id: "00000000000000a1".into(),
                ..Default::default()
            })),
        };
        let event = crate::run_ui::to_event(message).unwrap();
        let (records, _) = fitted(&[(1, event, "req/d5bdf04e".into())], true, MAX_TEXT, false);
        let line = &records[0];
        assert_eq!(line["entry"], "req/d5bdf04e", "{line}");
        assert_eq!(line["trace"], trace, "{line}");
    }

    #[test]
    fn a_records_logger_is_named() {
        use crate::daemon::pb;
        let message = pb::RunMessage {
            ts_unix_ms: 1_000,
            msg: Some(pb::run_message::Msg::Log(pb::RunLog {
                service: "users".into(),
                message: "signed in".into(),
                logger: "auth".into(),
                ..Default::default()
            })),
        };
        let event = crate::run_ui::to_event(message).unwrap();
        let (records, _) = fitted(&[(1, event, String::new())], true, MAX_TEXT, false);
        assert_eq!(records[0]["logger"], "auth", "{}", records[0]);
    }

    fn attribute_key(key: &str, values: &[(&str, u64)]) -> v3::AttributeKey {
        v3::AttributeKey {
            key: key.into(),
            scopes: vec!["log".into(), "resource".into()],
            count: values.iter().map(|(_, n)| n).sum(),
            distinct: values.len() as u64,
            values: values
                .iter()
                .map(|(value, count)| v3::AttributeValue {
                    value: (*value).into(),
                    count: *count,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    #[test]
    fn a_page_of_keys_says_where_the_next_starts() {
        let listed = v3::ListAttributesResponse::default();
        let answer = keys_json(&listed, BUDGET);
        assert_eq!(answer, json!({ "keys": [] }));
        conforms("attributes_list", &answer);

        let listed = v3::ListAttributesResponse {
            keys: vec![
                attribute_key("tier", &[("gold", 3)]),
                attribute_key("order.id", &[("7", 2)]),
            ],
            next_cursor: "2-6f72646572".into(),
            ..Default::default()
        };
        let answer = keys_json(&listed, BUDGET);
        assert_eq!(answer["keys"][0]["scopes"], json!(["log", "resource"]));
        assert_eq!(
            answer["keys"][0]["values"][0],
            json!({ "value": "gold", "count": 3 })
        );
        assert_eq!(answer["next"], "2-6f72646572");
        conforms("attributes_list", &answer);

        // What does not fit is the next page.
        let first = keys_json(&listed, BUDGET)["keys"][0].to_string().len();
        let answer = keys_json(&listed, first + 4);
        assert_eq!(answer["keys"].as_array().unwrap().len(), 1);
        let next = attribute_cursor(3, "tier");
        assert_eq!(answer["next"], next);
        conforms("attributes_list", &answer);
    }

    #[test]
    fn a_page_of_values_says_where_the_next_starts() {
        let got = v3::GetAttributeResponse {
            key: Some(attribute_key("tier", &[("gold", 3), ("silver", 1)])).into(),
            ..Default::default()
        };
        let answer = values_json(&got, BUDGET);
        assert_eq!(
            answer,
            json!({
                "key": "tier",
                "scopes": ["log", "resource"],
                "count": 4,
                "distinct": 2,
                "values": [{ "value": "gold", "count": 3 }, { "value": "silver", "count": 1 }],
            })
        );
        conforms("attributes_get", &answer);

        let answer = values_json(&got, answer.to_string().len() - 10);
        assert_eq!(answer["values"], json!([{ "value": "gold", "count": 3 }]));
        assert_eq!(answer["next"], attribute_cursor(3, "gold"));
        conforms("attributes_get", &answer);

        // A key none carries.
        let answer = values_json(&v3::GetAttributeResponse::default(), BUDGET);
        conforms("attributes_get", &answer);
    }

    #[test]
    fn a_value_cut_short_says_so() {
        let long = "x".repeat(2 * MAX_VALUE);
        let key = attribute_key("note", &[(&long, 2), ("short", 1)]);
        let got = v3::GetAttributeResponse {
            key: Some(key.clone()).into(),
            ..Default::default()
        };
        let listed = v3::ListAttributesResponse {
            keys: vec![key],
            ..Default::default()
        };
        for (tool, values) in [
            (
                "attributes_get",
                values_json(&got, BUDGET)["values"].clone(),
            ),
            (
                "attributes_list",
                keys_json(&listed, BUDGET)["keys"][0]["values"].clone(),
            ),
        ] {
            assert_eq!(values[0]["clipped"], true, "{tool}");
            assert!(values[0]["value"].as_str().unwrap().len() < long.len());
            assert!(values[1].get("clipped").is_none(), "{tool}");
            let schema = tools().into_iter().find(|t| t["name"] == tool).unwrap();
            let description = schema["outputSchema"].to_string();
            assert!(description.contains("clipped"), "{tool}");
        }
        conforms("attributes_get", &values_json(&got, BUDGET));
        conforms("attributes_list", &keys_json(&listed, BUDGET));
    }

    #[test]
    fn a_trace_limit_too_large_is_the_largest() {
        let limit = |json: Value| trace_limit(json.as_object().unwrap());
        assert_eq!(limit(json!({})), 20);
        assert_eq!(limit(json!({"limit": 5})), 5);
        assert_eq!(limit(json!({"limit": 4_294_967_296u64})), u32::MAX);
    }

    #[test]
    fn a_traces_filter_is_its_arguments() {
        let args = |json: Value| trace_filter(json.as_object().unwrap());
        assert_eq!(args(json!({})), v3::TraceFilter::default());
        assert_eq!(
            args(json!({
                "service": "store",
                "routes": ["/a"],
                "errors": true,
                "min_duration_ms": 100,
                "trace_id": "4f2a",
                "attributes": { "tier": "gold" },
            })),
            v3::TraceFilter {
                service: "store".to_string(),
                routes: vec!["/a".into()],
                errors_only: true,
                min_duration_nanos: 100_000_000,
                trace_id: "4f2a".into(),
                attributes: vec![v3::Attribute {
                    key: "tier".into(),
                    value: "gold".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }
        );
        // Asked for in milliseconds; any number a client sends is one.
        assert_eq!(
            args(json!({"min_duration_ms": u64::MAX})).min_duration_nanos,
            u64::MAX
        );
    }

    fn kv(key: &str, value: &str) -> KeyValue {
        KeyValue {
            key: key.into(),
            value: Some(AnyValue {
                value: Some(
                    encore_telemetry::otlp::common::v1::any_value::Value::StringValue(value.into()),
                ),
            }),
        }
    }

    /// An attribute of two values: an HTTP header's.
    fn accept() -> KeyValue {
        use encore_telemetry::otlp::common::v1::{ArrayValue, any_value::Value};
        let string = |s: &str| AnyValue {
            value: Some(Value::StringValue(s.into())),
        };
        KeyValue {
            key: "http.request.header.accept".into(),
            value: Some(AnyValue {
                value: Some(Value::ArrayValue(ArrayValue {
                    values: vec![string("text/html"), string("*/*")],
                })),
            }),
        }
    }

    /// A request's trace: its server span, a failed query in it, a line
    /// logged in the query's span, and the response body.
    fn trace() -> (Vec<ResourceSpans>, Vec<ResourceLogs>) {
        use encore_telemetry::otlp::logs::v1::ScopeLogs;
        use encore_telemetry::otlp::resource::v1::Resource;
        use encore_telemetry::otlp::trace::v1::{ScopeSpans, Status, span::SpanKind};
        const MS: u64 = 1_000_000;
        let resource = || {
            Some(Resource {
                attributes: vec![kv("service.name", "users")],
                ..Default::default()
            })
        };
        let root = Span {
            trace_id: vec![1; 16],
            span_id: vec![1; 8],
            name: "GET /users".into(),
            kind: SpanKind::Server as i32,
            start_time_unix_nano: 1_000 * MS,
            end_time_unix_nano: 1_010 * MS,
            attributes: vec![kv("http.route", "/users"), accept()],
            ..Default::default()
        };
        let query = Span {
            span_id: vec![2; 8],
            parent_span_id: vec![1; 8],
            name: "SELECT users".into(),
            kind: SpanKind::Client as i32,
            start_time_unix_nano: 1_002 * MS,
            end_time_unix_nano: 1_005 * MS,
            attributes: vec![kv("db.system", "postgresql")],
            status: Some(Status {
                code: status::StatusCode::Error as i32,
                message: "no such table".into(),
            }),
            ..root.clone()
        };
        let line = LogRecord {
            time_unix_nano: 1_003 * MS,
            severity_number: 13,
            body: Some(AnyValue {
                value: Some(
                    encore_telemetry::otlp::common::v1::any_value::Value::StringValue(
                        "retrying".into(),
                    ),
                ),
            }),
            span_id: vec![2; 8],
            ..Default::default()
        };
        let body = LogRecord {
            time_unix_nano: 1_009 * MS,
            event_name: encore_telemetry::semconv::event::ENCORE_PAYLOAD.into(),
            body: Some(AnyValue {
                value: Some(
                    encore_telemetry::otlp::common::v1::any_value::Value::StringValue("[]".into()),
                ),
            }),
            span_id: vec![1; 8],
            ..Default::default()
        };
        let spans = vec![ResourceSpans {
            resource: resource(),
            scope_spans: vec![ScopeSpans {
                spans: vec![root, query],
                ..Default::default()
            }],
            ..Default::default()
        }];
        let logs = vec![ResourceLogs {
            resource: resource(),
            scope_logs: vec![ScopeLogs {
                scope: Some(encore_telemetry::otlp::common::v1::InstrumentationScope {
                    name: "billing".into(),
                    ..Default::default()
                }),
                log_records: vec![line, body],
                ..Default::default()
            }],
            ..Default::default()
        }];
        (spans, logs)
    }

    #[test]
    fn a_trace_reads_as_its_resources_then_its_spans_with_their_records() {
        let (spans, logs) = trace();
        let flat = Flat::of(&spans, &logs);
        let trace = flat.json("ab", BUDGET, true);
        conforms("traces_get", &trace);
        assert_eq!(trace["trace_id"], "ab");
        assert_eq!(trace["started"], encore_run_model::to_rfc3339(1_000));
        assert_eq!(trace["duration_ms"], 10.0);
        // One resource, which the spans and the line share.
        assert_eq!(
            trace["resources"],
            json!([{ "id": 0, "attributes": { "service.name": "users" } }])
        );
        // One root, the query under it.
        assert_eq!(trace["spans"].as_array().unwrap().len(), 1);
        let root = &trace["spans"][0];
        assert_eq!(root["name"], "GET /users");
        assert_eq!(root["kind"], "server");
        assert_eq!(root["start_ms"], 0.0);
        assert_eq!(root["self_ms"], 7.0);
        assert!(root.get("parent_missing").is_none(), "{root}");
        assert!(root.get("parent_span_id").is_none(), "{root}");
        assert_eq!(
            root["attributes"]["http.request.header.accept"],
            json!(["text/html", "*/*"])
        );
        assert_eq!(root["children"].as_array().unwrap().len(), 1);
        let query = &root["children"][0];
        assert_eq!(query["start_ms"], 2.0);
        assert_eq!(query["duration_ms"], 3.0);
        assert_eq!(query["self_ms"], 3.0);
        assert_eq!(query["status"], "error");
        assert_eq!(query["status_message"], "no such table");
        assert!(query.get("children").is_none(), "{query}");
        // The line in the query's span, under it.
        assert_eq!(query["logs"].as_array().unwrap().len(), 1);
        let line = &query["logs"][0];
        assert_eq!(line["resource"], 0);
        assert_eq!(line["time_ms"], 3.0);
        assert_eq!(line["level"], "warn");
        assert_eq!(line["body"], "retrying");
        assert!(line.get("span_id").is_none(), "{line}");
        assert_eq!(line["scope"], "billing");
        // Captured content in the root's span, not a line.
        assert_eq!(root["payloads"][0]["body"], "[]");
        assert!(root.get("logs").is_none(), "{root}");
        // Every record is in a stored span.
        assert!(trace.get("logs").is_none(), "{trace}");
        assert!(trace.get("payloads").is_none(), "{trace}");
        assert!(trace.get("truncated").is_none(), "{trace}");
    }

    const MS: u64 = 1_000_000;

    /// A trace of `spans`, each its id, its parent's (0 for none), and when
    /// it started and ended in ms; and of `records`, each the id of its span
    /// (0 for none), when in ms, and whether it is a payload.
    fn shaped(
        spans: &[(u8, u8, u64, u64)],
        records: &[(u8, u64, bool)],
    ) -> (Vec<ResourceSpans>, Vec<ResourceLogs>) {
        use encore_telemetry::otlp::logs::v1::ScopeLogs;
        use encore_telemetry::otlp::trace::v1::ScopeSpans;
        let id = |id: u8| match id {
            0 => Vec::new(),
            id => vec![id; 8],
        };
        let spans = spans
            .iter()
            .map(|&(span, parent, start, end)| Span {
                trace_id: vec![1; 16],
                span_id: id(span),
                parent_span_id: id(parent),
                name: format!("s{span}"),
                start_time_unix_nano: start * MS,
                end_time_unix_nano: end * MS,
                ..Default::default()
            })
            .collect();
        let records = records
            .iter()
            .map(|&(span, at, payload)| LogRecord {
                time_unix_nano: at * MS,
                span_id: id(span),
                event_name: match payload {
                    true => encore_telemetry::semconv::event::ENCORE_PAYLOAD.into(),
                    false => String::new(),
                },
                ..Default::default()
            })
            .collect();
        (
            vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans,
                    ..Default::default()
                }],
                ..Default::default()
            }],
            vec![ResourceLogs {
                scope_logs: vec![ScopeLogs {
                    log_records: records,
                    ..Default::default()
                }],
                ..Default::default()
            }],
        )
    }

    /// The span ids of `spans` and those under them, depth first.
    fn preorder(spans: &Value) -> Vec<String> {
        let mut ids = Vec::new();
        for span in spans.as_array().into_iter().flatten() {
            ids.push(span["span_id"].as_str().unwrap().to_string());
            ids.extend(preorder(&span["children"]));
        }
        ids
    }

    #[test]
    fn a_traces_spans_nest_by_parent_in_start_order() {
        let (spans, logs) = shaped(
            &[(1, 0, 0, 10), (3, 1, 5, 6), (2, 1, 1, 4), (4, 2, 2, 3)],
            &[],
        );
        let trace = Flat::of(&spans, &logs).json("ab", BUDGET, false);
        conforms("traces_get", &trace);
        let hex = |id: u8| format!("{id:02x}").repeat(8);
        assert_eq!(preorder(&trace["spans"]), [1, 2, 4, 3].map(hex));
        let root = &trace["spans"][0];
        assert_eq!(root["children"][0]["span_id"], hex(2));
        assert_eq!(root["children"][0]["children"][0]["span_id"], hex(4));
        assert_eq!(root["children"][1]["span_id"], hex(3));
        // Children are spans as the roots are.
        let mut bad = trace.clone();
        bad["spans"][0]["children"][0]["children"][0]
            .as_object_mut()
            .unwrap()
            .remove("self_ms");
        let schema = &tools()
            .into_iter()
            .find(|t| t["name"] == "traces_get")
            .unwrap()["outputSchema"];
        assert!(matches(schema, schema, &bad, "$").is_err());
    }

    #[test]
    fn a_record_is_under_its_span_when_that_is_stored() {
        let (spans, logs) = shaped(
            &[(1, 0, 0, 10), (2, 1, 1, 4)],
            &[(2, 2, false), (1, 5, true), (9, 6, false), (0, 7, true)],
        );
        let trace = Flat::of(&spans, &logs).json("ab", BUDGET, false);
        conforms("traces_get", &trace);
        let root = &trace["spans"][0];
        let child = &root["children"][0];
        assert_eq!(child["logs"][0]["time_ms"], 2.0);
        assert!(child["logs"][0].get("span_id").is_none());
        assert_eq!(root["payloads"][0]["time_ms"], 5.0);
        assert!(root["payloads"][0].get("span_id").is_none());
        // In a span not stored, or in none: at the top, with its span id.
        assert_eq!(trace["logs"].as_array().unwrap().len(), 1);
        assert_eq!(trace["logs"][0]["span_id"], "09".repeat(8));
        assert_eq!(trace["payloads"].as_array().unwrap().len(), 1);
        assert!(trace["payloads"][0].get("span_id").is_none());
    }

    #[test]
    fn a_spans_own_time_is_what_its_children_together_do_not_cover() {
        let self_ms = |children: &[(u64, u64)]| {
            let mut spans = vec![(1, 0, 0, 10)];
            spans.extend(
                children
                    .iter()
                    .enumerate()
                    .map(|(i, &(from, to))| (i as u8 + 2, 1, from, to)),
            );
            let (spans, logs) = shaped(&spans, &[]);
            Flat::of(&spans, &logs).json("ab", BUDGET, false)["spans"][0]["self_ms"].clone()
        };
        assert_eq!(self_ms(&[]), 10.0);
        // One after the other.
        assert_eq!(self_ms(&[(1, 3), (4, 6)]), 6.0);
        // At once: 1 to 7 is covered, not 4 + 4.
        assert_eq!(self_ms(&[(1, 5), (3, 7)]), 4.0);
        // One within another.
        assert_eq!(self_ms(&[(1, 9), (2, 3)]), 2.0);
        // Past the span's end: only what is within it.
        assert_eq!(self_ms(&[(8, 15)]), 8.0);
        assert_eq!(self_ms(&[(0, 20), (1, 2)]), 0.0);
    }

    #[test]
    fn a_span_whose_parent_is_not_stored_is_a_root_that_says_so() {
        let (spans, logs) = shaped(&[(1, 7, 0, 10), (2, 1, 1, 4), (3, 0, 5, 6)], &[]);
        let trace = Flat::of(&spans, &logs).json("ab", BUDGET, false);
        conforms("traces_get", &trace);
        let roots = trace["spans"].as_array().unwrap();
        assert_eq!(roots.len(), 2);
        assert_eq!(roots[0]["span_id"], "01".repeat(8));
        assert_eq!(roots[0]["parent_missing"], true);
        assert!(roots[0]["children"][0].get("parent_missing").is_none());
        assert!(roots[1].get("parent_missing").is_none(), "{}", roots[1]);
    }

    #[test]
    fn spans_in_a_cycle_of_parents_are_not_lost() {
        let (spans, logs) = shaped(&[(1, 2, 0, 10), (2, 1, 1, 4)], &[]);
        let trace = Flat::of(&spans, &logs).json("ab", BUDGET, false);
        conforms("traces_get", &trace);
        assert_eq!(preorder(&trace["spans"]).len(), 2, "{trace}");
    }

    #[test]
    fn a_cut_trace_keeps_its_first_spans_depth_first_and_counts_the_rest() {
        let (spans, logs) = shaped(
            &[
                (1, 0, 0, 10),
                (2, 1, 1, 4),
                (4, 2, 2, 3),
                (3, 1, 5, 9),
                (5, 3, 6, 7),
            ],
            &[(4, 2, false), (5, 6, false)],
        );
        let flat = Flat::of(&spans, &logs);
        let whole = preorder(&flat.json("ab", BUDGET, false)["spans"]);
        // Each budget keeps a prefix of the spans depth first; the spans cut
        // under a kept one are its `omitted`.
        fn omitted(spans: &Value) -> u64 {
            spans
                .as_array()
                .into_iter()
                .flatten()
                .map(|s| s["omitted"].as_u64().unwrap_or(0) + omitted(&s["children"]))
                .sum()
        }
        let mut seen = std::collections::BTreeSet::new();
        for budget in (0..2_000).step_by(10) {
            let cut = flat.json("ab", budget, false);
            conforms("traces_get", &cut);
            let kept = preorder(&cut["spans"]);
            assert_eq!(kept, whole[..kept.len()], "{budget}: {cut}");
            assert!(cut.to_string().len() <= budget + 256, "{budget}: {cut}");
            if kept.len() == whole.len() && cut.get("truncated").is_none() {
                continue;
            }
            assert_eq!(cut["truncated"], true, "{budget}: {cut}");
            if !kept.is_empty() {
                assert_eq!(kept.len() as u64 + omitted(&cut["spans"]), 5, "{cut}");
            }
            seen.insert(kept.len());
        }
        // Down to the root alone, and none.
        assert!(seen.is_superset(&[0, 1, 2, 3, 4].into()), "{seen:?}");
        let cut = (0..2_000)
            .map(|budget| flat.json("ab", budget, false))
            .find(|cut| preorder(&cut["spans"]).len() == 3)
            .unwrap();
        assert_eq!(cut["spans"][0]["omitted"], 2, "{cut}");
        assert!(cut["spans"][0]["children"][0].get("omitted").is_none());
    }

    #[test]
    fn a_trace_has_at_most_max_spans() {
        let mut shape = vec![(1, 0, 0, 10)];
        shape.extend((0..MAX_SPANS).map(|_| (2, 1, 1, 2)));
        let (mut spans, logs) = shaped(&shape, &[]);
        // Distinct ids for the children, past what a byte holds.
        for (i, span) in spans[0].scope_spans[0].spans.iter_mut().enumerate().skip(1) {
            span.span_id = (i as u64 + 1).to_be_bytes().to_vec();
        }
        let trace = Flat::of(&spans, &logs).json("ab", usize::MAX, false);
        assert_eq!(preorder(&trace["spans"]).len(), MAX_SPANS);
        assert_eq!(trace["spans"][0]["omitted"], 1);
        assert_eq!(trace["truncated"], true);
    }

    #[test]
    fn a_traces_resources_have_their_long_values_cut_and_count_to_its_size() {
        let (mut spans, logs) = trace();
        let long = "x".repeat(MAX_VALUE * 2);
        spans[0]
            .resource
            .as_mut()
            .unwrap()
            .attributes
            .push(kv("host.name", &long));
        let flat = Flat::of(&spans, &logs);
        let trace = flat.json("ab", BUDGET, false);
        let value = trace["resources"][0]["attributes"]["host.name"]
            .as_str()
            .unwrap();
        assert!(value.len() < MAX_VALUE + 64, "{}", value.len());
        // A budget the resources alone take leaves no room for spans.
        let full = flat.json("ab", MAX_VALUE, false);
        assert_eq!(full["spans"], json!([]));
        assert_eq!(full["truncated"], true);
    }

    #[test]
    fn a_traces_headers_are_left_out_unless_asked_for() {
        let (spans, logs) = trace();
        let flat = Flat::of(&spans, &logs);
        let root = |headers| flat.json("ab", BUDGET, headers)["spans"][0].clone();
        let without = root(false);
        assert_eq!(without["attributes"], json!({ "http.route": "/users" }));
        assert!(
            root(true)["attributes"]
                .get("http.request.header.accept")
                .is_some()
        );
    }

    #[test]
    fn a_trend_steps_through_its_window() {
        let secs = Duration::from_secs;
        // A thirtieth of the window, at least 5 s.
        assert_eq!(trend_buckets(secs(300), None), 30);
        assert_eq!(trend_buckets(secs(60), None), 12);
        assert_eq!(trend_buckets(secs(300), Some(secs(30))), 10);
        assert_eq!(trend_buckets(secs(301), Some(secs(30))), 11);
        // At most 200 steps, at least one.
        assert_eq!(trend_buckets(secs(3600), Some(secs(1))), 200);
        assert_eq!(trend_buckets(secs(10), Some(secs(60))), 1);
    }

    #[test]
    fn the_metrics_tools_say_what_a_rate_and_a_trend_are() {
        for tool in tools() {
            let name = tool["name"].as_str().unwrap();
            if name.starts_with("metrics_") {
                let description = tool["description"].as_str().unwrap();
                assert!(description.contains("per second"), "{name}: {description}");
                assert!(description.contains("last value"), "{name}: {description}");
                assert!(
                    description.contains("`exemplar_trace_id`"),
                    "{name}: {description}"
                );
            }
        }
    }

    #[test]
    fn the_attributes_tools_say_how_many_values_a_key_has() {
        let tool = |name: &str| tools().into_iter().find(|t| t["name"] == name).unwrap();
        let list = tool("attributes_list");
        let description = list["description"].as_str().unwrap();
        for said in [
            format!("up to {ALL_VALUES_UP_TO}"),
            format!("{VALUES_PER_KEY} most frequent"),
            "`distinct`".into(),
            "`attributes_get`".into(),
            "http.request.header.*".into(),
        ] {
            assert!(description.contains(&said), "{said}: {description}");
        }
        let get = tool("attributes_get");
        assert_eq!(get["inputSchema"]["required"], json!(["signal", "key"]));
        let description = get["description"].as_str().unwrap();
        assert!(
            description.contains("http.request.header.*"),
            "{description}"
        );
    }

    #[test]
    fn a_metric_says_only_what_applies_to_it() {
        let gauge = v3::MetricDescriptor {
            name: "depth".into(),
            kind: v3::MetricKind::METRIC_KIND_GAUGE.into(),
            services: vec!["orders".into()],
            ..Default::default()
        };
        assert_eq!(
            descriptor_json(Some(&gauge)),
            json!({ "name": "depth", "kind": "gauge", "services": ["orders"] })
        );
        let counter = v3::MetricDescriptor {
            name: "orders".into(),
            kind: v3::MetricKind::METRIC_KIND_SUM.into(),
            temporality: v3::MetricTemporality::METRIC_TEMPORALITY_CUMULATIVE.into(),
            monotonic: true,
            unit: "{order}".into(),
            ..Default::default()
        };
        assert_eq!(
            descriptor_json(Some(&counter)),
            json!({
                "name": "orders",
                "kind": "sum",
                "unit": "{order}",
                "temporality": "cumulative",
                "monotonic": true,
            })
        );
        let stats = v3::MetricStats {
            increase: Some(3.0),
            rate: Some(0.01),
            min: Some(f64::NAN),
            trace_id: "ab".into(),
            ..Default::default()
        };
        assert_eq!(
            stats_json(&stats),
            json!({ "increase": 3.0, "rate": 0.01, "exemplar_trace_id": "ab" })
        );
    }

    #[test]
    fn a_number_has_at_most_six_significant_digits() {
        assert_eq!(significant(0.020499999999999935), 0.0205);
        assert_eq!(significant(1234567.0), 1234570.0);
        assert_eq!(significant(-0.000123456789), -0.000123457);
        assert_eq!(significant(3.0), 3.0);
        assert_eq!(significant(0.0), 0.0);
    }

    #[test]
    fn a_series_has_its_unit_and_rounded_numbers() {
        let series = v3::MetricSeries {
            metric: Some(v3::MetricDescriptor {
                name: "http.server.request.duration".into(),
                unit: "s".into(),
                ..Default::default()
            })
            .into(),
            stats: Some(v3::MetricStats {
                rate: Some(0.33333333333),
                distribution: Some(v3::Distribution {
                    count: 3,
                    p50: Some(0.020499999999999935),
                    ..Default::default()
                })
                .into(),
                trend: vec![f64::NAN, 1.0 / 3.0],
                ..Default::default()
            })
            .into(),
            ..Default::default()
        };
        let line = series_json(&series);
        assert_eq!(line["unit"], "s");
        assert_eq!(line["stats"]["rate"], 0.333333);
        assert_eq!(line["stats"]["distribution"]["p50"], 0.0205);
        assert_eq!(line["trend"], json!([null, 0.333333]));
        let answer = trended(1_000, 10_000, "series", [line].into_iter());
        assert_eq!(answer["start"], encore_run_model::to_rfc3339(1_000));
        assert_eq!(answer["step_ms"], 10_000);
        conforms("metrics_get", &answer);

        let value = |value: &str, count| v3::AttributeValue {
            value: value.into(),
            count,
            ..Default::default()
        };
        let listed = v3::MetricSummary {
            metric: series.metric.clone(),
            series_count: 7,
            attributes: vec![
                v3::AttributeKey {
                    key: "shard".into(),
                    count: 7,
                    distinct: 11,
                    values: ["s0", "s1", "s2", "s3", "s4"]
                        .into_iter()
                        .enumerate()
                        .map(|(i, v)| value(v, if i == 0 { 2 } else { 1 }))
                        .collect(),
                    ..Default::default()
                },
                v3::AttributeKey {
                    key: "stored".into(),
                    count: 1,
                    distinct: 1,
                    values: vec![value("true", 1)],
                    ..Default::default()
                },
            ],
            stats: series.stats.clone(),
            ..Default::default()
        };
        let metric = metric_json(&listed);
        assert_eq!(metric["trend"], json!([null, 0.333333]));
        assert_eq!(
            metric["attributes"]["stored"],
            json!({ "distinct": 1, "values": [{ "value": "true", "series": 1 }] })
        );
        assert_eq!(metric["attributes"]["shard"]["distinct"], 11);
        assert_eq!(
            metric["attributes"]["shard"]["values"][0],
            json!({ "value": "s0", "series": 2 })
        );
        // Declared, with nothing reported.
        let declared = metric_json(&v3::MetricSummary {
            metric: series.metric.clone(),
            ..Default::default()
        });
        assert_eq!(declared["trend"], json!([]));
        assert!(declared.get("attributes").is_none());
        conforms(
            "metrics_list",
            &trended(1_000, 15_000, "metrics", [declared].into_iter()),
        );
        conforms(
            "metrics_list",
            &trended(1_000, 15_000, "metrics", [metric].into_iter()),
        );
    }

    #[test]
    fn what_does_not_fit_is_said_to_be_missing() {
        let items = (0..3).map(|i| json!({ "i": i }));
        assert_eq!(
            budgeted(items.clone(), 100),
            (items.clone().collect(), false)
        );
        let (cut, truncated) = budgeted(items, 20);
        assert_eq!(cut, [json!({ "i": 0 }), json!({ "i": 1 })]);
        assert!(truncated);
        let answer = trended(0, 1, "series", std::iter::empty());
        assert!(answer.get("truncated").is_none(), "{answer}");
    }

    #[test]
    fn a_listed_trace_has_its_status_code_when_known() {
        let trace = |status_code| v3::TraceSummary {
            status_code,
            ..Default::default()
        };
        assert_eq!(summary_json(&trace(404))["status_code"], 404);
        assert!(summary_json(&trace(0)).get("status_code").is_none());
    }

    #[test]
    fn a_listed_trace_says_what_it_was_when_known() {
        let grpc = v3::TraceSummary {
            kind: v3::TraceKind::TRACE_KIND_GRPC.into(),
            method: "POST".into(),
            path: "/payments.v1.Payments/Charge".into(),
            grpc_status_code: Some(0),
            ..Default::default()
        };
        let row = summary_json(&grpc);
        assert_eq!(row["kind"], "grpc");
        assert_eq!(row["path"], "/payments.v1.Payments/Charge");
        assert_eq!(row["grpc_status_code"], 0);
        assert!(row.get("graphql").is_none());

        let graphql = v3::TraceSummary {
            kind: v3::TraceKind::TRACE_KIND_GRAPHQL.into(),
            graphql: buffa::MessageField::some(v3::GraphQLOperation {
                r#type: "mutation".into(),
                error_count: Some(1),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            summary_json(&graphql)["graphql"],
            json!({ "type": "mutation", "error_count": 1 })
        );

        let called = v3::TraceSummary {
            gateway: "api".into(),
            caller: buffa::MessageField::some(v3::TraceCaller {
                kind: v3::TraceCallerKind::TRACE_CALLER_KIND_MCP.into(),
                name: "claude-code".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let row = summary_json(&called);
        assert_eq!(row["gateway"], "api");
        assert_eq!(
            row["caller"],
            json!({ "kind": "mcp", "name": "claude-code" })
        );

        let unknown = summary_json(&v3::TraceSummary::default());
        for key in [
            "kind",
            "method",
            "path",
            "grpc_status_code",
            "graphql",
            "gateway",
            "caller",
        ] {
            assert!(unknown.get(key).is_none(), "{key}");
        }
    }

    #[test]
    fn a_listed_trace_says_when_it_started() {
        let trace = v3::TraceSummary {
            started_at_unix_nanos: 1_790_769_871_204_000_000,
            ..Default::default()
        };
        let row = summary_json(&trace);
        assert_eq!(
            row["started"],
            encore_run_model::to_rfc3339(1_790_769_871_204)
        );
        assert!(row.get("started_unix_ms").is_none(), "{row}");
    }

    #[test]
    fn a_page_of_traces_says_where_the_next_starts() {
        let trace = |i: u64| v3::TraceSummary {
            trace_id: format!("{i:032x}"),
            started_at_unix_nanos: 1_000_000 * i,
            ..Default::default()
        };
        let listed = v3::ListTracesResponse {
            traces: (1..=3).rev().map(trace).collect(),
            next_cursor: "later".into(),
            ..Default::default()
        };
        let page = traces_json(&listed, BUDGET);
        assert_eq!(page["traces"].as_array().unwrap().len(), 3);
        assert_eq!(page["next"], "later");
        conforms("traces_list", &page);
        let one = summary_json(&listed.traces[0]).to_string().len();
        let cut = traces_json(&listed, one + 2);
        assert_eq!(cut["traces"].as_array().unwrap().len(), 1);
        assert_eq!(cut["next"], cursor_after(&listed.traces[0]));
        let last = v3::ListTracesResponse::default();
        assert_eq!(traces_json(&last, BUDGET), json!({ "traces": [] }));
    }

    #[test]
    fn every_telemetry_tool_declares_an_object() {
        for tool in tools() {
            let schema = &tool["outputSchema"];
            assert_eq!(schema["type"], "object", "{}", tool["name"]);
            for (key, property) in schema["properties"].as_object().unwrap() {
                assert!(property.is_object(), "{}: {key}", tool["name"]);
            }
        }
    }

    /// Asserts that `answer` is what the tool `name`'s `outputSchema` says
    /// it is.
    fn conforms(name: &str, answer: &Value) {
        let tool = tools().into_iter().find(|t| t["name"] == name).unwrap();
        let schema = &tool["outputSchema"];
        if let Err(err) = matches(schema, schema, answer, "$") {
            panic!("{name}: {err}\n{answer}");
        }
    }

    /// Whether `value` at `path` is what `schema` says, of the JSON Schema
    /// the tools use: `type`, `enum`, `properties`, `required`,
    /// `additionalProperties`, `items`, and `$ref` to `root`'s `$defs`. Stricter than JSON Schema: an
    /// object with `properties` has no others unless `additionalProperties`
    /// allows them, so that each field is declared.
    fn matches(root: &Value, schema: &Value, value: &Value, path: &str) -> Result<(), String> {
        if let Some(to) = schema["$ref"].as_str() {
            let name = to
                .strip_prefix("#/$defs/")
                .unwrap_or_else(|| panic!("{path}: the $ref {to:?}"));
            let def = &root["$defs"][name];
            assert!(def.is_object(), "{path}: no $defs.{name}");
            return matches(root, def, value, path);
        }
        let is = |ty: &str| match ty {
            "object" => value.is_object(),
            "array" => value.is_array(),
            "string" => value.is_string(),
            "integer" => value.is_u64() || value.is_i64(),
            "number" => value.is_number(),
            "boolean" => value.is_boolean(),
            "null" => value.is_null(),
            other => panic!("{path}: the type {other:?}"),
        };
        let fits = match &schema["type"] {
            Value::Null => true,
            Value::String(ty) => is(ty),
            Value::Array(types) => types.iter().filter_map(Value::as_str).any(is),
            other => panic!("{path}: the type {other}"),
        };
        if !fits {
            return Err(format!("{path}: {value} is not of type {}", schema["type"]));
        }
        if let Some(options) = schema["enum"].as_array()
            && !options.contains(value)
        {
            return Err(format!("{path}: {value} is not one of {}", schema["enum"]));
        }
        if let Value::Object(fields) = value {
            for key in schema["required"].as_array().into_iter().flatten() {
                let key = key.as_str().unwrap();
                if !fields.contains_key(key) {
                    return Err(format!("{path}: no {key}"));
                }
            }
            let properties = schema["properties"].as_object();
            for (key, field) in fields {
                let path = format!("{path}.{key}");
                match properties.and_then(|p| p.get(key)) {
                    Some(property) => matches(root, property, field, &path)?,
                    None => match &schema["additionalProperties"] {
                        Value::Bool(true) => {}
                        Value::Object(_) => {
                            matches(root, &schema["additionalProperties"], field, &path)?
                        }
                        // Declared properties are all an answer has.
                        _ if properties.is_some() => return Err(format!("{path}: not declared")),
                        _ => {}
                    },
                }
            }
        }
        if let (Value::Array(items), Some(item)) = (value, schema.get("items")) {
            for (i, value) in items.iter().enumerate() {
                matches(root, item, value, &format!("{path}[{i}]"))?;
            }
        }
        Ok(())
    }

    #[test]
    fn a_long_value_is_cut_where_it_is() {
        let mut value = json!({ "a": ["x".repeat(10)], "b": "ok" });
        clip_values(&mut value, 4);
        assert!(value["a"][0].as_str().unwrap().starts_with("xxxx\n…"));
        assert_eq!(value["b"], "ok");
    }
}
