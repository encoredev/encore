//! Checks: what the daemon runs to say whether a service still does what it
//! did. An agent asks for one; it never reports one.
//!
//! A check has three parts. **Starts**: the service answers a request
//! within [`START_TIMEOUT`] — the session itself waits for a service forever
//! and never restarts one that exits, so the check keeps its own clock.
//! **Smoke requests**: the service's list, through the service proxy, each
//! answering the status it should. **Tests**: the service's `test` command,
//! as a test job. A baseline passes when the service starts and its smoke
//! requests answer; a later check passes when it does as well as the
//! baseline did, tests included if the baseline's passed.
//!
//! A v1 upgrade's checks only parse: a ported service's ([`parses`]) and the
//! lead's app-wide setup ([`setup`]). Its final check runs each service and
//! compares it with what it did on Encore v1 ([`v1_final_verdict`]).

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use super::record::{
    CheckInfo, CheckWhy, Service, Smoke, SmokeResult, Started, TestsResult, V1Tests,
};
use super::v1meta::{Access, V1App, V1Endpoint, V1Service};
use crate::daemon::DaemonService;
use crate::daemon::jobs::TestSpec;
use crate::daemon::pb::{self, CallRequest};
use crate::daemon::workspace::{Registry, query};
use encore_lib::apipb;
use encore_lib::manifest::AppManifest;
use encore_parser::ir::{ErrorCode, Severity};
use encore_parser::{AppProto, FileInput, SessionOutput};
use encore_telemetry::otlp::common::v1::KeyValue;
use encore_telemetry::otlp::items::TraceId;
use encore_telemetry::otlp::trace::v1::{ResourceSpans, span::SpanKind};
use encore_telemetry::semconv;

/// How long a service has to answer its first request, building included.
const START_TIMEOUT: u32 = 120;

/// How long a smoke request has.
const REQUEST_TIMEOUT: u32 = 30;

/// How long the tests have.
const TESTS_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// How long a request's trace has to show whether the service answered it:
/// the proxy's spans reach the store in batches.
const SPAN_WAIT: Duration = Duration::from_secs(3);

/// What a check is of, and against.
pub struct Run<'a> {
    pub daemon: &'a DaemonService,
    pub app_root: &'a Path,
    pub service: &'a Service,
    pub why: CheckWhy,
    /// The environment the service starts in, if it is the first one.
    pub environ: Vec<String>,
    /// The service's baseline, for a check that is not one.
    pub baseline: Option<&'a CheckInfo>,
    /// Whether it is a v1 upgrade's final check, against `v1_tests`.
    pub v1_final: bool,
    /// How the service's tests did on Encore v1, for a final check.
    pub v1_tests: Option<V1Tests>,
    pub id: String,
}

/// A request a check sends, and what came back: the status, how long it
/// took, the run's problems and the request's trace id.
enum Answered {
    Status(u16, u64, Vec<pb::RunProblem>, String),
    Failed(String),
}

