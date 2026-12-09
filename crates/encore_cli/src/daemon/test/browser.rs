//! A system test's browser: a headless Chromium the test session runs for
//! one test, which the test's own tool — Puppeteer, Playwright, chromedp —
//! connects to (see [`encore_browser`]).
//!
//! The session is what makes the browser the test's:
//!
//! - **It reaches the test session at the app's usual addresses.** A
//!   frontend says itself where its API is, which is where `encore run` has
//!   it. The session's own listeners are on ports nobody chose. So each
//!   address `encore run` would give the app — its app port, which reaches
//!   every gateway and frontend by name (`<name>.localhost`), and its
//!   frontends' fallback ports — is routed to where the session has it: a
//!   page's origin and its API's are those of development, with their CORS
//!   and their cookies. A developer's own `encore run`, up on those ports,
//!   is never reached.
//! - **Its requests are the test's.** Each carries the test's id, as the
//!   test's own clients send it, so that what the app does for a click is
//!   done on the test's data and waited for by `settled`.
//! - **What it does is in the test's trace.** Each statement, action and
//!   request is a span under the test's, stored as it ends, and the app's
//!   spans for a request are under the request's: a test reads them with
//!   its telemetry, and a failed test prints them.
//! - **It is recorded.** When the test ends, what its pages showed is
//!   written as one HTML file beside what the test and the app did, if the
//!   test failed, or always if it asked (`record`).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use encore_browser::viewer::{Meta, Row};
use encore_browser::{Route, Tagging};
use encore_telemetry::otlp::common::v1::{AnyValue, InstrumentationScope, KeyValue, any_value};
use encore_telemetry::otlp::items::{Item, Origin, SpanItem};
use encore_telemetry::otlp::resource::v1::Resource;
use encore_telemetry::otlp::trace::v1 as otlp;
use encore_telemetry::semconv::attr;

use crate::daemon::pb;
use crate::daemon::trace::TraceStore;
use crate::daemon::workspace::Workspace;

/// Names a Chromium to run for tests rather than the `browser/chromium`
/// component: its executable.
pub const BROWSER_ENV: &str = "ENCORE_TEST_BROWSER";

/// The component a test's browser is.
const COMPONENT: &str = "browser/chromium";

/// The instrumentation scope a browser's spans are recorded under.
const SCOPE: &str = "encore.browser";

/// What kind of thing a browser's span is of (`step`, `action`, `request`,
/// `problem`).
const KIND_ATTR: &str = "encore.browser.kind";

/// How long recordings are kept in an app's `.encore/test-artifacts`.
const KEEP_ARTIFACTS: Duration = Duration::from_secs(3 * 24 * 60 * 60);

/// How long a test's end waits for its browser's last spans to be stored.
const STORE_WAIT: Duration = Duration::from_secs(2);

/// When what a browser recorded is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Record {
    /// For a test that failed, or whose runner did not say how it ended.
    Failed,
    All,
    Off,
}

impl Record {
    fn parse(said: &str) -> Result<Record, String> {
        match said.trim().to_ascii_lowercase().as_str() {
            "" | "failed" | "on-failure" => Ok(Record::Failed),
            "all" | "on" | "always" => Ok(Record::All),
            "off" | "none" | "never" => Ok(Record::Off),
            other => Err(format!(
                "invalid browser recording setting {other:?}: expected `failed`, `all`, or `off`"
            )),
        }
    }

    fn keeps(self, outcome: pb::test_end::Outcome) -> bool {
        use pb::test_end::Outcome;
        match self {
            Record::All => true,
            Record::Off => false,
            Record::Failed => !matches!(outcome, Outcome::Passed | Outcome::Skipped),
        }
    }
}

/// The browser of one test.
pub(super) struct TestBrowser {
    browser: encore_browser::Browser,
    /// What the test was answered, and is again if it asks again.
    pub(super) response: pb::BrowserResponse,
    record: Record,
    /// Where its recording goes: a directory of the test's own.
    dir: PathBuf,
    /// Whether its data is written as JSON too (see [`Artifacts::data`]).
    data: bool,
    meta: Meta,
    /// The test's span, which the browser's are under: its trace and id.
    root: Option<([u8; 16], [u8; 8])>,
    /// Ends once every span of the browser's is stored.
    storing: tokio::task::JoinHandle<()>,
}

/// The app's addresses as `encore run` gives them, for the checkout of
/// `workspace`: its app port, which reaches every gateway and frontend by
/// name (`<name>.localhost`), and each frontend's fallback port by name, as
/// far as each is known (workspace ADRs 0008, 0009).
struct Usual {
    app: Option<SocketAddr>,
    frontends: HashMap<String, u16>,
}

fn usual(
    workspace: &Workspace,
    frontends: &[String],
    frontend_port: &dyn Fn(&str) -> Option<u16>,
) -> Usual {
    use encore_lib::settings::listen;
    let mut usual = Usual {
        app: None,
        frontends: HashMap::new(),
    };
    for name in frontends {
        if let Some(port) = frontend_port(name) {
            usual.frontends.insert(name.clone(), port);
        }
    }
    // As a client of `encore run` with no flags is planned: see
    // `workspace::conn::ClientParams`.
    let Ok(settings) = encore_lib::settings::ResolvedSettings::for_app(&workspace.id.app_root)
    else {
        return usual;
    };
    let Ok(run_listen) = settings.run_listen() else {
        return usual;
    };
    let Ok(plan) = listen::plan(&run_listen, &[], &[]) else {
        return usual;
    };
    let app = plan.app_addr();
    if app.port() != 0 {
        usual.app = Some(listen::advertised(app));
    }
    usual
}

/// The address of an `http://host:port` URL of this machine's: on
/// `localhost`, a name under it (`api.localhost`), or a loopback address.
fn addr_of(url: &str) -> Option<SocketAddr> {
    let rest = url.strip_prefix("http://")?;
    let authority = rest.split('/').next()?;
    if let Ok(addr) = authority.parse::<SocketAddr>() {
        return Some(addr);
    }
    let (host, port) = authority.rsplit_once(':')?;
    let port: u16 = port.parse().ok()?;
    let host = host.to_ascii_lowercase();
    (host == "localhost" || host.ends_with(".localhost"))
        .then(|| SocketAddr::from(([127, 0, 0, 1], port)))
}

/// The URL of the session's app port: `proxy_url`, or, when the run could
/// not say it as it started (its port was bound late), the app port a name
/// on it gives (`http://api.localhost:53211`): every gateway and frontend is
/// reached on it.
fn session_app_url<'a>(proxy_url: &str, named: impl Iterator<Item = &'a String>) -> String {
    if addr_of(proxy_url).is_some_and(|addr| addr.port() != 0) {
        return proxy_url.to_string();
    }
    named
        .filter_map(|url| addr_of(url))
        .find(|addr| addr.port() != 0)
        .map(|addr| format!("http://localhost:{}", addr.port()))
        .unwrap_or_default()
}

/// `url` with its port made `port`: `http://web.localhost:53211` as
/// `http://web.localhost:4000`.
fn on_port(url: &str, port: u16) -> String {
    let Some(rest) = url.strip_prefix("http://") else {
        return url.to_string();
    };
    let end = rest.find('/').unwrap_or(rest.len());
    let (authority, path) = rest.split_at(end);
    let host = authority
        .rsplit_once(':')
        .map_or(authority, |(host, _)| host);
    format!("http://{host}:{port}{path}")
}