impl Run<'_> {
    pub async fn run(self) -> CheckInfo {
        let name = self.service.info.name.clone();
        let meta = crate::daemon::app_meta(&self.daemon.workspaces, self.app_root).await;
        let requests = sent(&self.service.smoke, self.v1_final);

        let mut starts = Started::default();
        let mut smoke = SmokeResult {
            total: self.service.smoke.len() as u32,
            ..Default::default()
        };
        // Whether every answer came from the service, not the proxy in its
        // place.
        let mut answered_by_service = true;
        // A service the app's metadata doesn't declare can't be checked: a
        // stub may answer in its place.
        let missing = match &meta {
            Ok(meta) if in_meta(meta, &name) => None,
            Ok(_) => Some(format!("{name} is not in the app's metadata")),
            Err(status) => Some(format!(
                "{name} is not in the app's metadata: {}",
                status.message()
            )),
        };
        if let Some(detail) = &missing {
            starts = Started {
                ok: false,
                ms: 0,
                detail: detail.clone(),
            };
            smoke.failures.push("the service did not start".into());
        }
        for (i, request) in requests.iter().enumerate() {
            if missing.is_some() {
                break;
            }
            // A v1 upgrade's final check sends the smoke requests through the
            // gateway, as Encore v1's baseline did through its public port.
            let gateway = (self.v1_final && request.status != 0).then_some(V1_GATEWAY);
            // The first request through the gateway may start it, and the
            // auth handler it calls.
            let timeout = if i == 0 || (gateway.is_some() && i == 1) {
                START_TIMEOUT
            } else {
                REQUEST_TIMEOUT
            };
            let answered = self.call(request, gateway, timeout).await;
            let by_service = match &answered {
                Answered::Status(status, _, _, trace_id) if self.v1_final => {
                    self.answered_by_service(*status, trace_id).await
                }
                _ => true,
            };
            answered_by_service &= by_service;
            if i == 0 {
                starts = match &answered {
                    Answered::Status(status, ms, problems, _) => match own_problem(&name, problems)
                    {
                        Some(problem) => Started {
                            ok: false,
                            ms: *ms,
                            detail: problem,
                        },
                        None if !by_service => Started {
                            ok: false,
                            ms: *ms,
                            detail: format!(
                                "the service proxy answered {status} in {name}'s place"
                            ),
                        },
                        None => Started {
                            ok: true,
                            ms: *ms,
                            detail: String::new(),
                        },
                    },
                    Answered::Failed(why) => Started {
                        ok: false,
                        ms: 0,
                        detail: why.clone(),
                    },
                };
                if !starts.ok {
                    smoke.failures.push("the service did not start".into());
                    break;
                }
            }
            if request.status == 0 {
                continue;
            }
            match answered {
                // A request the gateway routes reaches the service: one it
                // answers itself is one it has no route for.
                Answered::Status(status, _, _, _) if !by_service && gateway.is_some() => {
                    smoke.failures.push(format!(
                        "{} {}: gateway {V1_GATEWAY} answered {status}: it has no route to {name} \
                         for it",
                        request.method, request.path
                    ))
                }
                Answered::Status(status, _, _, _) if !by_service => smoke.failures.push(format!(
                    "{} {}: the service proxy answered {status} in {name}'s place",
                    request.method, request.path
                )),
                Answered::Status(status, _, _, _) if status == request.status => smoke.passed += 1,
                Answered::Status(status, _, _, _) => smoke.failures.push(format!(
                    "{} {}: {status}, expected {}",
                    request.method, request.path, request.status
                )),
                Answered::Failed(why) => smoke
                    .failures
                    .push(format!("{} {}: {why}", request.method, request.path)),
            }
        }

        let tests = match starts.ok {
            true => Some(self.tests().await),
            false => None,
        };

        let (passed, no_baseline) = match self.v1_final {
            true => v1_final_verdict(
                self.v1_tests,
                &starts,
                &smoke,
                tests.as_ref(),
                answered_by_service,
            ),
            false => (
                verdict(&self.why, &starts, &smoke, tests.as_ref(), self.baseline),
                false,
            ),
        };
        CheckInfo {
            id: self.id,
            service: name,
            why: self.why,
            starts,
            smoke,
            tests,
            passed,
            no_baseline,
        }
    }

    /// Whether the service itself answered a request with `status`, not the
    /// service proxy in its place. A status the proxy may answer
    /// ([`proxy_may_answer`]) is the service's when the request's trace has
    /// the proxy's attempt at the service with the status the service
    /// answered.
    async fn answered_by_service(&self, status: u16, trace_id: &str) -> bool {
        if !proxy_may_answer(status) {
            return true;
        }
        let Some(id) = query::trace_id_bytes(trace_id).and_then(|b| TraceId::from_slice(&b)) else {
            return false;
        };
        let Some(workspace) = self.daemon.workspaces.get(self.app_root) else {
            return false;
        };
        let store = workspace.store().clone();
        let service = self.service.info.name.clone();
        let give_up = tokio::time::Instant::now() + SPAN_WAIT;
        loop {
            let (store, service) = (store.clone(), service.clone());
            let found = tokio::task::spawn_blocking(move || {
                store
                    .get_trace(&id)
                    .ok()
                    .flatten()
                    .is_some_and(|trace| service_answered(&trace.resource_spans, &service))
            })
            .await
            .unwrap_or(false);
            if found {
                return true;
            }
            if tokio::time::Instant::now() >= give_up {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// Sends `request` to the service, or through `gateway` when given.
    async fn call(&self, request: &Smoke, gateway: Option<&str>, timeout: u32) -> Answered {
        let mut headers = HashMap::new();
        let body = match &request.body {
            None | Some(serde_json::Value::Null) => Vec::new(),
            Some(serde_json::Value::String(text)) => text.clone().into_bytes(),
            Some(body) => {
                headers.insert("content-type".to_string(), "application/json".to_string());
                body.to_string().into_bytes()
            }
        };
        let answer = crate::daemon::workspace::call::call(
            &self.daemon.workspaces,
            CallRequest {
                app_root: self.app_root.to_string_lossy().into_owned(),
                method: request.method.clone(),
                path: request.path.clone(),
                service: match gateway {
                    Some(_) => String::new(),
                    None => self.service.info.name.clone(),
                },
                gateway: gateway.unwrap_or_default().to_string(),
                headers,
                body,
                rebuild: true,
                environ: self.environ.clone(),
                timeout_seconds: timeout,
                client: "encore migrate".to_string(),
            },
        )
        .await;
        match answer {
            Ok(response) => Answered::Status(
                response.status as u16,
                response.duration_ms,
                response.problems,
                response.trace_id,
            ),
            Err(status) => Answered::Failed(status.message().to_string()),
        }
    }

    async fn tests(&self) -> TestsResult {
        let spec = TestSpec {
            services: self.service.info.name.clone(),
            args: Vec::new(),
            environ: self.environ.clone(),
            env: Vec::new(),
        };
        let job = match self.daemon.jobs.start_test(self.app_root, spec).await {
            Ok(job) => job,
            Err(status) => {
                return TestsResult {
                    ok: false,
                    exit_code: None,
                    job: format!("(not started: {})", status.message()),
                    ran: None,
                };
            }
        };
        let done = self
            .daemon
            .jobs
            .wait(&job.id, TESTS_TIMEOUT)
            .await
            .unwrap_or(job);
        if done.state == "running" {
            self.daemon.jobs.cancel(&done.id);
        }
        let ran = match self.daemon.jobs.output(&done.id, None).await {
            Some((output, _)) => tests_ran(&output),
            None => None,
        };
        TestsResult {
            ok: done.state == "passed",
            exit_code: done.exit_code,
            job: done.id,
            ran,
        }
    }
}

/// The gateway a v1 upgrade's rules give the app.
const V1_GATEWAY: &str = "api";

/// The requests a check sends. The first starts the service, and says
/// whether it did: the first smoke request, or "/" (status 0: any answer
/// will do) when there is none or the smoke requests go `through_gateway`.
fn sent(smoke: &[Smoke], through_gateway: bool) -> Vec<Smoke> {
    let probe = Smoke {
        method: "GET".into(),
        path: "/".into(),
        body: None,
        status: 0,
    };
    let start = (smoke.is_empty() || through_gateway).then_some(probe);
    start.into_iter().chain(smoke.iter().cloned()).collect()
}

/// Whether the service proxy may answer `status` in a service's place: a
/// request it can't route (400), no such service (404), its own failure
/// (500), nothing to send it to (502), or unavailable (503).
fn proxy_may_answer(status: u16) -> bool {
    matches!(status, 400 | 404 | 500 | 502 | 503)
}

/// Whether the app's metadata declares the service.
pub(crate) fn in_meta(meta: &AppProto, service: &str) -> bool {
    meta.data
        .resources
        .as_ref()
        .is_some_and(|r| r.services.contains_key(service))
}

/// An error of a parse: the file it is in, relative to the app root (empty
/// when it points into none), its code and its message.
pub(crate) type Diag = (String, ErrorCode, String);

/// The errors of a parse of the app at `app_root`. `files` are the parse's,
/// by `file_id`.
pub(crate) fn errors(output: &SessionOutput, files: &[FileInput], app_root: &Path) -> Vec<Diag> {
    let canonical = app_root.canonicalize().ok();
    let relative = |path: &str| -> String {
        let path = Path::new(path);
        let rel = path
            .strip_prefix(app_root)
            .ok()
            .or_else(|| canonical.as_deref().and_then(|c| path.strip_prefix(c).ok()))
            .unwrap_or(path);
        rel.to_string_lossy().replace('\\', "/")
    };
    output
        .diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .map(|d| {
            let file = d
                .range
                .and_then(|r| files.get(r.file_id as usize))
                .map(|f| relative(&f.path))
                .unwrap_or_default();
            (file, d.code, d.message.clone())
        })
        .collect()
}

/// Whether `path` is in the directory `root` (both relative to the app
/// root; an empty root is the app root).
fn under(path: &str, root: &str) -> bool {
    root.is_empty()
        || path
            .strip_prefix(root)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Whether an error is the app's wherever it is: in no file, or in the
/// app's or a gateway's manifest.
fn app_level(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    path.is_empty()
        || matches!(
            name,
            "encore.app.json" | "encore.app" | "encore.gateway.json"
        )
}

/// The service root a file is in: the innermost of `roots` that holds it,
/// none for an app-level one.
fn owner<'a>(path: &str, roots: &'a [String]) -> Option<&'a str> {
    if app_level(path) {
        return None;
    }
    roots
        .iter()
        .filter(|root| under(path, root))
        .max_by_key(|root| root.len())
        .map(String::as_str)
}

/// A service root as v1 metadata gives it, relative to the app root: `.` is
/// the app root.
fn root_of(service: &V1Service) -> String {
    match service.root.trim_matches('/') {
        "." => String::new(),
        root => root.to_string(),
    }
}

/// The service an `ENC0016` message says doesn't exist, as the parser names
/// it: `names "users"` or `service named "users"`.
fn unknown_service(message: &str) -> Option<&str> {
    ["names \"", "service named \""].iter().find_map(|lead| {
        let rest = &message[message.find(lead)? + lead.len()..];
        Some(&rest[..rest.find('"')?])
    })
}

/// The topic an unknown-topic error names: `no topic named "events"` or
/// `references unknown topic "events"`.
fn unknown_topic(code: ErrorCode, message: &str) -> Option<&str> {
    let lead = match code {
        ErrorCode::UnknownNamedResource => "no topic named \"",
        ErrorCode::UnknownTopic => "references unknown topic \"",
        _ => return None,
    };
    let rest = &message[message.find(lead)? + lead.len()..];
    Some(&rest[..rest.find('"')?])
}

/// The services still on v1 in a tree, and the Pub/Sub topics their files
/// declare.
#[derive(Debug, Default)]
pub(crate) struct StillV1 {
    pub services: BTreeSet<String>,
    pub topics: BTreeSet<String>,
}

/// Whether an error is one a v1 service still being on v1 explains: an
/// unknown dependency on it, or an unknown topic its files declare.
fn explained(code: ErrorCode, message: &str, still_v1: &StillV1) -> bool {
    (code == ErrorCode::UnknownDependency
        && unknown_service(message).is_some_and(|name| still_v1.services.contains(name)))
        || unknown_topic(code, message).is_some_and(|name| still_v1.topics.contains(name))
}

/// The topic names declared in `text`, as v1 Go (`pubsub.NewTopic[T]("x"`)
/// and TypeScript (`new Topic<T>("x"`) declare them.
fn topic_names(text: &str) -> Vec<String> {
    let mut names = Vec::new();
    for (lead, open, close) in [("NewTopic", '[', ']'), ("new Topic", '<', '>')] {
        let mut from = 0;
        while let Some(at) = text[from..].find(lead) {
            from += at + lead.len();
            let mut rest = text[from..].trim_start();
            if rest.starts_with(open) {
                let mut depth = 0;
                let Some(end) = rest.char_indices().find_map(|(i, c)| {
                    match c {
                        c if c == open => depth += 1,
                        c if c == close => depth -= 1,
                        _ => {}
                    }
                    (depth == 0).then_some(i + c.len_utf8())
                }) else {
                    continue;
                };
                rest = rest[end..].trim_start();
            }
            let Some(rest) = rest.strip_prefix('(').map(str::trim_start) else {
                continue;
            };
            let Some(quote) = rest
                .chars()
                .next()
                .filter(|c| matches!(c, '"' | '\'' | '`'))
            else {
                continue;
            };
            let rest = &rest[1..];
            if let Some(end) = rest.find(quote) {
                names.push(rest[..end].to_string());
            }
        }
    }
    names
}

/// The Pub/Sub topics declared in the files of the service roots in
/// `still_v1_roots`, in the tree at `app_root`. A file is a root's when it
/// is the innermost of `roots` holding it.
fn declared_topics(
    app_root: &Path,
    roots: &[String],
    still_v1_roots: &BTreeSet<String>,
) -> BTreeSet<String> {
    let mut topics = BTreeSet::new();
    for root in still_v1_roots {
        let walker = ignore::WalkBuilder::new(app_root.join(root))
            .filter_entry(|entry| {
                !entry.file_type().is_some_and(|kind| kind.is_dir())
                    || entry.depth() == 0
                    || (!encore_parser::discover::is_skipped_dir(entry.path())
                        && entry.file_name() != "vendor")
            })
            .build();
        for entry in walker.flatten() {
            let path = entry.path();
            if !matches!(path.extension().and_then(|e| e.to_str()), Some("go" | "ts")) {
                continue;
            }
            let Some(rel) = path
                .strip_prefix(app_root)
                .ok()
                .and_then(|p| p.to_str())
                .map(|p| p.replace('\\', "/"))
            else {
                continue;
            };
            if owner(&rel, roots) != Some(root.as_str()) {
                continue;
            }
            if let Ok(text) = std::fs::read_to_string(path) {
                topics.extend(topic_names(&text));
            }
        }
    }
    topics
}

/// An error, as a line of a check's failures.
fn failure(path: &str, message: &str) -> String {
    match path.is_empty() {
        true => message.to_string(),
        false => format!("{path}: {message}"),
    }
}

/// The methods there are, as v2 lists them for an endpoint of every method.
const EVERY_METHOD: [&str; 8] = [
    "DELETE", "GET", "HEAD", "OPTIONS", "PATCH", "POST", "PUT", "TRACE",
];

/// Whether `methods` are every method: none listed, `*`, or each of them.
fn every_method(methods: &[String]) -> bool {
    methods.is_empty()
        || methods.iter().any(|m| m == "*")
        || EVERY_METHOD
            .iter()
            .all(|e| methods.iter().any(|m| m.eq_ignore_ascii_case(e)))
}

/// Whether an endpoint of `methods` takes `method`.
fn takes(methods: &[String], method: &str) -> bool {
    every_method(methods) || methods.iter().any(|m| m.eq_ignore_ascii_case(method))
}

/// A route, the same however it was written: a parameter is `:`, a
/// wildcard `*` and a fallback `!`, whatever their names, and `{id}` is
/// `:id`.
fn route_key(path: &str) -> String {
    let mut key = String::new();
    for segment in path.split('/').filter(|s| !s.is_empty()) {
        let segment = match segment.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
            Some(inner) if inner.starts_with('*') || inner.starts_with('!') => inner,
            Some(_) => ":",
            None => segment,
        };
        key.push('/');
        key.push_str(match segment.chars().next() {
            Some(':') => ":",
            Some('*') => "*",
            Some('!') => "!",
            _ => segment,
        });
    }
    if key.is_empty() {
        key.push('/');
    }
    key
}

/// A v2 path, written as v1 writes one.
fn v2_path(path: Option<&apipb::Path>) -> String {
    use apipb::path_segment::SegmentType;
    let mut out = String::new();
    for segment in path.map(|p| p.segments.as_slice()).unwrap_or_default() {
        out.push('/');
        match segment.r#type() {
            SegmentType::Literal => {}
            SegmentType::Param => out.push(':'),
            SegmentType::Wildcard => out.push('*'),
            SegmentType::Fallback => out.push('!'),
        }
        out.push_str(&segment.value);
    }
    if out.is_empty() {
        out.push('/');
    }
    out
}