/// The routes of a browser of the session `workspace`, and the address a
/// page reaches each gateway and frontend at.
///
/// The session's app port reaches every gateway and frontend by its name,
/// so it is one route, at the app port `encore run` would have as well as
/// at the session's own. A frontend's fallback port is a route of its own.
fn routes(
    workspace: &Workspace,
    frontend_port: &dyn Fn(&str) -> Option<u16>,
) -> (Vec<Route>, HashMap<String, String>) {
    let (app_url, gateway_urls, frontends) = workspace.with_state(|state| {
        (
            state.proxy_url().unwrap_or_default().to_string(),
            state.gateways().map(|g| g.urls.clone()).unwrap_or_default(),
            state.frontend_fallbacks(),
        )
    });
    let frontend_names: Vec<String> = frontends.keys().cloned().collect();
    let usual = usual(workspace, &frontend_names, frontend_port);

    let mut routes: Vec<Route> = Vec::new();
    let mut urls = HashMap::new();
    // The session's own addresses first: a usual port that happens to be
    // one of them is the session's. Each is tagged as the usual one is.
    let own = |name: &str, url: &str, api: bool, routes: &mut Vec<Route>| {
        let to = addr_of(url)?;
        if !routes.iter().any(|route| route.port == to.port()) {
            routes.push(Route {
                name: name.to_string(),
                port: to.port(),
                to,
                api,
            });
        }
        Some(to)
    };
    let also = |name: &str, port: u16, to: SocketAddr, api: bool, routes: &mut Vec<Route>| {
        if routes.iter().any(|route| route.port == port) {
            return false;
        }
        routes.push(Route {
            name: name.to_string(),
            port,
            to,
            api,
        });
        true
    };

    // The port each name is reached at on the app port: the usual one, if
    // the session's app port could be routed there too.
    let app_url = session_app_url(
        &app_url,
        gateway_urls
            .values()
            .chain(frontends.values().map(|(url, _)| url)),
    );
    let app = own("proxy", &app_url, true, &mut routes);
    let app_port = match (app, usual.app) {
        (Some(to), Some(usual)) if also("proxy", usual.port(), to, true, &mut routes) => {
            Some(usual.port())
        }
        (Some(to), _) => Some(to.port()),
        (None, _) => None,
    };
    let fallbacks: Vec<(String, String, String, Option<SocketAddr>)> = frontends
        .into_iter()
        .map(|(name, (url, fallback))| {
            let to = fallback
                .as_deref()
                .and_then(|fallback| own(&name, fallback, false, &mut routes));
            (name, url, fallback.unwrap_or_default(), to)
        })
        .collect();

    if let Some(port) = app_port {
        urls.insert("proxy".to_string(), format!("http://localhost:{port}"));
    }
    for (name, url) in gateway_urls {
        let url = match app_port {
            Some(port) => on_port(&url, port),
            None => url,
        };
        urls.insert(name, url);
    }
    for (name, url, _fallback, to) in fallbacks {
        // Its usual fallback port reaches the session's, for a page that
        // names it.
        if let (Some(to), Some(port)) = (to, usual.frontends.get(&name)) {
            also(&name, *port, to, false, &mut routes);
        }
        let url = match app_port {
            Some(port) => on_port(&url, port),
            None => url,
        };
        urls.insert(name, url);
    }
    (routes, urls)
}

/// A W3C `traceparent`'s trace and span.
fn parse_traceparent(value: &str) -> Option<([u8; 16], [u8; 8])> {
    let mut parts = value.trim().split('-');
    let (_version, trace, span) = (parts.next()?, parts.next()?, parts.next()?);
    let bytes = |hex: &str, out: &mut [u8]| -> Option<()> {
        if hex.len() != out.len() * 2 {
            return None;
        }
        for (i, byte) in out.iter_mut().enumerate() {
            *byte = u8::from_str_radix(hex.get(i * 2..i * 2 + 2)?, 16).ok()?;
        }
        Some(())
    };
    let (mut trace_id, mut span_id) = ([0u8; 16], [0u8; 8]);
    bytes(trace, &mut trace_id)?;
    bytes(span, &mut span_id)?;
    (trace_id != [0; 16] && span_id != [0; 8]).then_some((trace_id, span_id))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A test's name as part of a path: what of it a file system takes.
fn slug(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if c.is_alphanumeric() {
            out.extend(c.to_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
        if out.len() >= 60 {
            break;
        }
    }
    let out = out.trim_end_matches('-').to_string();
    if out.is_empty() {
        "test".to_string()
    } else {
        out
    }
}

/// Where the recordings of a suite's tests go, and in what form.
#[derive(Debug, Clone, Default)]
pub(crate) struct Artifacts {
    /// The directory each test's recording gets a directory of its own in.
    pub(crate) dir: PathBuf,
    /// Whether what the recording plays back is written as JSON too
    /// (`recording.json`, see [`encore_browser::Recording::data`]), for
    /// what shows it otherwise than its HTML file does.
    pub(crate) data: bool,
}

/// The directory a hidden suite's recordings go in, in its own directory:
/// the run that added the suite reads them there.
pub(crate) const HIDDEN_ARTIFACTS: &str = "artifacts";

impl Artifacts {
    /// Where the recordings of `suite`'s tests go, in the app at `app_root`:
    /// the app's `.encore/test-artifacts`, or a hidden suite's own directory
    /// (see [`encore_parser::ir::Suite::hidden`]), with their data as JSON.
    pub(crate) fn of(app_root: &Path, suite: &encore_parser::ir::Suite) -> Self {
        match suite.hidden {
            true => Self {
                dir: Path::new(&suite.root_dir).join(HIDDEN_ARTIFACTS),
                data: true,
            },
            false => Self {
                dir: artifacts_dir(app_root, &suite.name),
                data: false,
            },
        }
    }
}

/// Where the recordings of `suite`'s tests go, in the app at `app_root`.
fn artifacts_dir(app_root: &Path, suite: &str) -> PathBuf {
    app_root
        .join(".encore")
        .join("test-artifacts")
        .join(slug(suite))
}

/// Removes the recordings in `dir` that are older than [`KEEP_ARTIFACTS`].
fn prune(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > KEEP_ARTIFACTS);
        if old && entry.path().is_dir() {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

fn string(value: &str) -> Option<AnyValue> {
    Some(AnyValue {
        value: Some(any_value::Value::StringValue(value.to_string())),
    })
}

fn nanos(time: SystemTime) -> u64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map(|since| since.as_nanos() as u64)
        .unwrap_or_default()
}

/// A browser's span as the telemetry store keeps spans.
fn to_otlp(
    span: &encore_browser::Span,
    test_id: &str,
    trace_id: [u8; 16],
    root: Option<[u8; 8]>,
) -> otlp::Span {
    use encore_browser::Kind;
    let mut attributes = vec![
        KeyValue {
            key: attr::ENCORE_TEST_ID.to_string(),
            value: string(test_id),
        },
        KeyValue {
            key: KIND_ATTR.to_string(),
            value: string(span.kind.as_str()),
        },
    ];
    attributes.extend(span.attributes.iter().filter_map(|(key, value)| {
        let value = if key == attr::HTTP_RESPONSE_STATUS_CODE {
            // The recording keeps text; OTLP requires an integer.
            Some(AnyValue {
                value: Some(any_value::Value::IntValue(value.parse().ok()?)),
            })
        } else {
            string(value)
        };
        Some(KeyValue {
            key: key.clone(),
            value,
        })
    }));
    otlp::Span {
        trace_id: trace_id.to_vec(),
        span_id: span.id.to_vec(),
        parent_span_id: span
            .parent
            .or(root)
            .map(|id| id.to_vec())
            .unwrap_or_default(),
        name: span.name.clone(),
        kind: match span.kind {
            Kind::Request => otlp::span::SpanKind::Client,
            _ => otlp::span::SpanKind::Internal,
        } as i32,
        start_time_unix_nano: nanos(span.start),
        end_time_unix_nano: nanos(span.end),
        attributes,
        status: span.error.as_ref().map(|error| otlp::Status {
            message: error.clone(),
            code: otlp::status::StatusCode::Error as i32,
        }),
        ..Default::default()
    }
}

/// Who a browser's spans are recorded by.
fn origin() -> Arc<Origin> {
    Arc::new(Origin::new(
        Some(Resource {
            attributes: vec![KeyValue {
                key: attr::SERVICE_NAME.to_string(),
                value: string(encore_browser::viewer::SERVICE),
            }],
            ..Default::default()
        }),
        String::new(),
        Some(InstrumentationScope {
            name: SCOPE.to_string(),
            ..Default::default()
        }),
        String::new(),
    ))
}

impl TestBrowser {
    /// Starts the browser of the test `request` names, called `name`, of
    /// `suite`, in the session `workspace`. `frontend_port` is the stable
    /// port `encore run` has for a frontend of the checkout, if it has one.
    pub(super) async fn start(
        workspace: &Arc<Workspace>,
        suite: &str,
        artifacts: &Artifacts,
        name: &str,
        request: &pb::BrowserRequest,
        frontend_port: &(dyn Fn(&str) -> Option<u16> + Sync),
    ) -> Result<TestBrowser, String> {
        let record = Record::parse(&request.record)?;
        let executable = executable().await?;
        let (routes, urls) = routes(workspace, frontend_port);

        let root = request
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("traceparent"))
            .and_then(|(_, value)| parse_traceparent(value));
        // With no span of the test's to be under, the browser's spans are a
        // trace of their own, found by the test's id on each.
        let trace_id = root
            .map(|(trace, _)| trace)
            .unwrap_or_else(encore_browser::timeline::new_trace_id);

        let dir = artifacts.dir.join(format!(
            "{}-{}",
            slug(name),
            request.test_id.get(..8).unwrap_or(&request.test_id)
        ));
        let recording = match record {
            Record::Off => String::new(),
            _ => dir.join("recording.html").display().to_string(),
        };

        let (spans, mut ended) = tokio::sync::mpsc::unbounded_channel::<encore_browser::Span>();
        let storing = {
            let store: TraceStore = workspace.store().clone();
            let checkout = workspace.id.worktree.clone();
            let test_id = request.test_id.clone();
            let origin = origin();
            let root = root.map(|(_, span)| span);
            tokio::spawn(async move {
                let mut batch = Vec::new();
                while ended.recv_many(&mut batch, 64).await > 0 {
                    let items: Vec<Item> = batch
                        .drain(..)
                        .filter_map(|span| {
                            let span = to_otlp(&span, &test_id, trace_id, root);
                            SpanItem::new(origin.clone(), span).map(Item::Span)
                        })
                        .collect();
                    let (store, checkout) = (store.clone(), checkout.clone());
                    let stored =
                        tokio::task::spawn_blocking(move || store.insert_for(&checkout, &items))
                            .await;
                    if let Ok(Err(err)) = stored {
                        tracing::debug!(error = %err, "a test's browser: spans not stored");
                    }
                }
            })
        };

        let response = pb::BrowserResponse {
            ws_endpoint: String::new(),
            urls,
            recording,
        };
        let browser = encore_browser::Browser::launch(encore_browser::Config {
            executable,
            args: request.args.clone(),
            window: (request.width, request.height),
            routes,
            tagging: Tagging {
                headers: request
                    .headers
                    .iter()
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect(),
                trace_id: Some(hex(&trace_id)),
            },
            info: serde_json::json!({
                "recording": response.recording,
                "urls": response.urls,
            }),
            spans: Some(spans),
            discard: record == Record::Off,
        })
        .await
        .map_err(|err| err.to_string())?;

        Ok(TestBrowser {
            response: pb::BrowserResponse {
                ws_endpoint: browser.ws_url().to_string(),
                ..response
            },
            browser,
            record,
            dir,
            data: artifacts.data,
            meta: Meta {
                name: name.to_string(),
                suite: suite.to_string(),
                test_id: request.test_id.clone(),
                outcome: String::new(),
            },
            root,
            storing,
        })
    }

    /// Ends the browser of a test that ended as `outcome` says, and writes
    /// what it recorded if that is kept. `app` gives the spans the session
    /// has for the test, once the browser's own are stored: an encoded OTLP
    /// `ExportTraceServiceRequest`.
    pub(super) async fn finish<F>(
        self,
        outcome: pb::test_end::Outcome,
        began: SystemTime,
        app: impl FnOnce() -> F,
    ) where
        F: std::future::Future<Output = Option<Vec<u8>>>,
    {
        use pb::test_end::Outcome;
        let keep = self.record.keeps(outcome);
        let recording = self.browser.finish(keep).await;
        // The browser is gone, and with it the last of what hands out
        // spans: the rest are stored, then the task ends.
        let _ = tokio::time::timeout(STORE_WAIT, self.storing).await;
        let Some(recording) = recording else {
            return;
        };

        let mut meta = self.meta;
        meta.outcome = match outcome {
            Outcome::Passed => "passed",
            Outcome::Failed => "failed",
            Outcome::Skipped => "skipped",
            Outcome::Unspecified => "",
        }
        .to_string();

        let mut rows = recording.rows();
        let root = self.root.map(|(_, span)| hex(&span));
        if let Some(root) = &root {
            // The test's own span ends after the test, and is not stored
            // yet: the row the rest hang from.
            let now = nanos(SystemTime::now()) as f64 / 1e6;
            for row in rows.iter_mut().filter(|row| row.parent.is_empty()) {
                row.parent = root.clone();
            }
            rows.push(Row {
                id: root.clone(),
                kind: "test".to_string(),
                service: "test".to_string(),
                name: meta.name.clone(),
                start_ms: nanos(began) as f64 / 1e6,
                end_ms: now,
                ..Default::default()
            });
        }
        if let Some(spans) = app().await {
            rows.extend(app_rows(&spans, root.as_deref()));
        }

        let (dir, data) = (self.dir, self.data);
        let written = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            if let Some(parent) = dir.parent() {
                std::fs::create_dir_all(parent)?;
                prune(parent);
            }
            std::fs::create_dir_all(&dir)?;
            std::fs::write(dir.join("recording.html"), recording.html(&meta, &rows))?;
            if data {
                std::fs::write(dir.join("recording.json"), recording.data(&meta, &rows))?;
            }
            // For what reads no HTML, such as an agent: the timeline, and
            // how each page was left.
            let timeline = serde_json::json!({"test": meta, "timeline": rows});
            std::fs::write(
                dir.join("timeline.json"),
                serde_json::to_vec_pretty(&timeline).unwrap_or_default(),
            )?;
            for (i, (_, png)) in recording.screenshots.iter().enumerate() {
                std::fs::write(dir.join(format!("page-{}.png", i + 1)), png)?;
            }
            Ok(())
        })
        .await;
        if let Ok(Err(err)) = written {
            tracing::warn!(error = %err, "a test's browser: recording not written");
        }
    }
}