/// The routes of a service's endpoints in v2 metadata: each its methods and
/// its [`route_key`].
fn v2_routes(meta: &AppProto, service: &str) -> Vec<(Vec<String>, String)> {
    let Some(svc) = meta
        .data
        .resources
        .as_ref()
        .and_then(|r| r.services.get(service))
    else {
        return Vec::new();
    };
    let mut routes = Vec::new();
    for spec in &svc.api_specs {
        let Some(apipb::api_spec::Spec::Encore(api)) = &spec.spec else {
            continue;
        };
        for endpoint in &api.endpoints {
            let (methods, path) = match &endpoint.encoding {
                Some(apipb::endpoint::Encoding::TypedHttp(http)) => (
                    http.request
                        .iter()
                        .flat_map(|r| r.methods.iter().cloned())
                        .collect(),
                    http.path.as_ref(),
                ),
                Some(apipb::endpoint::Encoding::RawHttp(raw)) => {
                    (raw.http_methods.clone(), raw.path.as_ref())
                }
                _ => continue,
            };
            routes.push((methods, route_key(&v2_path(path))));
        }
    }
    routes
}

/// The routes of `service` a gateway exposes: the gateway, the methods and
/// the key of the path on the service it sends them to, a fallback keyed as
/// a wildcard.
fn exposed_routes(meta: &AppProto, service: &str) -> Vec<(String, Vec<String>, String)> {
    let Some(resources) = meta.data.resources.as_ref() else {
        return Vec::new();
    };
    resources
        .gateways
        .iter()
        .flat_map(|(name, gateway)| {
            gateway
                .routes
                .iter()
                .filter(|r| r.service == service)
                .map(|r| {
                    let on_service = match r.service_path.is_empty() {
                        true => &r.path,
                        false => &r.service_path,
                    };
                    let key = exposure_key(on_service);
                    (name.clone(), r.methods.clone(), key)
                })
        })
        .collect()
}

/// The route key of `path` where a fallback is a wildcard, as a gateway
/// routes both, and a trailing slash is kept: `/api/` is the empty rest of
/// `/api/*`, which `/api` is not.
fn exposure_key(path: &str) -> String {
    let mut key = route_key(path).replace("/!", "/*");
    if path.len() > 1 && path.ends_with('/') {
        key.push('/');
    }
    key
}

/// A key's segments; a trailing slash is a last, empty one.
fn segments(key: &str) -> Vec<&str> {
    let mut segments: Vec<&str> = key.split('/').skip(1).collect();
    if segments == [""] {
        segments.clear();
    }
    segments
}

/// The paths both route keys match, as the segments of a key: a parameter
/// (`:`) matches any one non-empty segment, and a wildcard (`*`) the rest,
/// an empty one after a slash included. A trailing slash is otherwise the
/// same route, as a service's router serves both. None when no path matches
/// both.
fn meet(a: &str, b: &str) -> Option<Vec<String>> {
    let (a, b) = (segments(a), segments(b));
    let rest = |s: &[&str]| s.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let mut out = Vec::new();
    for n in 0.. {
        match (a.get(n), b.get(n)) {
            (None, None) | (Some(&""), None) | (None, Some(&"")) => return Some(out),
            (Some(&"*"), Some(_)) => return Some([out, rest(&b[n..])].concat()),
            (Some(_), Some(&"*")) => return Some([out, rest(&a[n..])].concat()),
            (Some(x), Some(y)) if x == y => out.push(x.to_string()),
            (Some(&":"), Some(y)) if !y.is_empty() => out.push(y.to_string()),
            (Some(x), Some(&":")) if !x.is_empty() => out.push(x.to_string()),
            _ => return None,
        }
    }
    unreachable!()
}

/// Whether route key `q` matches every path `paths` (from [`meet`]) matches,
/// a trailing slash the same route.
fn covers(q: &str, paths: &[String]) -> bool {
    let q = segments(q);
    let paths = match paths.last().map(String::as_str) {
        Some("") if q.last() != Some(&"*") => &paths[..paths.len() - 1],
        _ => paths,
    };
    let q = match q.last() {
        Some(&"") => &q[..q.len() - 1],
        _ => &q[..],
    };
    for (n, segment) in q.iter().enumerate() {
        match (*segment, paths.get(n).map(String::as_str)) {
            ("*", Some(_)) => return true,
            (_, None | Some("*")) => return false,
            (":", Some(path)) if !path.is_empty() => {}
            (literal, Some(path)) if literal == path => {}
            _ => return false,
        }
    }
    q.len() == paths.len()
}

/// How specific a route key is, segment by segment, as a router picks
/// between routes that match a path: a literal over a parameter over a
/// wildcard.
fn specificity(key: &str) -> Vec<u8> {
    segments(key)
        .iter()
        .map(|s| match *s {
            "*" => 0,
            ":" => 1,
            _ => 2,
        })
        .collect()
}

/// Whether a ported service parses on v2: it is in `meta` with every
/// endpoint `v1` listed (same methods and paths), none that v1 kept private
/// exposed on a gateway, and no error is in its
/// files but an unknown dependency on a service in `still_v1` or an unknown
/// topic one declares. Its files
/// are those whose innermost service root among `roots` (every service's)
/// is its own; errors elsewhere are other services' or the app's.
pub(crate) fn judge_parses(
    meta: &AppProto,
    diags: &[Diag],
    service: &str,
    v1: &V1Service,
    roots: &[String],
    still_v1: &StillV1,
) -> Result<(), Vec<String>> {
    let root = root_of(v1);
    let mut failures = Vec::new();
    match in_meta(meta, service) {
        false => failures.push(format!("{service} is not in the app's metadata")),
        true => {
            let routes = v2_routes(meta, service);
            for endpoint in &v1.endpoints {
                let key = route_key(&endpoint.path);
                let at_key = || routes.iter().filter(|(_, path)| *path == key);
                if every_method(&endpoint.methods) {
                    if !at_key().any(|(methods, _)| every_method(methods)) {
                        failures.push(format!("* {} is not in the app's metadata", endpoint.path));
                    }
                    continue;
                }
                for method in &endpoint.methods {
                    if !at_key().any(|(methods, _)| takes(methods, method)) {
                        failures.push(format!(
                            "{method} {} is not in the app's metadata",
                            endpoint.path
                        ));
                    }
                }
            }
            let exposed = exposed_routes(meta, service);
            let keys: Vec<(String, &V1Endpoint)> = v1
                .endpoints
                .iter()
                .map(|e| (exposure_key(&e.path), e))
                .collect();
            for (key, endpoint) in keys.iter().filter(|(_, e)| e.access == Access::Private) {
                // A path both match reaches it, unless a more specific
                // endpoint takes every method the route sends it there and
                // matches every such path.
                let shadowed = |paths: &[String], route: &[String]| {
                    let takes_all = |e: &V1Endpoint| match every_method(&endpoint.methods) {
                        true if every_method(route) => every_method(&e.methods),
                        true => route.iter().all(|m| takes(&e.methods, m)),
                        false => endpoint
                            .methods
                            .iter()
                            .filter(|m| takes(route, m))
                            .all(|m| takes(&e.methods, m)),
                    };
                    keys.iter().any(|(other, e)| {
                        !std::ptr::eq(*e, *endpoint)
                            && takes_all(e)
                            && specificity(other) > specificity(key)
                            && covers(other, paths)
                    })
                };
                let on = exposed.iter().find(|(_, methods, path)| {
                    (every_method(&endpoint.methods)
                        || endpoint.methods.iter().any(|m| takes(methods, m)))
                        && meet(path, key).is_some_and(|paths| !shadowed(&paths, methods))
                });
                if let Some((gateway, _, _)) = on {
                    failures.push(format!(
                        "{} is private on v1, but gateway {gateway} exposes it",
                        endpoint.path
                    ));
                }
            }
        }
    }
    for (path, code, message) in diags {
        if owner(path, roots) == Some(root.as_str()) && !explained(*code, message, still_v1) {
            failures.push(failure(path, message));
        }
    }
    match failures.is_empty() {
        true => Ok(()),
        false => Err(failures),
    }
}

/// Whether the app-wide setup of a v1 app parses: no error is in a file
/// outside every service root but an unknown dependency on a service in
/// `still_v1` or an unknown topic one declares. The services' own files are still v1's, which v2 does not
/// parse; a service at the app root holds no file of its own here, so the
/// app's files still count.
pub(crate) fn judge_setup(
    diags: &[Diag],
    service_roots: &[String],
    still_v1: &StillV1,
) -> Result<(), Vec<String>> {
    let service_roots: Vec<String> = service_roots
        .iter()
        .filter(|root| !root.is_empty())
        .cloned()
        .collect();
    let failures: Vec<String> = diags
        .iter()
        .filter(|(path, code, message)| {
            owner(path, &service_roots).is_none() && !explained(*code, message, still_v1)
        })
        .map(|(path, _, message)| failure(path, message))
        .collect();
    match failures.is_empty() {
        true => Ok(()),
        false => Err(failures),
    }
}

/// The app's latest parse: its metadata and errors, or why there is none.
async fn parsed(
    workspaces: &Arc<Registry>,
    app_root: &Path,
) -> Result<(AppProto, Vec<Diag>), String> {
    let revision = workspaces
        .revision(app_root)
        .await
        .map_err(|status| format!("the app did not parse: {}", status.message()))?;
    if revision.is_empty() {
        return Err(format!("no source files found in {}", app_root.display()));
    }
    let diags = errors(
        &revision.snapshot.output,
        &revision.snapshot.files,
        app_root,
    );
    Ok((revision.meta().clone(), diags))
}

/// The services of `app` that are still on v1 as `meta` has it: those not
/// in it, and those in `unported`.
fn still_v1_in(app: &V1App, meta: &AppProto, unported: &BTreeSet<String>) -> BTreeSet<String> {
    app.services
        .iter()
        .map(|s| &s.name)
        .filter(|name| unported.contains(*name) || !in_meta(meta, name))
        .cloned()
        .collect()
}

/// The services of `app` in `services`, with the topics their files declare
/// in the tree at `app_root`.
async fn still_v1_with_topics(app_root: &Path, app: &V1App, services: BTreeSet<String>) -> StillV1 {
    let roots: Vec<String> = app.services.iter().map(root_of).collect();
    let still_v1_roots: BTreeSet<String> = app
        .services
        .iter()
        .filter(|s| services.contains(&s.name))
        .map(root_of)
        .collect();
    let app_root = app_root.to_path_buf();
    let topics =
        tokio::task::spawn_blocking(move || declared_topics(&app_root, &roots, &still_v1_roots))
            .await
            .unwrap_or_default();
    StillV1 { services, topics }
}