/// The app's spans for a test, as rows of its recording's timeline: every
/// span of `spans`, an encoded `ExportTraceServiceRequest`, but the
/// browser's own and the test's span `root`, which the recording has.
fn app_rows(spans: &[u8], root: Option<&str>) -> Vec<Row> {
    use encore_telemetry::otlp::collector::trace::v1::ExportTraceServiceRequest;
    use prost::Message as _;
    let Ok(exported) = ExportTraceServiceRequest::decode(spans) else {
        return Vec::new();
    };
    let text = |value: &Option<AnyValue>| match value.as_ref()?.value.as_ref()? {
        any_value::Value::StringValue(text) => Some(text.clone()),
        any_value::Value::IntValue(n) => Some(n.to_string()),
        any_value::Value::BoolValue(b) => Some(b.to_string()),
        any_value::Value::DoubleValue(d) => Some(d.to_string()),
        _ => None,
    };
    let mut rows = Vec::new();
    for resource_spans in exported.resource_spans {
        let service = resource_spans
            .resource
            .as_ref()
            .and_then(|resource| {
                resource
                    .attributes
                    .iter()
                    .find(|kv| kv.key == attr::SERVICE_NAME)
            })
            .and_then(|kv| text(&kv.value))
            .unwrap_or_default();
        for scope_spans in resource_spans.scope_spans {
            if scope_spans
                .scope
                .as_ref()
                .is_some_and(|scope| scope.name == SCOPE)
            {
                continue;
            }
            for span in scope_spans.spans {
                let id = hex(&span.span_id);
                if Some(id.as_str()) == root {
                    continue;
                }
                let failed = span
                    .status
                    .as_ref()
                    .is_some_and(|status| status.code == otlp::status::StatusCode::Error as i32);
                let error = match (&span.status, failed) {
                    (Some(status), true) if !status.message.is_empty() => status.message.clone(),
                    (_, true) => "failed".to_string(),
                    _ => String::new(),
                };
                let kind = match otlp::span::SpanKind::try_from(span.kind) {
                    Ok(otlp::span::SpanKind::Server) => "server",
                    Ok(otlp::span::SpanKind::Client) => "client",
                    Ok(otlp::span::SpanKind::Producer) => "producer",
                    Ok(otlp::span::SpanKind::Consumer) => "consumer",
                    _ => "internal",
                };
                rows.push(Row {
                    id,
                    parent: hex(&span.parent_span_id),
                    kind: kind.to_string(),
                    service: if service.is_empty() {
                        "app".to_string()
                    } else {
                        service.clone()
                    },
                    name: span.name.clone(),
                    start_ms: span.start_time_unix_nano as f64 / 1e6,
                    end_ms: span.end_time_unix_nano as f64 / 1e6,
                    error,
                    attributes: span
                        .attributes
                        .iter()
                        .filter_map(|kv| Some((kv.key.clone(), text(&kv.value)?)))
                        .collect(),
                });
            }
        }
    }
    rows
}

/// The Chromium tests run: the one [`BROWSER_ENV`] names, or the
/// `browser/chromium` component, installed now if it is not.
async fn executable() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os(BROWSER_ENV).filter(|path| !path.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    let platform = encore_lib::components::Platform::host();
    let installer = crate::components::Installer::global();
    let entry = installer
        .manifest()
        .get(COMPONENT)
        .cloned()
        .ok_or_else(|| {
            format!("this version of Encore does not include the {COMPONENT} component")
        })?;
    let installed = installer
        .need_entry(&entry, platform)
        .await
        .map_err(|err| format!("browser tests require the {COMPONENT} component: {err}"))?;
    let path = crate::components::cli::executable_in(&entry, &installed.dir, platform)
        .ok_or_else(|| format!("the {COMPONENT} component does not contain an executable"))?;
    if !path.is_file() {
        return Err(format!(
            "the {COMPONENT} component at {} is missing {}; reinstall it with \
             `encore component add {COMPONENT}`",
            installed.dir.display(),
            path.file_name().unwrap_or_default().to_string_lossy()
        ));
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_recording_is_kept_for_a_test_that_may_have_failed() {
        use pb::test_end::Outcome;
        let failed = Record::parse("").unwrap();
        assert_eq!(failed, Record::Failed);
        assert!(failed.keeps(Outcome::Failed));
        // A runner that does not say how its tests end.
        assert!(failed.keeps(Outcome::Unspecified));
        assert!(!failed.keeps(Outcome::Passed));
        assert!(!failed.keeps(Outcome::Skipped));
        assert!(Record::parse("all").unwrap().keeps(Outcome::Passed));
        assert!(!Record::parse("off").unwrap().keeps(Outcome::Failed));
        assert!(Record::parse("sometimes").is_err());
    }

    #[test]
    fn a_traceparent_gives_the_test_s_trace_and_span() {
        let parsed =
            parse_traceparent("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01").unwrap();
        assert_eq!(hex(&parsed.0), "0af7651916cd43dd8448eb211c80319c");
        assert_eq!(hex(&parsed.1), "b7ad6b7169203331");
        assert_eq!(parse_traceparent("00-abc-def-01"), None);
        assert_eq!(
            parse_traceparent(&format!("00-{}-{}-01", "0".repeat(32), "0".repeat(16))),
            None
        );
    }

    #[test]
    fn a_test_s_name_makes_a_directory_s() {
        assert_eq!(
            slug("checkout › pays from the browser"),
            "checkout-pays-from-the-browser"
        );
        assert_eq!(slug("TestPays/with_card"), "testpays-with-card");
        assert_eq!(slug("///"), "test");
        assert!(slug(&"long name ".repeat(20)).len() <= 60);
    }

    #[test]
    fn a_session_s_address_is_read_from_its_url() {
        assert_eq!(
            addr_of("http://127.0.0.1:4000"),
            Some(SocketAddr::from(([127, 0, 0, 1], 4000)))
        );
        assert_eq!(
            addr_of("http://localhost:5173/"),
            Some(SocketAddr::from(([127, 0, 0, 1], 5173)))
        );
        assert_eq!(
            addr_of("http://api.localhost:4000"),
            Some(SocketAddr::from(([127, 0, 0, 1], 4000)))
        );
        assert_eq!(addr_of("https://example.com"), None);
        let named = ["http://api.localhost:53211".to_string()];
        assert_eq!(
            session_app_url("http://127.0.0.1:53211", named.iter()),
            "http://127.0.0.1:53211"
        );
        assert_eq!(
            session_app_url("", named.iter()),
            "http://localhost:53211",
            "a session whose app port was bound late is found by its names"
        );
        assert_eq!(session_app_url("", std::iter::empty()), "");
        assert_eq!(
            on_port("http://web.localhost:53211", 4000),
            "http://web.localhost:4000"
        );
        assert_eq!(
            on_port("http://localhost:53211/", 4000),
            "http://localhost:4000/"
        );
    }

    #[test]
    fn a_browser_response_status_is_an_otlp_integer_and_recording_text() {
        let now = SystemTime::now();
        let recording = encore_browser::Recording {
            spans: vec![encore_browser::Span {
                id: [1; 8],
                parent: None,
                kind: encore_browser::Kind::Request,
                name: "GET http://localhost:4000/orders".into(),
                start: now,
                end: now,
                error: None,
                attributes: vec![
                    ("http.response.status_code".into(), "204".into()),
                    ("http.request.method".into(), "GET".into()),
                ],
            }],
            ..Default::default()
        };
        let rows = recording.rows();
        assert_eq!(
            serde_json::to_value(&rows).unwrap()[0]["attributes"][0],
            serde_json::json!(["http.response.status_code", "204"])
        );

        let stored = to_otlp(&recording.spans[0], "abc", [2; 16], None);
        let value = |key| {
            stored
                .attributes
                .iter()
                .find(|kv| kv.key == key)
                .and_then(|kv| kv.value.as_ref()?.value.as_ref())
        };
        assert_eq!(
            value("http.response.status_code"),
            Some(&any_value::Value::IntValue(204))
        );
        assert_eq!(
            value("http.request.method"),
            Some(&any_value::Value::StringValue("GET".into()))
        );
    }

    #[test]
    fn a_browser_s_span_is_stored_under_the_test_s() {
        let now = SystemTime::now();
        let span = encore_browser::Span {
            id: [1; 8],
            parent: None,
            kind: encore_browser::Kind::Request,
            name: "POST http://localhost:4000/orders".into(),
            start: now,
            end: now,
            error: Some("answered 500".into()),
            attributes: vec![("url.full".into(), "http://localhost:4000/orders".into())],
        };
        let stored = to_otlp(&span, "abc", [2; 16], Some([3; 8]));
        assert_eq!(stored.parent_span_id, vec![3; 8]);
        assert_eq!(stored.trace_id, vec![2; 16]);
        assert_eq!(stored.kind, otlp::span::SpanKind::Client as i32);
        assert_eq!(stored.status.unwrap().message, "answered 500");
        assert!(
            stored
                .attributes
                .iter()
                .any(|kv| kv.key == attr::ENCORE_TEST_ID)
        );

        // A span with a cause of the browser's own is under that.
        let child = encore_browser::Span {
            parent: Some([4; 8]),
            ..span
        };
        assert_eq!(
            to_otlp(&child, "abc", [2; 16], Some([3; 8])).parent_span_id,
            vec![4; 8]
        );
    }
}