/// A parse-only check's record: its failures in place of smoke requests.
fn parse_check(
    id: String,
    service: &str,
    why: CheckWhy,
    judged: Result<(), Vec<String>>,
) -> CheckInfo {
    let passed = judged.is_ok();
    CheckInfo {
        id,
        service: service.to_string(),
        why,
        starts: Started {
            ok: passed,
            ..Default::default()
        },
        smoke: SmokeResult {
            failures: judged.err().unwrap_or_default(),
            ..Default::default()
        },
        tests: None,
        passed,
        no_baseline: false,
    }
}

/// Checks that a ported v1 service parses on v2, in the tree at
/// `app_root` (see [`judge_parses`]). `unported` are the services the
/// migration has not ported yet; a service missing from the tree's metadata
/// counts as still on v1 too, as one ported in another worktree is.
pub(crate) async fn parses(
    workspaces: &Arc<Registry>,
    app_root: &Path,
    app: &V1App,
    service: &str,
    unported: &BTreeSet<String>,
    id: String,
) -> CheckInfo {
    let judged = match app.services.iter().find(|s| s.name == service) {
        None => Err(vec![format!("{service} is not a service of the v1 app")]),
        Some(v1) => match parsed(workspaces, app_root).await {
            Err(why) => Err(vec![why]),
            Ok((meta, diags)) => {
                let mut services = still_v1_in(app, &meta, unported);
                services.remove(service);
                let still_v1 = still_v1_with_topics(app_root, app, services).await;
                let roots: Vec<String> = app.services.iter().map(root_of).collect();
                judge_parses(&meta, &diags, service, v1, &roots, &still_v1)
            }
        },
    };
    parse_check(id, service, CheckWhy::Parses, judged)
}

/// Checks the lead's setup of a v1 app in the tree at `app_root` (see
/// [`judge_setup`]).
pub(crate) async fn setup(
    workspaces: &Arc<Registry>,
    app_root: &Path,
    app: &V1App,
    lead: &str,
    id: String,
) -> CheckInfo {
    let judged = match parsed(workspaces, app_root).await {
        Err(why) => Err(vec![why]),
        Ok((meta, diags)) => {
            let roots: Vec<String> = app.services.iter().map(root_of).collect();
            let services = still_v1_in(app, &meta, &BTreeSet::new());
            let still_v1 = still_v1_with_topics(app_root, app, services).await;
            judge_setup(&diags, &roots, &still_v1)
        }
    };
    let judged = match (judged, other_id(app_root, app)) {
        (judged, None) => judged,
        (Ok(()), Some(failure)) => Err(vec![failure]),
        (Err(mut failures), Some(failure)) => {
            failures.push(failure);
            Err(failures)
        }
    };
    parse_check(id, lead, CheckWhy::Setup, judged)
}

/// A failure when the `encore.app.json` at `app_root` names another app than
/// the v1 app's `encore.app` did. One that doesn't parse is the parse's.
fn other_id(app_root: &Path, app: &V1App) -> Option<String> {
    let id = app.id.as_deref()?;
    let manifest = AppManifest::load_file(&app_root.join(AppManifest::RELATIVE_PATH)).ok()?;
    (manifest.app_id != id).then(|| {
        failure(
            AppManifest::RELATIVE_PATH,
            &format!(
                "its id is \"{}\", but the v1 app's is \"{}\": keep the v1 app's id",
                manifest.app_id, id
            ),
        )
    })
}

/// Whether a check passes. A baseline with no smoke requests has only its
/// tests to go on: it fails when they ran and failed. Otherwise tests stay
/// informational until a later check compares against a baseline whose
/// tests passed.
pub(crate) fn verdict(
    why: &CheckWhy,
    starts: &Started,
    smoke: &SmokeResult,
    tests: Option<&TestsResult>,
    baseline: Option<&CheckInfo>,
) -> bool {
    let smoke_ok = smoke.passed == smoke.total;
    match why {
        CheckWhy::Baseline if smoke.total == 0 => {
            starts.ok && tests.is_some_and(|t| t.ok || t.ran == Some(0))
        }
        CheckWhy::Baseline => starts.ok && smoke_ok,
        _ => {
            let tests_ok = match baseline.and_then(|b| b.tests.as_ref()) {
                // The baseline's failing tests are the expected ones.
                Some(base) if base.ok => tests.is_some_and(|t| t.ok),
                _ => true,
            };
            starts.ok && smoke_ok && tests_ok
        }
    }
}

/// Whether a v1 upgrade's final check passes, and whether it had no v1
/// baseline to compare against. The service must have started and answered
/// itself (`answered_by_service`), each of its smoke requests (those v1
/// answered that the plan kept) must get v1's status, and tests that passed
/// on v1 must pass, with some run if any ran on v1. With no smoke requests
/// and no tests that passed on v1, starting is enough.
pub(crate) fn v1_final_verdict(
    v1_tests: Option<V1Tests>,
    starts: &Started,
    smoke: &SmokeResult,
    tests: Option<&TestsResult>,
    answered_by_service: bool,
) -> (bool, bool) {
    let v1_tests = v1_tests.filter(|t| t.passed);
    let no_baseline = smoke.total == 0 && v1_tests.is_none();
    let started = starts.ok && answered_by_service;
    let smoke_ok = smoke.passed == smoke.total;
    let tests_ok = match v1_tests {
        None => true,
        // An unknown count is no failure.
        Some(v1) => tests.is_some_and(|t| t.ok && !(v1.ran > 0 && t.ran == Some(0))),
    };
    (started && smoke_ok && tests_ok, no_baseline)
}

/// How many tests ran, as the test runner's output says: vitest's or Jest's
/// summary, `go test -v`'s results, every Go package having none, or no
/// `test` command to run. None when it says nothing recognisable.
pub(crate) fn tests_ran(output: &str) -> Option<u32> {
    let plain = strip_ansi(output);
    if let Some(n) = ts_summary(&plain) {
        return Some(n);
    }
    if plain.lines().any(|l| {
        l.trim_start().starts_with("No test files found") || l.contains("have a \"test\" command")
    }) {
        return Some(0);
    }
    let go = plain
        .lines()
        .filter(|l| l.starts_with("--- PASS: ") || l.starts_with("--- FAIL: "))
        .count() as u32;
    if go > 0 {
        return Some(go);
    }
    let packages: Vec<&str> = plain
        .lines()
        .filter(|l| l.starts_with("ok  \t") || l.starts_with("?   \t") || l.starts_with("FAIL\t"))
        .collect();
    let none = |l: &&str| l.contains("[no test files]") || l.contains("[no tests to run]");
    match !packages.is_empty() && packages.iter().all(none) {
        true => Some(0),
        false => None,
    }
}

/// How many tests ran, as vitest's or Jest's summary in `plain` says.
fn ts_summary(plain: &str) -> Option<u32> {
    plain.lines().rev().find_map(|line| {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("Tests:") {
            // Jest: "Tests: 1 failed, 4 passed, 5 total".
            let total = rest.split(',').find(|p| p.trim().ends_with(" total"))?;
            return total.trim().strip_suffix(" total")?.trim().parse().ok();
        }
        // vitest: "Tests  1 failed | 2 passed (3)".
        let rest = line.strip_prefix("Tests ")?;
        let open = rest.rfind('(')?;
        rest[open + 1..].strip_suffix(')')?.trim().parse().ok()
    })
}

fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Whether the service proxy's attempt at `service` got an answer from it:
/// a client span under another, naming the service as its target, with the
/// status the service answered. The caller's own span is the trace's root.
fn service_answered(spans: &[ResourceSpans], service: &str) -> bool {
    use encore_telemetry::otlp::common::v1::any_value::Value;
    let attr = |attrs: &[KeyValue], key: &str| {
        attrs
            .iter()
            .find(|kv| kv.key == key)
            .and_then(|kv| kv.value.as_ref())
            .and_then(|v| v.value.clone())
    };
    spans
        .iter()
        .flat_map(|r| &r.scope_spans)
        .flat_map(|s| &s.spans)
        .any(|span| {
            span.kind() == SpanKind::Client
                && !span.parent_span_id.is_empty()
                && attr(&span.attributes, semconv::attr::ENCORE_TARGET_SERVICE_NAME)
                    == Some(Value::StringValue(service.to_string()))
                && attr(&span.attributes, semconv::attr::HTTP_RESPONSE_STATUS_CODE).is_some()
        })
}

/// The problem that says the service did not start, if there is one.
fn own_problem(service: &str, problems: &[pb::RunProblem]) -> Option<String> {
    let problem = problems.iter().find(|p| p.unit == service)?;
    let detail = problem.detail.trim();
    let tail: Vec<&str> = detail.lines().rev().take(20).collect();
    let tail: Vec<&str> = tail.into_iter().rev().collect();
    Some(match tail.is_empty() {
        true => problem.summary.clone(),
        false => format!("{}\n{}", problem.summary, tail.join("\n")),
    })
}

/// A check, in a sentence or two, for an agent.
pub fn describe(check: &CheckInfo) -> String {
    let mut out = format!(
        "check {} of {} ({}): {}\n",
        check.id,
        check.service,
        match &check.why {
            CheckWhy::Baseline => "baseline".to_string(),
            CheckWhy::Change(id) => format!("after change {id}"),
            CheckWhy::Verify => "verify".to_string(),
            CheckWhy::Phase(_) => "in checkout after phase merge".to_string(),
            CheckWhy::Parses => "parses".to_string(),
            CheckWhy::Setup => "app setup".to_string(),
        },
        if check.passed { "PASSED" } else { "FAILED" }
    );
    if matches!(check.why, CheckWhy::Parses | CheckWhy::Setup) {
        for failure in &check.smoke.failures {
            out.push_str(&format!("- {failure}\n"));
        }
        return out;
    }
    match check.starts.ok {
        true => out.push_str(&format!("- starts: ok ({} ms)\n", check.starts.ms)),
        false => out.push_str(&format!("- starts: no\n{}\n", check.starts.detail)),
    }
    out.push_str(&format!(
        "- smoke requests: {} of {} as expected\n",
        check.smoke.passed, check.smoke.total
    ));
    for failure in &check.smoke.failures {
        out.push_str(&format!("  - {failure}\n"));
    }
    match &check.tests {
        Some(t) => out.push_str(&format!(
            "- tests: {} (job {}; read its output with the `encore` server's `job` tool)\n",
            if t.ok { "passed" } else { "failed" },
            t.job
        )),
        None => out.push_str("- tests: not run\n"),
    }
    if check.no_baseline {
        out.push_str("- no v1 baseline: it passes by starting\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_problem_of_another_unit_is_not_this_ones() {
        let problems = vec![pb::RunProblem {
            unit: "email".into(),
            summary: "crashed".into(),
            ..Default::default()
        }];
        assert_eq!(own_problem("orders", &problems), None);
        let mine = vec![pb::RunProblem {
            unit: "orders".into(),
            summary: "exited with code 1".into(),
            detail: "Error: SMTP_HOST is not set\n".into(),
            ..Default::default()
        }];
        let said = own_problem("orders", &mine).unwrap();
        assert!(said.starts_with("exited with code 1"));
        assert!(said.contains("SMTP_HOST"));
    }

    fn starts(ok: bool) -> Started {
        Started {
            ok,
            ..Default::default()
        }
    }

    fn smoke(passed: u32, total: u32) -> SmokeResult {
        SmokeResult {
            passed,
            total,
            ..Default::default()
        }
    }

    fn tests_result(ok: bool) -> TestsResult {
        TestsResult {
            ok,
            exit_code: None,
            job: "j".into(),
            ran: None,
        }
    }

    #[test]
    fn a_baseline_with_no_smoke_and_failing_tests_fails() {
        let t = tests_result(false);
        assert!(!verdict(
            &CheckWhy::Baseline,
            &starts(true),
            &smoke(0, 0),
            Some(&t),
            None
        ));
    }

    #[test]
    fn a_baseline_with_no_smoke_and_passing_tests_passes() {
        let t = tests_result(true);
        assert!(verdict(
            &CheckWhy::Baseline,
            &starts(true),
            &smoke(0, 0),
            Some(&t),
            None
        ));
    }

    /// `encore test` fails for a service with no `test` command: no tests
    /// is no failing test.
    #[test]
    fn a_baseline_with_no_smoke_and_no_tests_passes() {
        let output = "Error: no selected services, frontends or system test suites have a \
                      \"test\" command; pass one explicitly, e.g. `encore test go test ./...`, or \
                      pass --pass-with-no-tests to pass without running any\n";
        let t = TestsResult {
            ran: tests_ran(output),
            ..tests_result(false)
        };
        assert!(verdict(
            &CheckWhy::Baseline,
            &starts(true),
            &smoke(0, 0),
            Some(&t),
            None
        ));
        assert!(!verdict(
            &CheckWhy::Baseline,
            &starts(false),
            &smoke(0, 0),
            None,
            None
        ));
    }

    #[test]
    fn a_baseline_with_smoke_passing_passes() {
        let t = tests_result(false);
        assert!(verdict(
            &CheckWhy::Baseline,
            &starts(true),
            &smoke(2, 2),
            Some(&t),
            None
        ));
    }

    #[test]
    fn in_meta_finds_only_declared_services() {
        let mut resources = encore_lib::metapb::Resources::default();
        resources
            .services
            .insert("orders".into(), encore_lib::metapb::Service::default());
        let meta = encore_parser::AppProto {
            data: encore_lib::metapb::Data {
                resources: Some(resources),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(in_meta(&meta, "orders"));
        assert!(!in_meta(&meta, "users"));
    }

    use super::super::v1meta::V1Service;
    use encore_lib::apipb;
    use std::collections::BTreeSet;

    fn v1_orders() -> V1Service {
        V1Service {
            name: "orders".into(),
            root: "orders".into(),
            endpoints: vec![
                V1Endpoint {
                    name: "get".into(),
                    methods: vec!["GET".into()],
                    path: "/orders/:id".into(),
                    access: Access::Public,
                    raw: false,
                },
                V1Endpoint {
                    name: "place".into(),
                    methods: vec!["POST".into()],
                    path: "/orders".into(),
                    access: Access::Auth,
                    raw: false,
                },
            ],
            calls: vec!["users".into()],
        }
    }

    fn segment(kind: apipb::path_segment::SegmentType, value: &str) -> apipb::PathSegment {
        apipb::PathSegment {
            r#type: kind as i32,
            value: value.into(),
            ..Default::default()
        }
    }

    /// A typed endpoint at `path`, written as v2 does: `{id}` for a parameter.
    fn v2_endpoint(name: &str, method: &str, path: &str) -> apipb::Endpoint {
        use apipb::path_segment::SegmentType;
        let segments = path
            .trim_start_matches('/')
            .split('/')
            .map(
                |s| match s.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
                    Some(param) => match param.strip_prefix('*') {
                        Some(rest) => segment(SegmentType::Wildcard, rest),
                        None => segment(SegmentType::Param, param),
                    },
                    None => segment(SegmentType::Literal, s),
                },
            )
            .collect();
        apipb::Endpoint {
            name: name.into(),
            encoding: Some(apipb::endpoint::Encoding::TypedHttp(
                apipb::TypedHttpEncoding {
                    path: Some(apipb::Path { segments }),
                    request: vec![apipb::HttpRequestEncoding {
                        methods: vec![method.into()],
                        ..Default::default()
                    }],
                    ..Default::default()
                },
            )),
            ..Default::default()
        }
    }

    fn meta_with(service: &str, endpoints: Vec<apipb::Endpoint>) -> AppProto {
        let mut resources = encore_lib::metapb::Resources::default();
        resources.services.insert(
            service.into(),
            encore_lib::metapb::Service {
                name: service.into(),
                api_specs: vec![apipb::ApiSpec {
                    spec: Some(apipb::api_spec::Spec::Encore(apipb::EncoreApi {
                        endpoints,
                    })),
                }],
                ..Default::default()
            },
        );
        AppProto {
            data: encore_lib::metapb::Data {
                resources: Some(resources),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn ported_orders() -> AppProto {
        meta_with(
            "orders",
            vec![
                v2_endpoint("get", "GET", "/orders/{id}"),
                v2_endpoint("place", "POST", "/orders"),
            ],
        )
    }

    fn diag(path: &str, code: ErrorCode, message: &str) -> Diag {
        (path.into(), code, message.into())
    }

    fn roots() -> Vec<String> {
        vec!["orders".into(), "users".into()]
    }

    fn still_v1(names: &[&str]) -> StillV1 {
        StillV1 {
            services: names.iter().map(|n| n.to_string()).collect(),
            topics: BTreeSet::new(),
        }
    }

    fn with_topics(mut still_v1: StillV1, topics: &[&str]) -> StillV1 {
        still_v1.topics = topics.iter().map(|t| t.to_string()).collect();
        still_v1
    }

    #[test]
    fn fails_when_a_private_v1_endpoint_is_exposed() {
        let mut v1 = v1_orders();
        v1.endpoints[1].access = Access::Private;
        let mut meta = ported_orders();
        let route = |path: &str, method: &str| encore_lib::metapb::GatewayRoute {
            path: path.into(),
            methods: vec![method.into()],
            service: "orders".into(),
            ..Default::default()
        };
        let gateway = encore_lib::metapb::Gateway {
            name: "api".into(),
            routes: vec![route("/orders/{id}", "GET")],
            ..Default::default()
        };
        let resources = meta.data.resources.as_mut().unwrap();
        resources.gateways.insert("api".into(), gateway);
        let judge =
            |meta: &AppProto| judge_parses(meta, &[], "orders", &v1, &roots(), &still_v1(&[]));
        // The public one is exposed, the private one isn't.
        assert_eq!(judge(&meta), Ok(()));
        let resources = meta.data.resources.as_mut().unwrap();
        let api = resources.gateways.get_mut("api").unwrap();
        api.routes.push(route("/orders", "POST"));
        let exposed = Err(vec![
            "/orders is private on v1, but gateway api exposes it".to_string(),
        ]);
        assert_eq!(judge(&meta), exposed);
        // Also at another public path that the gateway rewrites to it.
        let resources = meta.data.resources.as_mut().unwrap();
        let api = resources.gateways.get_mut("api").unwrap();
        api.routes[1] = encore_lib::metapb::GatewayRoute {
            service_path: "/orders".into(),
            ..route("/public", "POST")
        };
        assert_eq!(judge(&meta), exposed);
        // A rewrite to a concrete path reaches the private `/orders/:id` too.
        v1.endpoints[0].access = Access::Private;
        v1.endpoints[1].access = Access::Public;
        let resources = meta.data.resources.as_mut().unwrap();
        let api = resources.gateways.get_mut("api").unwrap();
        api.routes = vec![encore_lib::metapb::GatewayRoute {
            service_path: "/orders/latest".into(),
            ..route("/latest", "GET")
        }];
        assert_eq!(
            judge_parses(&meta, &[], "orders", &v1, &roots(), &still_v1(&[])),
            Err(vec![
                "/orders/:id is private on v1, but gateway api exposes it".to_string(),
            ])
        );
    }

    #[test]
    fn route_keys_meet_in_the_paths_both_match() {
        let meet = |a: &str, b: &str| meet(a, b).map(|s| s.join("/"));
        assert_eq!(
            meet("/orders/latest", "/orders/:").as_deref(),
            Some("orders/latest")
        );
        assert_eq!(meet("/orders/:", "/orders/:").as_deref(), Some("orders/:"));
        assert_eq!(meet("/files/*", "/files/a/b").as_deref(), Some("files/a/b"));
        assert_eq!(meet("/", "/").as_deref(), Some(""));
        // A wildcard takes the rest after a slash, an empty one too.
        assert_eq!(meet("/api/*", "/api"), None);
        assert_eq!(meet("/api/*", "/api/").as_deref(), Some("api/"));
        assert_eq!(meet("/api/:", "/api/"), None);
        // Otherwise a trailing slash is the same route.
        assert_eq!(meet("/orders/", "/orders").as_deref(), Some("orders"));
        assert_eq!(meet("/orders", "/orders/").as_deref(), Some("orders"));
        assert_eq!(meet("/orders", "/orders/:"), None);
        assert_eq!(meet("/orders/latest", "/users/:"), None);
    }

    #[test]
    fn a_route_reaching_a_more_specific_endpoint_does_not_expose_a_private_one() {
        let endpoint = |path: &str, access: Access| V1Endpoint {
            name: path.into(),
            methods: vec!["GET".into()],
            path: path.into(),
            access,
            raw: false,
        };
        let v1 = V1Service {
            name: "users".into(),
            root: "users".into(),
            endpoints: vec![
                endpoint("/users/me", Access::Public),
                endpoint("/users/:id", Access::Private),
                endpoint("/api", Access::Private),
            ],
            calls: vec![],
        };
        let meta = |path: &str| {
            let mut meta = meta_with(
                "users",
                vec![
                    v2_endpoint("me", "GET", "/users/me"),
                    v2_endpoint("get", "GET", "/users/{id}"),
                    v2_endpoint("api", "GET", "/api"),
                ],
            );
            let gateway = encore_lib::metapb::Gateway {
                name: "api".into(),
                routes: vec![encore_lib::metapb::GatewayRoute {
                    path: path.into(),
                    methods: vec!["GET".into()],
                    service: "users".into(),
                    ..Default::default()
                }],
                ..Default::default()
            };
            let resources = meta.data.resources.as_mut().unwrap();
            resources.gateways.insert("api".into(), gateway);
            meta
        };
        let roots = vec!["users".to_string()];
        let judge =
            |path: &str| judge_parses(&meta(path), &[], "users", &v1, &roots, &still_v1(&[]));
        assert_eq!(judge("/users/me"), Ok(()));
        assert_eq!(judge("/api/{*rest}"), Ok(()));
        assert_eq!(
            judge("/users/{id}"),
            Err(vec![
                "/users/:id is private on v1, but gateway api exposes it".to_string()
            ])
        );
    }

    #[test]
    fn a_gateway_route_reaching_a_private_endpoint_by_its_edges_exposes_it() {
        let endpoint = |path: &str, methods: &[&str], access: Access| V1Endpoint {
            name: path.into(),
            methods: methods.iter().map(|m| m.to_string()).collect(),
            path: path.into(),
            access,
            raw: false,
        };
        let v1 = V1Service {
            name: "users".into(),
            root: "users".into(),
            endpoints: vec![
                endpoint("/users/me", &["GET"], Access::Public),
                // Declared with no method: every method.
                endpoint("/users/:id", &[], Access::Private),
                endpoint("/files/*rest", &["GET"], Access::Private),
            ],
            calls: vec![],
        };
        let meta = |path: &str, method: &str| {
            let mut meta = meta_with(
                "users",
                vec![
                    v2_endpoint("me", "GET", "/users/me"),
                    v2_endpoint("get", "*", "/users/{id}"),
                    v2_endpoint("files", "GET", "/files/{*rest}"),
                ],
            );
            let gateway = encore_lib::metapb::Gateway {
                name: "api".into(),
                routes: vec![encore_lib::metapb::GatewayRoute {
                    path: path.into(),
                    methods: vec![method.into()],
                    service: "users".into(),
                    ..Default::default()
                }],
                ..Default::default()
            };
            let resources = meta.data.resources.as_mut().unwrap();
            resources.gateways.insert("api".into(), gateway);
            meta
        };
        let roots = vec!["users".to_string()];
        let judge = |path: &str, method: &str| {
            judge_parses(
                &meta(path, method),
                &[],
                "users",
                &v1,
                &roots,
                &still_v1(&[]),
            )
        };
        let exposes = |path: &str| {
            Err(vec![format!(
                "{path} is private on v1, but gateway api exposes it"
            )])
        };
        // GET /users/me is the public endpoint's; a POST there is the private one's.
        assert_eq!(judge("/users/me", "GET"), Ok(()));
        assert_eq!(judge("/users/me", "POST"), exposes("/users/:id"));
        // `/files/` is the catch-all's empty rest.
        assert_eq!(judge("/files/", "GET"), exposes("/files/*rest"));
        // `/users/me/` is `/users/me`.
        assert_eq!(judge("/users/me/", "GET"), Ok(()));
        assert_eq!(judge("/users/me/", "POST"), exposes("/users/:id"));
    }

    #[test]
    fn passes_when_service_and_endpoints_are_in_meta() {
        let judged = judge_parses(
            &ported_orders(),
            &[],
            "orders",
            &v1_orders(),
            &roots(),
            &still_v1(&[]),
        );
        assert_eq!(judged, Ok(()));
    }

    #[test]
    fn fails_when_the_service_is_not_in_meta() {
        let meta = meta_with("users", vec![]);
        let failures =
            judge_parses(&meta, &[], "orders", &v1_orders(), &roots(), &still_v1(&[])).unwrap_err();
        assert_eq!(failures, vec!["orders is not in the app's metadata"]);
    }

    #[test]
    fn fails_when_an_endpoint_is_missing() {
        let meta = meta_with("orders", vec![v2_endpoint("place", "POST", "/orders")]);
        let failures =
            judge_parses(&meta, &[], "orders", &v1_orders(), &roots(), &still_v1(&[])).unwrap_err();
        assert_eq!(
            failures,
            vec!["GET /orders/:id is not in the app's metadata"]
        );
    }

    #[test]
    fn fails_when_an_endpoint_changed_method() {
        let meta = meta_with(
            "orders",
            vec![
                v2_endpoint("get", "POST", "/orders/{id}"),
                v2_endpoint("place", "POST", "/orders"),
            ],
        );
        let failures =
            judge_parses(&meta, &[], "orders", &v1_orders(), &roots(), &still_v1(&[])).unwrap_err();
        assert_eq!(
            failures,
            vec!["GET /orders/:id is not in the app's metadata"]
        );
    }

    #[test]
    fn fails_on_errors_in_its_own_files() {
        let diags = [diag(
            "orders/api.ts",
            ErrorCode::InvalidServiceRef,
            "this is wrong",
        )];
        let failures = judge_parses(
            &ported_orders(),
            &diags,
            "orders",
            &v1_orders(),
            &roots(),
            &still_v1(&[]),
        )
        .unwrap_err();
        assert_eq!(failures, vec!["orders/api.ts: this is wrong"]);
    }

    #[test]
    fn ignores_errors_in_other_services() {
        let diags = [
            diag("users/users.ts", ErrorCode::InvalidServiceRef, "v1 code"),
            diag("ordersold/x.ts", ErrorCode::InvalidServiceRef, "not orders"),
            diag("encore.app.json", ErrorCode::InvalidServiceRef, "app-level"),
        ];
        let judged = judge_parses(
            &ported_orders(),
            &diags,
            "orders",
            &v1_orders(),
            &roots(),
            &still_v1(&["users"]),
        );
        assert_eq!(judged, Ok(()));
    }

    #[test]
    fn unknown_dependency_on_a_still_v1_service_is_ignored() {
        let diags = [diag(
            "orders/encore.service.json",
            ErrorCode::UnknownDependency,
            "\"clients\" names \"users\", but no service with that name exists in the app",
        )];
        let judged = judge_parses(
            &ported_orders(),
            &diags,
            "orders",
            &v1_orders(),
            &roots(),
            &still_v1(&["users"]),
        );
        assert_eq!(judged, Ok(()));
    }

    #[test]
    fn unknown_dependency_on_a_ported_service_fails() {
        let message =
            "\"clients\" names \"users\", but no service with that name exists in the app";
        let diags = [diag(
            "orders/encore.service.json",
            ErrorCode::UnknownDependency,
            message,
        )];
        let failures = judge_parses(
            &ported_orders(),
            &diags,
            "orders",
            &v1_orders(),
            &roots(),
            &still_v1(&["billing"]),
        )
        .unwrap_err();
        assert_eq!(
            failures,
            vec![format!("orders/encore.service.json: {message}")]
        );
    }

    #[test]
    fn unknown_topic_of_a_still_v1_service_is_ignored() {
        let diags = [
            diag(
                "orders/events.go",
                ErrorCode::UnknownNamedResource,
                "no topic named \"events\" is declared in this app",
            ),
            diag(
                "orders/subs.go",
                ErrorCode::UnknownTopic,
                "Pub/Sub subscription \"tally\" references unknown topic \"events\"",
            ),
        ];
        let judged = judge_parses(
            &ported_orders(),
            &diags,
            "orders",
            &v1_orders(),
            &roots(),
            &with_topics(still_v1(&["users"]), &["events"]),
        );
        assert_eq!(judged, Ok(()));
    }

    #[test]
    fn unknown_topic_no_still_v1_service_declares_fails() {
        let named = "no topic named \"events\" is declared in this app";
        let sub = "Pub/Sub subscription \"tally\" references unknown topic \"events\"";
        let diags = [
            diag("orders/events.go", ErrorCode::UnknownNamedResource, named),
            diag("orders/subs.go", ErrorCode::UnknownTopic, sub),
        ];
        let failures = judge_parses(
            &ported_orders(),
            &diags,
            "orders",
            &v1_orders(),
            &roots(),
            &with_topics(still_v1(&["users"]), &["other"]),
        )
        .unwrap_err();
        assert_eq!(
            failures,
            vec![
                format!("orders/events.go: {named}"),
                format!("orders/subs.go: {sub}")
            ]
        );
    }

    #[test]
    fn unknown_named_resource_of_another_kind_fails() {
        let message = "no secret named \"events\" is declared in this app";
        let diags = [diag(
            "orders/events.go",
            ErrorCode::UnknownNamedResource,
            message,
        )];
        let failures = judge_parses(
            &ported_orders(),
            &diags,
            "orders",
            &v1_orders(),
            &roots(),
            &with_topics(still_v1(&["users"]), &["events"]),
        )
        .unwrap_err();
        assert_eq!(failures, vec![format!("orders/events.go: {message}")]);
    }

    #[test]
    fn topics_are_those_still_v1_services_declare() {
        let dir = tempfile::tempdir().unwrap();
        let write = |path: &str, text: &str| {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write(
            "analytics/topics.go",
            "var Events = pubsub.NewTopic[*Event](\n\t\"events\",\n\tpubsub.TopicConfig{},\n)\n",
        );
        write(
            "analytics/more.ts",
            "export const t = new Topic<Msg>(\"ts-events\", {});\n",
        );
        write(
            "analytics/inner/topic.go",
            "var X = pubsub.NewTopic[*X](\"inner\", cfg)\n",
        );
        write(
            "orders/topic.go",
            "var O = pubsub.NewTopic[*O](\"orders-placed\", cfg)\n",
        );
        let roots = vec![
            "analytics".to_string(),
            "analytics/inner".to_string(),
            "orders".to_string(),
        ];
        let still_v1_roots = BTreeSet::from(["analytics".to_string()]);
        let topics = declared_topics(dir.path(), &roots, &still_v1_roots);
        assert_eq!(
            topics,
            BTreeSet::from(["events".to_string(), "ts-events".to_string()])
        );
    }

    #[test]
    fn setup_ignores_unknown_topics_of_still_v1_services() {
        let roots = vec!["analytics".to_string()];
        let diags = [diag(
            "shared/events.go",
            ErrorCode::UnknownNamedResource,
            "no topic named \"events\" is declared in this app",
        )];
        assert!(judge_setup(&diags, &roots, &still_v1(&["analytics"])).is_err());
        assert_eq!(
            judge_setup(
                &diags,
                &roots,
                &with_topics(still_v1(&["analytics"]), &["events"])
            ),
            Ok(())
        );
    }

    #[test]
    fn setup_fails_on_errors_outside_service_roots() {
        let roots = vec!["orders".to_string(), "users".to_string()];
        let diags = [
            diag("orders/orders.ts", ErrorCode::InvalidServiceRef, "v1 code"),
            diag("users/users.ts", ErrorCode::InvalidServiceRef, "v1 code"),
        ];
        assert_eq!(judge_setup(&diags, &roots, &still_v1(&[])), Ok(()));

        let diags = [
            diag("users/users.ts", ErrorCode::InvalidServiceRef, "v1 code"),
            diag(
                "gateway/encore.gateway.json",
                ErrorCode::InvalidServiceRef,
                "bad gateway",
            ),
        ];
        assert_eq!(
            judge_setup(&diags, &roots, &still_v1(&[])),
            Err(vec!["gateway/encore.gateway.json: bad gateway".to_string()])
        );
    }

    #[test]
    fn setup_ignores_unknown_dependencies_on_still_v1_services() {
        let roots = vec!["auth".to_string()];
        let diags = [diag(
            "gateway/encore.gateway.json",
            ErrorCode::UnknownDependency,
            "\"clients\" names \"auth\", but no service with that name exists in the app",
        )];
        assert_eq!(judge_setup(&diags, &roots, &still_v1(&["auth"])), Ok(()));
    }

    #[test]
    fn a_file_belongs_to_the_innermost_service_root() {
        let roots = vec![String::new(), "orders".into(), "orders/admin".into()];
        assert_eq!(owner("orders/admin/a.ts", &roots), Some("orders/admin"));
        assert_eq!(owner("orders/a.ts", &roots), Some("orders"));
        assert_eq!(owner("ordersold/a.ts", &roots), Some(""));
        let roots = vec!["orders".to_string()];
        assert_eq!(owner("encore.app.json", &roots), None);
    }

    /// A worktree with orders ported to v2 and users still on v1, parsed.
    #[test]
    fn setup_fails_when_encore_app_json_names_another_app() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let app = |id: Option<&str>| V1App {
            id: id.map(String::from),
            services: vec![],
            secrets: Default::default(),
        };
        let other = |found: &str, v1: &str| {
            format!(
                "encore.app.json: its id is \"{found}\", but the v1 app's is \"{v1}\": keep the v1 app's id"
            )
        };
        assert_eq!(other_id(root, &app(Some("v1-app"))), None);
        std::fs::write(root.join("encore.app.json"), r#"{"id": "v1-app"}"#).unwrap();
        assert_eq!(other_id(root, &app(Some("v1-app"))), None);
        // A record from before the id was read has nothing to compare.
        assert_eq!(other_id(root, &app(None)), None);
        assert_eq!(other_id(root, &app(Some(""))), Some(other("v1-app", "")));
        std::fs::write(root.join("encore.app.json"), r#"{"id": "other"}"#).unwrap();
        assert_eq!(
            other_id(root, &app(Some("v1-app"))),
            Some(other("other", "v1-app"))
        );
    }

    #[test]
    fn a_ported_service_beside_a_v1_one_parses() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let write = |path: &str, text: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("encore.app.json", "{}");
        write(
            "users/encore.service.ts",
            "import { Service } from \"encore.dev/service\";\nexport default new Service(\"users\");\n",
        );
        write(
            "users/users.ts",
            "import { api } from \"encore.dev/api\";\n\nexport const get = api(\n  { method: \"GET\", path: \"/users/:id\" },\n  async ({ id }: { id: number }): Promise<{ id: number }> => ({ id }),\n);\n",
        );
        write(
            "orders/encore.service.json",
            "{ \"name\": \"orders\", \"lang\": \"typescript\", \"type\": \"encore-api\", \"clients\": [\"users\"] }",
        );
        write(
            "orders/orders.ts",
            "import { api } from \"@encore.dev/framework\";\n\nexport const get = api(\n  { method: \"GET\", path: \"/orders/:id\" },\n  async ({ id }: { id: number }): Promise<{ id: number }> => ({ id }),\n);\n\nexport const place = api(\n  { method: \"POST\", path: \"/orders\" },\n  async (): Promise<{ ok: boolean }> => ({ ok: true }),\n);\n",
        );
        let session = encore_parser::ParseSession::seed(root.to_path_buf());
        let out = session.output();
        let meta = encore_parser::app_metadata_to_proto(
            &out.metadata,
            &out.usage_records,
            &out.service_refs,
            &out.env_vars,
            &out.definitions,
        );
        let diags = errors(&out, &session.files_by_id(), root);
        assert!(
            diags
                .iter()
                .any(|(_, code, _)| *code == ErrorCode::UnknownDependency),
            "{diags:#?}"
        );
        let judged = judge_parses(
            &meta,
            &diags,
            "orders",
            &v1_orders(),
            &roots(),
            &still_v1(&["users"]),
        );
        assert_eq!(judged, Ok(()), "{diags:#?}");
        assert_eq!(judge_setup(&diags, &roots(), &still_v1(&["users"])), Ok(()));
        // With users counted as ported, its absence is orders' error.
        assert!(
            judge_parses(
                &meta,
                &diags,
                "orders",
                &v1_orders(),
                &roots(),
                &still_v1(&[])
            )
            .is_err()
        );
    }

    #[test]
    fn errors_in_a_nested_service_are_its_own() {
        let roots = vec!["orders".to_string(), "orders/admin".to_string()];
        let diags = [diag(
            "orders/admin/a.ts",
            ErrorCode::InvalidServiceRef,
            "admin's",
        )];
        let judged = judge_parses(
            &ported_orders(),
            &diags,
            "orders",
            &v1_orders(),
            &roots,
            &still_v1(&[]),
        );
        assert_eq!(judged, Ok(()));
    }

    #[test]
    fn a_root_service_owns_what_no_other_service_or_the_app_does() {
        let mut v1 = v1_orders();
        v1.root = ".".into();
        let roots = vec![String::new(), "users".to_string()];
        let diags = [
            diag("users/users.ts", ErrorCode::InvalidServiceRef, "users'"),
            diag("encore.app.json", ErrorCode::InvalidServiceRef, "the app's"),
            diag(
                "gateway/encore.gateway.json",
                ErrorCode::InvalidServiceRef,
                "the gateway's",
            ),
            diag("", ErrorCode::InvalidServiceRef, "nowhere"),
        ];
        let judged = judge_parses(
            &ported_orders(),
            &diags,
            "orders",
            &v1,
            &roots,
            &still_v1(&[]),
        );
        assert_eq!(judged, Ok(()));

        let diags = [diag("api.ts", ErrorCode::InvalidServiceRef, "its own")];
        let judged = judge_parses(
            &ported_orders(),
            &diags,
            "orders",
            &v1,
            &roots,
            &still_v1(&[]),
        );
        assert_eq!(judged, Err(vec!["api.ts: its own".to_string()]));
    }

    #[test]
    fn setup_counts_app_level_errors_beside_a_root_service() {
        let roots = vec![String::new(), "orders".to_string()];
        let diags = [
            diag("orders/orders.ts", ErrorCode::InvalidServiceRef, "v1 code"),
            diag(
                "encore.app.json",
                ErrorCode::InvalidServiceRef,
                "bad manifest",
            ),
            diag(
                "gateway/encore.gateway.json",
                ErrorCode::InvalidServiceRef,
                "bad gateway",
            ),
            diag("", ErrorCode::InvalidServiceRef, "nowhere"),
            diag(
                "shared/util.ts",
                ErrorCode::InvalidServiceRef,
                "bad shared code",
            ),
        ];
        assert_eq!(
            judge_setup(&diags, &roots, &still_v1(&[])),
            Err(vec![
                "encore.app.json: bad manifest".to_string(),
                "gateway/encore.gateway.json: bad gateway".to_string(),
                "nowhere".to_string(),
                "shared/util.ts: bad shared code".to_string(),
            ])
        );
    }

    #[test]
    fn method_forms_for_every_method_are_one() {
        let every: Vec<String> = EVERY_METHOD.iter().map(|m| m.to_string()).collect();
        assert!(every_method(&[]));
        assert!(every_method(&["*".to_string()]));
        assert!(every_method(&every));
        assert!(!every_method(&["GET".to_string(), "POST".to_string()]));
        assert!(takes(&[], "PUT"));
        assert!(takes(&["get".to_string()], "GET"));
        assert!(!takes(&["GET".to_string()], "POST"));
    }

    #[test]
    fn an_endpoint_of_every_method_needs_every_method() {
        let mut v1 = v1_orders();
        v1.endpoints[0].methods = vec!["*".into()];
        let failures = judge_parses(
            &ported_orders(),
            &[],
            "orders",
            &v1,
            &roots(),
            &still_v1(&[]),
        )
        .unwrap_err();
        assert_eq!(failures, vec!["* /orders/:id is not in the app's metadata"]);

        // An empty list is every method too, not none.
        v1.endpoints[0].methods = vec![];
        assert!(
            judge_parses(
                &ported_orders(),
                &[],
                "orders",
                &v1,
                &roots(),
                &still_v1(&[])
            )
            .is_err()
        );
    }

    /// v2 writes `GET, POST` for an endpoint with no method and every method
    /// for `*` or a raw one with none; v1 wrote `*`, nothing, or `GET, POST`.
    #[test]
    fn method_forms_match_as_v2_writes_them() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let write = |path: &str, text: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("encore.app.json", "{}");
        write(
            "orders/encore.service.json",
            "{ \"name\": \"orders\", \"lang\": \"typescript\", \"type\": \"encore-api\" }",
        );
        write(
            "orders/orders.ts",
            "import { api } from \"@encore.dev/framework\";\n\
             export const none = api({ path: \"/none\" }, async (): Promise<{ ok: boolean }> => ({ ok: true }));\n\
             export const star = api({ method: \"*\", path: \"/star\" }, async (): Promise<{ ok: boolean }> => ({ ok: true }));\n\
             export const raw = api.raw({ method: \"*\", path: \"/raw\" }, async (req, resp) => { resp.end(); });\n\
             export const rawnone = api.raw({ path: \"/rawnone\" }, async (req, resp) => { resp.end(); });\n",
        );
        let session = encore_parser::ParseSession::seed(root.to_path_buf());
        let out = session.output();
        let meta = encore_parser::app_metadata_to_proto(
            &out.metadata,
            &out.usage_records,
            &out.service_refs,
            &out.env_vars,
            &out.definitions,
        );
        let diags = errors(&out, &session.files_by_id(), root);
        assert!(diags.is_empty(), "{diags:#?}");
        let endpoint = |name: &str, methods: &[&str], raw: bool| V1Endpoint {
            name: name.into(),
            methods: methods.iter().map(|m| m.to_string()).collect(),
            path: format!("/{name}"),
            access: Access::Public,
            raw,
        };
        let v1 = V1Service {
            name: "orders".into(),
            root: "orders".into(),
            endpoints: vec![
                endpoint("none", &["GET", "POST"], false),
                endpoint("star", &["*"], false),
                endpoint("raw", &[], true),
                endpoint("rawnone", &["GET", "POST"], true),
            ],
            calls: vec![],
        };
        let judged = judge_parses(&meta, &diags, "orders", &v1, &roots(), &still_v1(&[]));
        assert_eq!(judged, Ok(()));
        // GET, POST is not every method.
        let v1 = V1Service {
            endpoints: vec![endpoint("none", &["*"], false)],
            ..v1
        };
        let failures =
            judge_parses(&meta, &diags, "orders", &v1, &roots(), &still_v1(&[])).unwrap_err();
        assert_eq!(failures, vec!["* /none is not in the app's metadata"]);
    }

    #[test]
    fn errors_name_files_relative_to_the_app_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("encore.app.json"), "{}").unwrap();
        std::fs::create_dir_all(root.join("orders")).unwrap();
        std::fs::write(
            root.join("orders/encore.service.json"),
            "{ \"name\": \"orders\", \"lang\": \"typescript\", \"type\": \"encore-api\", \"clients\": [\"nope\"] }",
        )
        .unwrap();
        let session = encore_parser::ParseSession::seed(root.to_path_buf());
        let diags = errors(&session.output(), &session.files_by_id(), root);
        assert_eq!(
            diags.iter().map(|d| d.0.as_str()).collect::<Vec<_>>(),
            vec!["orders/encore.service.json"]
        );
    }

    fn request(method: &str, path: &str, status: u16) -> Smoke {
        Smoke {
            method: method.into(),
            path: path.into(),
            body: None,
            status,
        }
    }

    fn ran(ok: bool, ran: Option<u32>) -> TestsResult {
        TestsResult {
            ran,
            ..tests_result(ok)
        }
    }

    /// The smoke requests are those v1 answered that the plan kept: each
    /// must get v1's status.
    #[test]
    fn matches_the_baseline_statuses() {
        let verdict = |smoke, started| v1_final_verdict(None, &starts(started), &smoke, None, true);
        assert_eq!(verdict(smoke(2, 2), true), (true, false));
        assert_eq!(verdict(smoke(1, 2), true), (false, false));
        assert_eq!(verdict(smoke(0, 2), false), (false, false));
        // None left: nothing to compare.
        assert_eq!(verdict(smoke(0, 0), true), (true, true));
    }

    #[test]
    fn a_v1_passing_service_must_pass_with_tests_run() {
        let base = V1Tests {
            passed: true,
            ran: 3,
        };
        let verdict = |tests: Option<&TestsResult>| {
            v1_final_verdict(Some(base), &starts(true), &smoke(1, 1), tests, true).0
        };
        assert!(!verdict(Some(&ran(true, Some(0)))));
        assert!(!verdict(Some(&ran(false, Some(3)))));
        assert!(!verdict(None));
        assert!(verdict(Some(&ran(true, Some(3)))));
        // Not knowing how many ran is no failure.
        assert!(verdict(Some(&ran(true, None))));

        // v1's failing tests are expected to fail.
        let base = V1Tests {
            passed: false,
            ran: 3,
        };
        assert!(
            v1_final_verdict(
                Some(base),
                &starts(true),
                &smoke(1, 1),
                Some(&ran(false, Some(3))),
                true
            )
            .0
        );
    }

    #[test]
    fn no_baseline_passes_when_really_started() {
        assert_eq!(
            v1_final_verdict(None, &starts(true), &smoke(0, 0), None, true),
            (true, true)
        );
        // v1 didn't start: no smoke requests or tests to compare.
        let failing = ran(false, Some(2));
        assert_eq!(
            v1_final_verdict(None, &starts(true), &smoke(0, 0), Some(&failing), true),
            (true, true)
        );
        assert_eq!(
            v1_final_verdict(None, &starts(false), &smoke(0, 0), None, true),
            (false, true)
        );
        // v1's passing tests are a baseline.
        let base = V1Tests {
            passed: true,
            ran: 2,
        };
        assert_eq!(
            v1_final_verdict(
                Some(base),
                &starts(true),
                &smoke(0, 0),
                Some(&failing),
                true
            ),
            (false, false)
        );
    }

    #[test]
    fn smoke_requests_go_through_the_gateway_after_a_probe() {
        let smoke = vec![request("GET", "/orders", 200)];
        let probe = request("GET", "/", 0);
        assert_eq!(sent(&smoke, false), smoke);
        assert_eq!(sent(&[], false), vec![probe.clone()]);
        assert_eq!(sent(&smoke, true), vec![probe.clone(), smoke[0].clone()]);
        assert_eq!(sent(&[], true), vec![probe]);
    }

    #[test]
    fn the_proxy_s_statuses_are_checked_against_the_trace() {
        for status in [400, 404, 500, 502, 503] {
            assert!(proxy_may_answer(status), "{status}");
        }
        for status in [200, 201, 401, 403, 422] {
            assert!(!proxy_may_answer(status), "{status}");
        }
    }

    #[test]
    fn gateway_404_is_not_started() {
        assert_eq!(
            v1_final_verdict(None, &starts(true), &smoke(0, 0), None, false),
            (false, true)
        );
        assert_eq!(
            v1_final_verdict(None, &starts(true), &smoke(1, 1), None, false),
            (false, false)
        );
    }

    #[test]
    fn tests_ran_are_read_from_the_runners_output() {
        let vitest = " \u{1b}[2m Test Files \u{1b}[22m 1 passed (1)\n\u{1b}[2m      Tests \u{1b}[22m 1 failed | 2 passed (3)\n";
        assert_eq!(tests_ran(vitest), Some(3));
        assert_eq!(
            tests_ran(" Test Files  1 passed (1)\n      Tests  2 passed (2)\n"),
            Some(2)
        );
        assert_eq!(
            tests_ran("Tests:       1 failed, 4 passed, 5 total\n"),
            Some(5)
        );
        assert_eq!(
            tests_ran("No test files found, exiting with code 1\n"),
            Some(0)
        );
        assert_eq!(
            tests_ran("=== RUN   TestA\n--- PASS: TestA (0.00s)\n--- FAIL: TestB (0.00s)\n"),
            Some(2)
        );
        assert_eq!(
            tests_ran("?   \texample.com/app/orders\t[no test files]\n"),
            Some(0)
        );
        assert_eq!(
            tests_ran("ok  \texample.com/app/orders\t0.01s [no tests to run]\n"),
            Some(0)
        );
        assert_eq!(
            tests_ran(
                "?   \texample.com/app/orders/db\t[no test files]\nok  \texample.com/app/orders\t0.2s\n"
            ),
            None
        );
        assert_eq!(tests_ran("something else\n"), None);
    }

    fn kv(key: &str, value: encore_telemetry::otlp::common::v1::any_value::Value) -> KeyValue {
        KeyValue {
            key: key.into(),
            value: Some(encore_telemetry::otlp::common::v1::AnyValue { value: Some(value) }),
        }
    }

    /// A trace as the service proxy records a request to `service`: the
    /// caller's span, the proxy's, and, when `answered` is some, its
    /// attempt at the service with the status the service answered.
    fn proxied(service: &str, answered: Option<i64>) -> Vec<ResourceSpans> {
        use encore_telemetry::otlp::common::v1::any_value::Value;
        use encore_telemetry::otlp::trace::v1::{ScopeSpans, Span, span::SpanKind};
        let target = || {
            kv(
                semconv::attr::ENCORE_TARGET_SERVICE_NAME,
                Value::StringValue(service.into()),
            )
        };
        let mut call = Span {
            span_id: vec![1; 8],
            kind: SpanKind::Client as i32,
            attributes: vec![
                target(),
                kv(
                    semconv::attr::HTTP_RESPONSE_STATUS_CODE,
                    Value::IntValue(404),
                ),
            ],
            ..Default::default()
        };
        call.name = "call".into();
        let proxy = Span {
            span_id: vec![2; 8],
            parent_span_id: vec![1; 8],
            kind: SpanKind::Server as i32,
            ..Default::default()
        };
        let mut spans = vec![call, proxy];
        if let Some(status) = answered {
            spans.push(Span {
                span_id: vec![3; 8],
                parent_span_id: vec![2; 8],
                kind: SpanKind::Client as i32,
                attributes: vec![
                    target(),
                    kv(
                        semconv::attr::HTTP_RESPONSE_STATUS_CODE,
                        Value::IntValue(status),
                    ),
                ],
                ..Default::default()
            });
        }
        vec![ResourceSpans {
            scope_spans: vec![ScopeSpans {
                spans,
                ..Default::default()
            }],
            ..Default::default()
        }]
    }

    #[test]
    fn only_the_services_own_answer_is_its() {
        assert!(service_answered(&proxied("orders", Some(404)), "orders"));
        // The proxy answered itself: the caller's span has the status, no
        // attempt at the service does.
        assert!(!service_answered(&proxied("orders", None), "orders"));
        assert!(!service_answered(&proxied("users", Some(404)), "orders"));
    }
}
