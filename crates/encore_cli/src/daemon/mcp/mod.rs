//! The Model Context Protocol server: an app, as an agent's tools.
//!
//! An agent working on an Encore app wants what a developer has in `encore
//! run` — call a service, read what it logged, see why a build failed, query a
//! database — without a terminal to keep `encore run` open in. The daemon
//! already holds every app's run and its history, so the server is an adapter:
//! each tool is one of the daemon's own RPCs, with the answer written out as
//! text an agent reads well. Nothing here knows more than a CLI command would.
//!
//! It is served over MCP's Streamable HTTP transport, on the daemon's HTTP
//! address beside the API, at one endpoint for every app: [`ENDPOINT`]. A tool
//! about an app takes it as its `app` argument: the app's directory, or any
//! directory in it, which is what an agent knows. Each request is a POST of
//! its own, and stands alone: the protocol (revision 2026-07-28) keeps no
//! session, and nor does this server for its clients. A client from before
//! that revision opens with `initialize` instead, and is answered as the
//! revision it asks for, in a session that holds only what it subscribed to
//! (see [`sessions`]). A request reaches the server past the API's guard (see
//! [`api::web`](super::api::web)): from this machine, addressed to it, and from
//! no page or the dashboard's. It takes no credential; which clients use which
//! checkout is recorded, by the name each gives (see [`clients`]).
//!
//! Each checkout of an app — a workspace — is a resource, which reads as its
//! state and which a client can subscribe to, to be told when it changes (see
//! [`notify`]).
//!
//! An agent's client is not a process the daemon can ask for its
//! environment, as it asks `encore run`'s: a service an agent's call is the
//! first to start starts in the daemon's environment.
//!
//! There is no "start the app" tool. A tool that needs the app opens it, and a
//! request starts the service it is for. Following the app is a tool too
//! (`logs` with `after`): it long-polls the app's history from a cursor, which
//! every host can do, where a notification is something only some hosts act
//! on.

mod analytics;
mod apps;
mod bug_report;
mod check;
mod clickhouse;
pub(crate) mod clients;
mod config;
mod cors;
mod cron;
mod developer;
mod env;
mod namespaces;
mod notify;
mod objects;
mod policy;
mod postgres;
mod propagation;
mod pubsub;
mod redis;
mod release;
mod secrets;
mod services;
mod sessions;
mod telemetry;
mod units;
mod validate;

use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::body::{Body, Bytes};
use axum::extract::{Path as UrlPath, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use super::api::Api;
use super::app_registry::{AppRegistry, Identity, WorkspaceEntry};
use super::migrate::{self, runner::Runner};
use super::pb::{self, RunUnitState};
use super::workspace::ClusterTornDown;
use super::{DaemonService, workspace};
use clients::{ClientInfo, Clients, ToolCall};
use sessions::{Session, Sessions};

/// Where the server is, on the daemon's HTTP address.
pub(crate) const ENDPOINT: &str = "/mcp";

/// The name the server gives itself.
const SERVER_NAME: &str = "encore";

/// The protocol revision the server speaks without a handshake: every request
/// says it is of this revision, and stands alone.
const MODERN: &str = "2026-07-28";

/// The revisions a client opens with `initialize`, newest first. A client that
/// asks for one of these gets it; one that asks for anything else is offered
/// the newest and decides for itself.
const LEGACY: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26"];

/// How long a client may keep the tool list, and what `server/discover` says,
/// before asking again. They change only with the daemon.
const LIST_TTL: Duration = Duration::from_secs(60 * 60);

/// How long a client may keep the list of resources: it lists the checkouts
/// of apps on this machine, which change as apps are used.
const RESOURCES_TTL: Duration = Duration::from_secs(60);

/// How often a tool call's response says it is still coming while the tool
/// runs. It keeps a quiet call from looking dead to whatever times out idle
/// connections, and a client that has gone is found out by the write failing
/// — which is what cancels the call.
const KEEP_ALIVE: Duration = Duration::from_secs(10);

// JSON-RPC's error codes, and MCP's.
const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const HEADER_MISMATCH: i64 = -32020;
/// MCP's before 2026-07-28: there is no resource by the URI asked for. That
/// revision says so with `INVALID_PARAMS`.
const RESOURCE_NOT_FOUND: i64 = -32002;
const UNSUPPORTED_VERSION: i64 = -32022;

/// How much of a response body, a log listing or a metadata dump a tool
/// returns before cutting it short. An agent's context is not a terminal's
/// scrollback: what does not fit is said to be missing, with how to narrow.
const MAX_TEXT: usize = 24 * 1024;

/// How long `test` waits for the tests to finish before answering with what
/// there is so far.
const DEFAULT_JOB_WAIT: Duration = Duration::from_secs(120);

/// The longest a tool waits, whatever it is told: hosts give up on a tool
/// call that says nothing for too long.
const MAX_WAIT: Duration = Duration::from_secs(300);

const INSTRUCTIONS: &str = "\
Tools for working with Encore apps on this machine. Every app-scoped tool takes \
`app`: the absolute path to the app's root directory (or any subdirectory inside \
it, such as your current working directory). You do not need to start the app \
first: calling an endpoint starts its service on demand, and querying a database \
starts that database. Idle services are stopped automatically.

- `call` sends an HTTP request to a service or gateway and returns the response \
along with resulting log lines, downstream calls, and any cold start. Use it to \
verify changes.
- `status` reports what services exist, what is running or stale, any open \
problems, and any Encore downloads currently in progress.
- `logs` reads app events; pass `after` to wait for new events.
- `traces_list` lists stored traces, and `traces_get` inspects a single trace's \
spans and logs. `test` runs the app's tests.
- `metrics_list` lists app metrics with summary stats, and `metrics_get` shows \
series and trends for a metric.
- `attributes_list` lists attribute keys found on logs, spans, or metric series \
along with their most frequent values; `attributes_get` lists values for a single \
key. Use these to build `attributes` filters for `logs`, `traces_list`, and `metrics_get`.
- `propagation` lists service-to-service calls that lost request context (trace \
or Request Context) and explains how to fix each one.
- System tests (in directories with `encore.systest.json`) run against a separate \
test session with isolated telemetry. Pass `test_session: true` to the telemetry \
tools above to inspect it; each test's spans carry the `encore.test.id` attribute.
- `validate` runs a temporary, one-off system test file against the app without \
modifying project files, verifying behavior across services, databases, topics, \
and frontends. It returns each test's result, trace, and browser recordings; use \
`validation_get` to poll longer runs.
- Local infrastructure tools: `postgres_*` runs SQL and migrations; `clickhouse_*` \
runs ClickHouse SQL and inspects tables, migrations, and recent queries; `objects_*` \
reads and writes object storage buckets; `redis_*` inspects and modifies Redis \
databases; `pubsub_*` publishes to topics, inspects subscription queues and message \
history, and pauses, discards, or replays dead messages; `cron_trigger` runs a cron \
job immediately, `cron_list` shows scheduled cron jobs, and `cron_set` toggles \
scheduled runs; `secrets_*` checks and sets local secret values.
- A database applies its migrations when it starts, so a migration added or reverted \
while it runs stays unapplied. While any is, `status`, `call`, `rebuild`, \
`sessions_open`, `cron_trigger`, and `pubsub_publish` add a warning as a separate \
content block, with the `postgres_migrate` or `clickhouse_migrate` call that applies it.
- `config_*` inspects resolved config values and their source files, checks schemas \
and config files (or candidate values before writing), and updates individual values \
in place without rewriting the file. `env_set` sets a variable in one of the app's \
`.env` files.
- When a value must be supplied by the developer, use `config_ask` or `env_ask` to \
prompt them with a form for the chosen config path or environment variable; the form \
writes the value and reports back. `secrets_list` provides a similar form for secrets.
- `build_check` validates everything a build needs without compiling or running tests \
(parsing, need invariants, policies, configs, packaging/entrypoints, lockfiles, `.env` \
hygiene, migrations, and git hygiene). `deploy_check` composes `build_check` with Encore \
Platform checks (environment state, `app_root_relpath`, cloud secrets coverage, and \
uncommitted changes) across all non-deleted persistent environments plus a hypothetical \
preview environment, or for specific existing `envs` and/or hypothetical `env_types`.
- `policy_check` evaluates CEL policies (in `encore.app.json` and `encore.domain.json`) \
against the app, `policy_list` lists them, and `policy_eval` tests an expression. \
Policy violations never block local runs; while any exist, `status`, `call`, `rebuild`, \
`metadata`, and `test` append a warning.
- `cors_check` shows each gateway's effective local CORS policy and CSRF check and, \
given a page origin, simulates how a browser handles a request, explains any CORS \
rejection, and says whether the CSRF check refuses it.
- `sessions_open` opens a local session (like `encore run`, which `call` also does \
automatically) and reports URLs for services, gateways, and frontends; pass `services` \
or `frontends` to start them eagerly, and `services_stop` to stop them. `sessions_list` \
lists active sessions across all apps, and `sessions_stop` stops one.
- `bug_report` files a bug or friction report about Encore itself to the Encore team \
(in English, with a reproducer when possible, and never containing private code or \
data). Show the report to the user and obtain their approval before sending it. \
`bug_reports` checks the status of reports filed from this machine, and `status` \
notes when one is fixed.

After source edits, running services become *stale* and continue serving their \
previous build. Services also become stale when their runtime config or secrets \
change, because those are read at startup. Frontend dev servers reload their own \
source automatically, but become stale if their `dev` command, hooks, or `gateways` \
change. App config file edits take effect in running services without a restart. \
Sessions opened or used by MCP tools live-reload automatically after 5 seconds of \
quiet unless `run.watch` is disabled or `sessions_open` received `live_reload: false`. \
If a background rebuild fails, the error is reported at the end of the next tool \
response. `call`, `cron_trigger`, and `pubsub_publish` rebuild stale services first \
unless told otherwise. Failed builds keep the previous build running and appear as \
problems in `status`.

Each app checkout is exposed as a resource at `encore://apps/<app-id>/workspaces/<name>`, \
representing its session, service states, problems, and stale units (`status` shows the \
resource URI for an app directory). Subscribe to it to be notified when services restart, \
fail, or become stale, or when problems appear.";

/// The paragraph of [`INSTRUCTIONS`] about the bug report tools, left out
/// while they are turned off.
const BUG_REPORT_INSTRUCTIONS: &str = "\
- `bug_report` files a bug or friction report about Encore itself to the Encore team \
(in English, with a reproducer when possible, and never containing private code or \
data). Show the report to the user and obtain their approval before sending it. \
`bug_reports` checks the status of reports filed from this machine, and `status` \
notes when one is fixed.
";

/// `tools`, without the bug report tools unless `enabled`.
fn with_bug_reports(tools: Vec<Value>, enabled: bool) -> Vec<Value> {
    if enabled {
        return tools;
    }
    tools
        .into_iter()
        .filter(|t| !bug_report::TOOL_NAMES.contains(&t["name"].as_str().unwrap_or_default()))
        .collect()
}

/// [`INSTRUCTIONS`], without the paragraph about bug reports unless
/// `enabled`.
fn instructions_with_bug_reports(enabled: bool) -> String {
    if enabled {
        INSTRUCTIONS.to_string()
    } else {
        INSTRUCTIONS.replace(BUG_REPORT_INSTRUCTIONS, "")
    }
}

/// What an `app` argument is, as the tools describe it.
const APP_ARGUMENT: &str = "The app: the absolute path of its directory, or of any \
    directory in it, such as the one you are working in.";

/// The tools as one request sees them: who is asking, and, for a tool about
/// an app, which checkout of it. Made afresh for every request.
#[derive(Clone)]
struct Tools {
    /// The daemon's API, whose handlers some tools are made of.
    api: Api,
    daemon: DaemonService,
    /// What turns a path, a workspace's ref or a workspace's URI into its
    /// checkout. `None` without a management database.
    apps: Option<Arc<AppRegistry>>,
    /// The record of which clients use which checkout. `None` without a
    /// management database.
    clients: Option<Arc<Clients>>,
    /// Who the client says it is, if it says.
    client_info: Option<ClientInfo>,
    /// The session of a client of an earlier revision, if it is in one.
    session: Option<Arc<Session>>,
    /// The checkout the tool called is about: its `app` argument, found.
    checkout: Option<Checkout>,
    /// Who the client says it is, for the other clients of the app to see.
    client: String,
    /// The migration agent session the request is from, when it came to the
    /// migration's own endpoint (`/mcp/migration/<token>`): its tools are the
    /// migration's, not the app's (see [`migrate::tools`]).
    migration: Option<(Arc<Runner>, String)>,
    /// Who made the request, as the usage it reports says (see [`analytics`]).
    /// `None` while telemetry is off, when there is none to report.
    caller: Option<analytics::Caller>,
}

/// A checkout of an app, as a tool is about it.
#[derive(Clone, Debug)]
struct Checkout {
    root: String,
    /// The app's storage key.
    app_key: String,
    /// See [`Identity::app_id`].
    app_id: String,
    /// The workspace's name.
    workspace: String,
}

impl Checkout {
    fn of(identity: &Identity) -> Self {
        Self {
            root: identity.app_root.to_string_lossy().into_owned(),
            app_key: identity.key.clone(),
            app_id: identity.app_id().to_string(),
            workspace: identity.workspace.clone(),
        }
    }

    fn found(entry: WorkspaceEntry) -> Self {
        Self {
            root: entry.root,
            app_key: entry.app_key,
            app_id: entry.app_id,
            workspace: entry.name,
        }
    }

    /// The checkout as a resource: see [`notify`].
    fn uri(&self) -> String {
        notify::uri(&self.app_id, &self.workspace)
    }
}

/// Which app and checkout `root` is: as the registry knows it, or as follows
/// from the checkout alone without one.
fn identify(apps: Option<&AppRegistry>, root: &Path) -> Identity {
    match apps {
        Some(apps) => apps.identify(root),
        None => Identity::derived(root),
    }
}

/// The endpoint: see the module docs.
pub(crate) fn routes(api: Api) -> axum::Router {
    let (daemon, apps) = (api.daemon().clone(), api.app_registry().cloned());
    let clients = api.mcp_clients().cloned();
    axum::Router::new()
        .route(ENDPOINT, any(serve))
        .route(
            &format!("{}/{{token}}", migrate::MCP_ENDPOINT),
            any(serve_migration),
        )
        .with_state(Arc::new(Endpoints {
            api,
            daemon,
            apps,
            clients,
            sessions: Sessions::default(),
            analytics: analytics::Analytics::default(),
        }))
}

struct Endpoints {
    /// The daemon's API, whose handlers some tools are made of.
    api: Api,
    daemon: DaemonService,
    /// What turns a path into a checkout. `None` when the daemon has no
    /// management database, and so no record of apps.
    apps: Option<Arc<AppRegistry>>,
    /// The record of which clients use which checkout. `None` when the
    /// daemon has no management database.
    clients: Option<Arc<Clients>>,
    /// The sessions of clients of earlier revisions.
    sessions: Sessions,
    /// The sessions the usage of clients without one is reported in.
    analytics: analytics::Analytics,
}

async fn serve(
    State(endpoints): State<Arc<Endpoints>>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    endpoints.serve(method, &headers, body, None).await
}

/// The migration's own endpoint: the same protocol, the tools of the agent
/// session the token was given to.
async fn serve_migration(
    State(endpoints): State<Arc<Endpoints>>,
    UrlPath(token): UrlPath<String>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let found = endpoints
        .api
        .migrations()
        .and_then(|migrations| migrations.by_token(&token));
    let Some(migration) = found else {
        let message = "no migration agent session has this token: it is given to the agents \
                       `encore migrate` starts, and only while the daemon that gave it runs";
        return rpc_error(StatusCode::NOT_FOUND, Value::Null, INVALID_REQUEST, message);
    };
    endpoints
        .serve(method, &headers, body, Some(migration))
        .await
}

/// Which revision of the protocol a request is of.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Era {
    /// 2026-07-28: everything a request needs is in it.
    Modern,
    /// A revision that opens with `initialize`.
    Legacy,
}

impl Endpoints {
    async fn serve(
        &self,
        method: Method,
        headers: &HeaderMap,
        body: Bytes,
        migration: Option<(Arc<Runner>, String)>,
    ) -> Response {
        // The session a client of an earlier revision says it is in.
        let session_id = headers
            .get(sessions::HEADER)
            .and_then(|id| id.to_str().ok())
            .map(str::to_string);
        // Each request is a POST. A GET opens the stream a client of an
        // earlier revision is told things on, and a DELETE ends its session.
        match method {
            Method::POST => {}
            Method::GET if accepts_events(headers) => {
                return match self.session(session_id.as_deref()) {
                    Ok(Some(session)) => {
                        let apps = self.apps.clone();
                        notify::legacy(session.subscriptions(), self.api.clone(), move |root| {
                            identify(apps.as_deref(), root)
                        })
                        .await
                    }
                    Ok(None) => {
                        let message = "a stream is opened in a session: send the Mcp-Session-Id \
                                       that `initialize` was answered with";
                        rpc_error(
                            StatusCode::BAD_REQUEST,
                            Value::Null,
                            INVALID_REQUEST,
                            message,
                        )
                    }
                    Err(ended) => ended,
                };
            }
            Method::DELETE if session_id.is_some() => {
                return match self.sessions.end(session_id.as_deref().unwrap_or_default()) {
                    true => StatusCode::NO_CONTENT.into_response(),
                    false => self.ended(),
                };
            }
            _ => {
                return (
                    StatusCode::METHOD_NOT_ALLOWED,
                    [(header::ALLOW, "GET, POST, DELETE")],
                )
                    .into_response();
            }
        }
        let message: Value = match serde_json::from_slice(&body) {
            Ok(message) => message,
            Err(err) => {
                let message = format!("parse error: {err}");
                return rpc_error(StatusCode::BAD_REQUEST, Value::Null, PARSE_ERROR, message);
            }
        };
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            // A batch, or a response: the server asks the client nothing, so
            // there is nothing for a response to answer.
            let message = "a request is one JSON-RPC request or notification";
            return rpc_error(
                StatusCode::BAD_REQUEST,
                Value::Null,
                INVALID_REQUEST,
                message,
            );
        };
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        let Some(id) = message.get("id").cloned().filter(|id| !id.is_null()) else {
            // A notification — `initialized`, or a cancellation, which on
            // this transport is the client closing the response instead.
            // There is nothing to do and nothing to answer.
            return StatusCode::ACCEPTED.into_response();
        };
        let (era, client) = match era(headers, method, &params) {
            Ok(era) => era,
            Err((status, code, message, data)) => {
                return rpc_error_with(status, id, code, message, data);
            }
        };
        // A client of the current revision has no session, and is not asked
        // about one it says it has (an earlier revision's, in a client that
        // speaks both).
        let session = match era {
            Era::Modern => None,
            Era::Legacy => match self.session(session_id.as_deref()) {
                Ok(session) => session,
                Err(ended) => return ended,
            },
        };
        // A client of an earlier revision names itself once, in `initialize`,
        // and its session remembers.
        let client = client.or_else(|| match method {
            "initialize" => params.get("clientInfo").and_then(ClientInfo::of),
            _ => session.as_ref().and_then(|session| session.client.clone()),
        });
        // An earlier revision's `initialize` begins the session its client
        // sends after, which its usage is reported in from the start.
        let initialize = (method, era) == ("initialize", Era::Legacy);
        let begun = initialize.then(|| self.sessions.begin(client.clone()));
        let protocol_version = match era {
            Era::Modern => Some(MODERN.to_string()),
            Era::Legacy if initialize => Some(negotiated(&params).to_string()),
            Era::Legacy => headers
                .get("mcp-protocol-version")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string),
        };
        let transport_session = match (&begun, &session) {
            (Some(begun), _) => Some(begun.as_str()),
            (None, Some(_)) => session_id.as_deref(),
            (None, None) => None,
        };
        let server_name = match migration {
            Some(_) => migrate::tools::SERVER_NAME,
            None => SERVER_NAME,
        };
        let caller = crate::telemetry::enabled()
            .then(|| {
                self.analytics.caller(
                    headers,
                    server_name,
                    client.as_ref(),
                    protocol_version.as_deref(),
                    transport_session,
                )
            })
            .flatten();
        let tools = Tools {
            api: self.api.clone(),
            daemon: self.daemon.clone(),
            apps: self.apps.clone(),
            clients: self.clients.clone(),
            client: crate::daemon::workspace::call::mcp_client(
                client.as_ref().map(|client| client.name.as_str()),
            ),
            client_info: client,
            session,
            checkout: None,
            migration,
            caller,
        };
        let Some(session) = begun else {
            return tools.answer(id, method, params, era).await;
        };
        if let Some(caller) = &tools.caller {
            caller.initialized();
        }
        let mut response = tools.answer(id, method, params, era).await;
        if let Ok(session) = HeaderValue::from_str(&session) {
            response.headers_mut().insert(sessions::HEADER, session);
        }
        response
    }

    /// The session `id` names, if it names one; the answer to give, if it
    /// names one that has ended.
    fn session(&self, id: Option<&str>) -> Result<Option<Arc<Session>>, Response> {
        match id {
            None => Ok(None),
            Some(id) => self.sessions.get(id).map(Some).ok_or_else(|| self.ended()),
        }
    }

    /// The answer to a request in a session that has ended: an earlier
    /// revision's client answers a 404 by initializing again.
    fn ended(&self) -> Response {
        let message = "the session has ended, or the daemon has restarted since it began: \
                       initialize again";
        rpc_error(StatusCode::NOT_FOUND, Value::Null, INVALID_REQUEST, message)
    }
}

/// Whether a request asks for an event stream.
fn accepts_events(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|accept| accept.to_str().ok())
        .is_some_and(|accept| accept.contains("text/event-stream"))
}

/// What is wrong with a request before it is looked at: the HTTP status, the
/// JSON-RPC error, and the error's data.
type Refusal = (StatusCode, i64, String, Option<Value>);

/// Works out which revision a request is of, and checks what that revision
/// requires of it. Returns the era and the client, as it names itself, if
/// the request says.
///
/// A request of the current revision says so in its `_meta`, and mirrors the
/// version, the method and the tool's name in headers that have to agree with
/// the body. Anything else is an earlier revision's: `initialize`, or what
/// follows it, with at most a version header.
fn era(
    headers: &HeaderMap,
    method: &str,
    params: &Value,
) -> Result<(Era, Option<ClientInfo>), Refusal> {
    let header = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    let mismatch = |message: String| Err((StatusCode::BAD_REQUEST, HEADER_MISMATCH, message, None));
    let meta = params.get("_meta");
    let field =
        |key: &str| meta.and_then(|meta| meta.get(format!("io.modelcontextprotocol/{key}")));
    let declared = field("protocolVersion").and_then(Value::as_str);
    let version_header = header("mcp-protocol-version");

    let modern =
        declared.is_some() || version_header == Some(MODERN) || method == "server/discover";
    if !modern {
        return match version_header {
            // 2025-03-26 sent no version header.
            None => Ok((Era::Legacy, None)),
            Some(version) if LEGACY.contains(&version) => Ok((Era::Legacy, None)),
            Some(version) => Err((
                StatusCode::BAD_REQUEST,
                INVALID_REQUEST,
                format!(
                    "unsupported protocol version {version:?}: this server speaks {MODERN}, and \
                     {} after `initialize`",
                    LEGACY.join(", ")
                ),
                None,
            )),
        };
    }

    let Some(declared) = declared else {
        let message = "the request's `_meta` does not say its protocol version \
                       (io.modelcontextprotocol/protocolVersion)";
        return Err((
            StatusCode::BAD_REQUEST,
            INVALID_PARAMS,
            message.to_string(),
            None,
        ));
    };
    match version_header {
        None => return mismatch("the MCP-Protocol-Version header is missing".to_string()),
        Some(version) if version != declared => {
            return mismatch(format!(
                "the MCP-Protocol-Version header says {version:?}, and the request's `_meta` \
                 says {declared:?}"
            ));
        }
        Some(_) => {}
    }
    if declared != MODERN {
        let data = json!({ "supported": [MODERN], "requested": declared });
        let message = "Unsupported protocol version".to_string();
        return Err((
            StatusCode::BAD_REQUEST,
            UNSUPPORTED_VERSION,
            message,
            Some(data),
        ));
    }
    match header("mcp-method") {
        Some(named) if named == method => {}
        Some(named) => {
            return mismatch(format!(
                "the Mcp-Method header says {named:?}, and the request is {method:?}"
            ));
        }
        None => return mismatch("the Mcp-Method header is missing".to_string()),
    }
    let named = match method {
        "tools/call" | "prompts/get" => params.get("name").and_then(Value::as_str),
        "resources/read" => params.get("uri").and_then(Value::as_str),
        _ => None,
    };
    if let Some(named) = named {
        match header("mcp-name").map(header_value) {
            Some(Some(header)) if header == named => {}
            Some(_) => {
                return mismatch(format!(
                    "the Mcp-Name header does not say {named:?}, which the request does"
                ));
            }
            None => return mismatch("the Mcp-Name header is missing".to_string()),
        }
    }
    if !field("clientCapabilities").is_some_and(Value::is_object) {
        let message = "the request's `_meta` does not say the client's capabilities \
                       (io.modelcontextprotocol/clientCapabilities)";
        return Err((
            StatusCode::BAD_REQUEST,
            INVALID_PARAMS,
            message.to_string(),
            None,
        ));
    }
    Ok((Era::Modern, field("clientInfo").and_then(ClientInfo::of)))
}

/// A header value as the request meant it: one that is not plain ASCII comes
/// base64-encoded between `=?base64?` and `?=`. `None` for one that says it is
/// encoded and is not.
fn header_value(value: &str) -> Option<String> {
    use base64::Engine as _;
    match value
        .strip_prefix("=?base64?")
        .and_then(|rest| rest.strip_suffix("?="))
    {
        Some(encoded) => {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .ok()?;
            String::from_utf8(bytes).ok()
        }
        None => Some(value.to_string()),
    }
}

/// The answer to asking for the resource `uri`, when there is none.
fn no_resource(era: Era, id: Value, uri: &str) -> Response {
    let code = match era {
        Era::Modern => INVALID_PARAMS,
        Era::Legacy => RESOURCE_NOT_FOUND,
    };
    rpc_error(StatusCode::OK, id, code, format!("no resource {uri:?}"))
}

/// A JSON-RPC error, as the response to a request.
fn rpc_error(status: StatusCode, id: Value, code: i64, message: impl Into<String>) -> Response {
    rpc_error_with(status, id, code, message.into(), None)
}

fn rpc_error_with(
    status: StatusCode,
    id: Value,
    code: i64,
    message: String,
    data: Option<Value>,
) -> Response {
    let mut error = json!({ "code": code, "message": message });
    if let Some(data) = data {
        error["data"] = data;
    }
    // A response to a request that could not be read has no id to give.
    let mut response = json!({ "jsonrpc": "2.0", "error": error });
    if !id.is_null() {
        response["id"] = id;
    }
    json_response(status, &response)
}

fn json_response(status: StatusCode, message: &Value) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        message.to_string(),
    )
        .into_response()
}

/// What the server offers: its tools; the workspaces, and the views some
/// tools are shown with, as resources; and the extension those views are (see
/// [`apps`]).
fn capabilities() -> Value {
    json!({
        "tools": { "listChanged": false },
        // Subscribing is to a workspace, to hear when it changes (see
        // `notify`); a view does not change. The list is not told of: it is
        // kept briefly (`RESOURCES_TTL`).
        "resources": { "subscribe": true, "listChanged": false },
        "extensions": { apps::EXTENSION: {} },
    })
}

/// The server, as it names itself.
pub(crate) fn server_info() -> Value {
    json!({ "name": SERVER_NAME, "version": crate::version::VERSION.as_str() })
}

/// The revision an earlier revision's `initialize` with `params` is answered
/// as: the one it asks for, if the server speaks it, and the newest otherwise.
fn negotiated(params: &Value) -> &'static str {
    let asked = params.get("protocolVersion").and_then(Value::as_str);
    LEGACY
        .iter()
        .copied()
        .find(|version| Some(*version) == asked)
        .unwrap_or(LEGACY[0])
}

/// What a request of `era` is answered with when it went well: `result`, with
/// what the current revision has every result carry.
fn complete(era: Era, mut result: Value) -> Value {
    if era == Era::Modern {
        result["resultType"] = json!("complete");
        result["_meta"] = json!({ "io.modelcontextprotocol/serverInfo": server_info() });
    }
    result
}

/// `complete`, for a result a client may keep for a while: the current
/// revision has it say for how long, and that it is the same for everyone.
fn cacheable(era: Era, result: Value) -> Value {
    kept(era, result, LIST_TTL, "public")
}

/// `complete`, for a result the current revision has say how long it may be
/// kept (`ttl`), and by whom (`scope`: "public", the same for everyone, or
/// "private").
fn kept(era: Era, result: Value, ttl: Duration, scope: &str) -> Value {
    let mut result = complete(era, result);
    if era == Era::Modern {
        result["ttlMs"] = json!(ttl.as_millis() as u64);
        result["cacheScope"] = json!(scope);
    }
    result
}

impl Tools {
    /// Answers one request.
    async fn answer(self, id: Value, method: &str, params: Value, era: Era) -> Response {
        let result = match (method, era) {
            ("initialize", Era::Legacy) => {
                json!({
                    "protocolVersion": negotiated(&params),
                    "capabilities": capabilities(),
                    "serverInfo": self.server_info(),
                    "instructions": self.instructions(),
                })
            }
            ("server/discover", _) => cacheable(
                era,
                json!({
                    "supportedVersions": [MODERN],
                    "capabilities": capabilities(),
                    "instructions": self.instructions(),
                }),
            ),
            ("ping", _) => complete(era, json!({})),
            ("tools/list", _) => {
                let tools = analytics::advertise(self.tool_list(), crate::telemetry::enabled());
                cacheable(era, json!({ "tools": tools }))
            }
            // The migration's endpoint has tools only.
            ("resources/list", _) if self.migration.is_some() => {
                complete(era, json!({ "resources": [] }))
            }
            ("resources/templates/list", _) if self.migration.is_some() => {
                complete(era, json!({ "resourceTemplates": [] }))
            }
            // The workspaces of the apps on this machine (see `notify`), and
            // the views of the tools that have one (see `apps`).
            ("resources/list", _) => {
                let mut resources: Vec<Value> =
                    self.checkouts().iter().map(notify::resource).collect();
                resources.extend(apps::resources());
                kept(
                    era,
                    json!({ "resources": resources }),
                    RESOURCES_TTL,
                    "private",
                )
            }
            ("resources/templates/list", _) => {
                cacheable(era, json!({ "resourceTemplates": [notify::template()] }))
            }
            ("resources/read", _) => {
                let uri = params
                    .get("uri")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if let Some(read) = apps::read(uri) {
                    cacheable(era, read)
                } else if let Some(checkout) = self.checkout_named(uri) {
                    self.used(&checkout);
                    let identity = identify(self.apps.as_deref(), Path::new(&checkout.root));
                    let content = notify::content(&self.api, &identity).await;
                    // It changes as the workspace does: a subscription says when.
                    kept(era, notify::read(uri, &content), Duration::ZERO, "private")
                } else {
                    return no_resource(era, id, uri);
                }
            }
            ("subscriptions/listen", Era::Modern) => {
                let asked = params
                    .pointer("/notifications/resourceSubscriptions")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                let mut honoured: Vec<(String, Identity)> = Vec::new();
                for uri in asked.iter().filter_map(Value::as_str) {
                    if honoured.iter().any(|(known, _)| known == uri) {
                        continue;
                    }
                    if let Some(checkout) = self.checkout_named(uri) {
                        self.used(&checkout);
                        let root = Path::new(&checkout.root);
                        honoured.push((uri.to_string(), identify(self.apps.as_deref(), root)));
                    }
                }
                return notify::listen(id, honoured, self.api.clone()).await;
            }
            // An earlier revision's subscribing, in its session: it hears on
            // the GET stream it opens in it (see `notify`).
            ("resources/subscribe", Era::Legacy) => {
                let uri = params
                    .get("uri")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let Some(session) = &self.session else {
                    let message = "subscribing is done in a session: send the Mcp-Session-Id \
                                   that `initialize` was answered with";
                    return rpc_error(StatusCode::OK, id, INVALID_REQUEST, message);
                };
                let Some(checkout) = self.checkout_named(uri) else {
                    return no_resource(era, id, uri);
                };
                self.used(&checkout);
                session.subscribe(uri.to_string(), PathBuf::from(checkout.root));
                complete(era, json!({}))
            }
            ("resources/unsubscribe", Era::Legacy) => {
                if let (Some(session), Some(uri)) =
                    (&self.session, params.get("uri").and_then(Value::as_str))
                {
                    session.unsubscribe(uri);
                }
                complete(era, json!({}))
            }
            ("prompts/list", _) => cacheable(era, json!({ "prompts": [] })),
            ("tools/call", _) => return self.call_tool(id, params, era),
            (other, _) => {
                // The current revision has an unknown method be a 404; an
                // earlier one answered it like any other error.
                let status = match era {
                    Era::Modern => StatusCode::NOT_FOUND,
                    Era::Legacy => StatusCode::OK,
                };
                let message = format!("method not found: {other}");
                return rpc_error(status, id, METHOD_NOT_FOUND, message);
            }
        };
        json_response(
            StatusCode::OK,
            &json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        )
    }

    /// Calls a tool, answering with a stream that carries the result when
    /// there is one: a tool may take minutes (`test`, `logs`), and the stream
    /// is what says, meanwhile, that the answer is still coming.
    fn call_tool(self, id: Value, params: Value, era: Era) -> Response {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let Some(tool) = self
            .tool_list()
            .into_iter()
            .find(|t| t["name"] == name.as_str())
        else {
            if let Some(caller) = &self.caller {
                caller.unknown_tool(&name, &params);
            }
            let message = format!("unknown tool {name:?}");
            return rpc_error(StatusCode::OK, id, INVALID_PARAMS, message);
        };
        let requested = Instant::now();
        let mut args = match params.get("arguments") {
            Some(Value::Object(args)) => args.clone(),
            _ => Map::new(),
        };
        // What the agent said for the usage reported, which is not the tool's.
        let supplied = analytics::take(&tool, &mut args);
        let call = self
            .caller
            .as_ref()
            .map(|caller| caller.call(&tool, &params, supplied));
        if let Some((runner, session)) = self.migration.clone() {
            return streamed(id, async move {
                let answer = migrate::tools::call(&runner, &session, &name, &args).await;
                let (text, failed) = match answer {
                    Ok(text) => (text, false),
                    Err(text) => (text, true),
                };
                let mut result =
                    json!({ "content": [{ "type": "text", "text": text }], "isError": failed });
                if let Some(call) = call {
                    call.finish(&mut result, requested.elapsed(), failed);
                }
                complete(era, result)
            });
        }
        let mut tools = self;
        streamed(id, async move {
            // A tool that fails is an answer the agent can read and act on,
            // not a protocol error; so is an app that is not one.
            let found = match text(&args, "app") {
                Some(_) if matches!(name.as_str(), "app_init" | "app_new") => Ok(None),
                Some(app) => tools.checkout_at(&app).map(Some),
                None => Ok(None),
            };
            let started = SystemTime::now();
            let (mut answer, data) = match found {
                Ok(checkout) => {
                    if let Some(checkout) = &checkout {
                        tools.used(checkout);
                    }
                    tools.checkout = checkout;
                    tools.tool_with_data(&name, &args).await
                }
                Err(err) => (Err(err), None),
            };
            // What live reload failed to build, after a tool about the app.
            // Not in a structured answer, whose text is its JSON: it waits
            // for the next tool's.
            if tools.checkout.is_some() && data.is_none() {
                let footer = tools.live_reload_after().await;
                match &mut answer {
                    Ok(text) | Err(text) => text.push_str(&footer),
                }
            }
            tools.called(&name, &args, started, answer.is_err());
            let (text, failed) = match answer {
                Ok(text) => (text, false),
                Err(text) => (text, true),
            };
            let mut content = vec![json!({ "type": "text", "text": text })];
            // The migrations the running app's databases have not applied,
            // after a tool that acts on the app as it runs: a block of its
            // own, so that it reads apart from the tool's answer and leaves
            // a structured answer's text the JSON it is.
            if let Some(warning) = tools.pending_migrations_warning(&name) {
                content.push(json!({ "type": "text", "text": warning }));
            }
            let mut result = json!({ "content": content, "isError": failed });
            // The tool's structured result, or what its view shows (see
            // `apps`).
            if let Some(data) = data {
                result["structuredContent"] = data;
            }
            if let Some(call) = call {
                call.finish(&mut result, requested.elapsed(), failed);
            }
            complete(era, result)
        })
    }

    /// The tools this endpoint has: the app's, or the migration's. The bug
    /// report tools are left out while bug reports are turned off for this
    /// machine's user (`bug-reports.enabled`), which also refuses calls to
    /// them, as to any tool not listed.
    fn tool_list(&self) -> Vec<Value> {
        match self.migration {
            Some(_) => migrate::tools::tools(),
            None => with_bug_reports(tools(), crate::daemon::bug_reports::enabled(None)),
        }
    }

    fn instructions(&self) -> String {
        match self.migration {
            Some(_) => migrate::tools::INSTRUCTIONS.to_string(),
            None => instructions_with_bug_reports(crate::daemon::bug_reports::enabled(None)),
        }
    }

    fn server_info(&self) -> Value {
        match self.migration {
            Some(_) => json!({
                "name": migrate::tools::SERVER_NAME,
                "version": crate::version::VERSION.as_str(),
            }),
            None => server_info(),
        }
    }

    /// The root of the checkout the tool called is about, or what to give it
    /// to be about one.
    fn app_root(&self) -> Result<String, String> {
        match &self.checkout {
            Some(checkout) => Ok(checkout.root.clone()),
            None => Err(format!("`app` is required. {APP_ARGUMENT}")),
        }
    }

    /// The checkout the `app` argument `app` is in.
    fn checkout_at(&self, app: &str) -> Result<Checkout, String> {
        let path = Path::new(app);
        if !path.is_absolute() {
            return Err(format!(
                "`app` is {app:?}, which is not an absolute path. {APP_ARGUMENT}"
            ));
        }
        let (root, _) = encore_lib::paths::find_app_root(path).map_err(|err| match err {
            encore_lib::paths::RootError::NoEncoreApp { .. } => format!(
                "there is no Encore app at {app}: neither it nor a directory above it has an \
                 encore.app.json file"
            ),
            err @ encore_lib::paths::RootError::LegacyManifest { .. } => {
                use crate::report::Hint;
                match err.hint() {
                    Some(hint) => format!("{err}. {hint}"),
                    None => err.to_string(),
                }
            }
            err => err.to_string(),
        })?;
        Ok(Checkout::of(&identify(self.apps.as_deref(), &root)))
    }

    /// The checkout the workspace URI `uri` names, if it names one this
    /// machine has.
    fn checkout_named(&self, uri: &str) -> Option<Checkout> {
        let (app_id, workspace) = notify::parse(uri)?;
        let found = self.apps.as_ref()?.find(&app_id, &workspace).ok()??;
        Some(Checkout::found(found))
    }

    /// Every checkout of every app the daemon knows.
    fn checkouts(&self) -> Vec<WorkspaceEntry> {
        let Some(apps) = &self.apps else {
            return Vec::new();
        };
        match apps.list() {
            Ok(listed) => listed.into_iter().flat_map(|app| app.workspaces).collect(),
            Err(err) => {
                tracing::warn!("list the apps for MCP: {err}");
                Vec::new()
            }
        }
    }

    /// Notes that the client used `checkout`, for the developer to see.
    fn used(&self, checkout: &Checkout) {
        if let (Some(client), Some(clients)) = (&self.client_info, &self.clients)
            && let Err(err) = clients.seen(client, &checkout.app_key, &checkout.workspace)
        {
            tracing::warn!("record the MCP client {:?}: {err}", client.name);
        }
    }

    /// Notes that the tool `name` was called about the checkout, with
    /// `args`, from `started` until now, for the developer to see. A tool
    /// called about no checkout is not noted.
    fn called(&self, name: &str, args: &Map<String, Value>, started: SystemTime, failed: bool) {
        let (Some(checkout), Some(clients)) = (&self.checkout, &self.clients) else {
            return;
        };
        let call = ToolCall {
            tool: name.to_string(),
            arguments: Value::Object(args.clone()),
            started_ms: started
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or_default(),
            duration_ms: started
                .elapsed()
                .map(|d| d.as_millis() as u64)
                .unwrap_or_default(),
            failed,
            platform: false,
        };
        let client = self.client_info.as_ref();
        if let Err(err) = clients.called(client, &checkout.app_key, &checkout.workspace, &call) {
            tracing::warn!("record the MCP tool call {name:?}: {err}");
        }
    }

    /// Calls a tool, with its structured result when it has one: the object
    /// its `outputSchema` describes, which its text is too; or what its view
    /// shows, with the app, for the view to call tools about.
    async fn tool_with_data(
        &self,
        name: &str,
        args: &Map<String, Value>,
    ) -> (Result<String, String>, Option<Value>) {
        if let Some(answer) = self.structured(name, args).await {
            return match answer {
                Ok(object) => (Ok(object.to_string()), Some(object)),
                Err(err) => (Err(err), None),
            };
        }
        let (answer, mut data) = match name {
            "secrets_list" => self.secrets_list_with_data().await,
            "config_ask" => self.config_ask(args).await,
            "env_ask" => self.env_ask(args).await,
            _ => (self.tool(name, args).await, None),
        };
        if let (Some(data), Some(checkout)) = (&mut data, &self.checkout) {
            data["app"] = json!(checkout.root);
        }
        (answer, data)
    }

    /// Calls a tool that answers with a JSON object, one its `outputSchema`
    /// describes; `None` for the others.
    async fn structured(
        &self,
        name: &str,
        args: &Map<String, Value>,
    ) -> Option<Result<Value, String>> {
        Some(match name {
            "logs" => self.logs(args).await,
            "traces_list" => self.traces_list(args).await,
            "traces_get" => self.traces_get(args).await,
            "metrics_list" => self.metrics_list(args).await,
            "metrics_get" => self.metrics_get(args).await,
            "attributes_list" => self.attributes_list(args).await,
            "attributes_get" => self.attributes_get(args).await,
            "validate" => self.validate(args).await,
            "validation_get" => self.validation_get(args).await,
            "validation_recording" => self.validation_recording(args).await,
            _ => return None,
        })
    }

    async fn tool(&self, name: &str, args: &Map<String, Value>) -> Result<String, String> {
        match name {
            "build_check" => self.build_check(args).await,
            "deploy_check" => self.deploy_check(args).await,
            "build_release" | "build_infra_config" => self.release(name, args).await,
            "docs_get" | "docs_search" | "components_list" | "components_install" => {
                self.developer_tool(name, args).await
            }
            "gen_clients" => {
                use tokio_stream::StreamExt;
                let mut stream = self
                    .api
                    .generate_clients(encore_daemon_api::GenClientsRequest {
                        workspace: super::api::workspace_at(Path::new(&self.app_root()?)),
                        services: text(args, "services").unwrap_or_default(),
                        ..Default::default()
                    })
                    .map_err(said)?;
                let mut output = String::new();
                while let Some(message) = stream.next().await {
                    match message.map_err(|err| err.to_string())?.msg {
                        Some(pb::command_message::Msg::Output(out)) => {
                            output.push_str(&String::from_utf8_lossy(&out.stdout));
                            output.push_str(&String::from_utf8_lossy(&out.stderr));
                            if output.len() > MAX_TEXT {
                                output = clip_tail(&output, MAX_TEXT);
                            }
                        }
                        Some(pb::command_message::Msg::Exit(exit)) if exit.code == 0 => {
                            return Ok(output);
                        }
                        Some(pb::command_message::Msg::Exit(exit)) => {
                            return Err(format!("generation exited {}: {output}", exit.code));
                        }
                        None => {}
                    }
                }
                Err("generation ended without an exit status".into())
            }
            "gen_openapi" => {
                use tokio_stream::StreamExt;
                let yaml = match text(args, "format").as_deref() {
                    None | Some("json") => false,
                    Some("yaml") => true,
                    Some(other) => return Err(format!("unknown format {other:?}: json or yaml")),
                };
                let mut stream = self
                    .api
                    .generate_openapi(encore_daemon_api::GenOpenApiRequest {
                        workspace: super::api::workspace_at(Path::new(&self.app_root()?)),
                        services: text(args, "services").unwrap_or_default(),
                        gateway: text(args, "gateway").unwrap_or_default(),
                        yaml,
                        ..Default::default()
                    })
                    .map_err(said)?;
                let (mut document, mut notes) = (Vec::new(), String::new());
                while let Some(message) = stream.next().await {
                    match message.map_err(|err| err.to_string())?.msg {
                        Some(pb::command_message::Msg::Output(out)) => {
                            document.extend_from_slice(&out.stdout);
                            notes.push_str(&String::from_utf8_lossy(&out.stderr));
                        }
                        Some(pb::command_message::Msg::Exit(exit)) if exit.code == 0 => {
                            return Ok(openapi_answer(&String::from_utf8_lossy(&document), &notes));
                        }
                        Some(pb::command_message::Msg::Exit(_)) => {
                            return Err(clip(notes.trim_end(), MAX_TEXT));
                        }
                        None => {}
                    }
                }
                Err("the document ended without an exit status".into())
            }
            "app_link" => {
                let root = self.app_root()?;
                let id = text(args, "app_id")
                    .filter(|s| !s.is_empty())
                    .ok_or("provide the existing Cloud app's slug or ID")?;
                let binding = tokio::task::spawn_blocking(move || {
                    crate::platform::link::attach_checkout(Path::new(&root), &id)
                })
                .await
                .map_err(|err| err.to_string())?
                .map_err(|err| format!("{err:#}"))?;
                Ok(binding.to_string())
            }
            "worktree_resolve" => {
                let reference = text(args, "reference").ok_or("provide a worktree reference")?;
                let checkout = self
                    .checkout
                    .as_ref()
                    .ok_or("provide the local app directory")?;
                let root = self.api.root_of(&reference).map_err(said)?;
                let identity = identify(self.apps.as_deref(), &root);
                if checkout.app_key != identity.key {
                    return Err("reference belongs to another app".into());
                }
                Ok(format!(
                    "{} · namespace {} · {}",
                    identity.app_ref(),
                    identity.namespace,
                    root.display()
                ))
            }
            "app_init" | "app_new" => {
                let dir = text(args, "app").ok_or("provide an absolute directory in `app`")?;
                if !Path::new(&dir).is_absolute() {
                    return Err("`app` must be an absolute directory".into());
                }
                let new_name = if name == "app_new" {
                    Some(text(args, "name").ok_or("provide the new app's directory name")?)
                } else {
                    None
                };
                let outcome = tokio::task::spawn_blocking(move || {
                    crate::app::bootstrap_local(Path::new(&dir), new_name)
                })
                .await
                .map_err(|err| err.to_string())?
                .map_err(|err| format!("{err:#}"))?;
                let mut report = outcome.report;
                for warning in outcome.warnings {
                    report.push_str(&format!("\nwarning: {warning}"));
                }
                Ok(report)
            }
            "status" => self.status().await,
            "call" => self.call(args).await,
            "rebuild" => self.rebuild(args).await,
            "test" => self.test(args).await,
            "job" => self.job(args).await,
            "metadata" => self.metadata(args).await,
            "propagation" => self.propagation(args).await,
            "sessions_list" => self.sessions().await,
            "sessions_stop" => self.stop_session(args).await,
            "sessions_open" => self.open_session(args).await,
            "services_stop" => self.services_stop(args).await,
            "postgres_query" => self.postgres_sql(args, true).await,
            "postgres_execute" => self.postgres_sql(args, false).await,
            "postgres_migrations" => self.postgres_migrations(args).await,
            "postgres_migrate" => self.postgres_migrate(args).await,
            "postgres_reset" => self.postgres_reset(args).await,
            "clickhouse_query" => self.clickhouse_sql(args, true).await,
            "clickhouse_execute" => self.clickhouse_sql(args, false).await,
            "clickhouse_tables" => self.clickhouse_tables(args).await,
            "clickhouse_migrations" => self.clickhouse_migrations(args).await,
            "clickhouse_migrate" => self.clickhouse_migrate(args).await,
            "clickhouse_reset" => self.clickhouse_reset(args).await,
            "clickhouse_queries" => self.clickhouse_queries(args).await,
            "objects_buckets" => self.objects_buckets().await,
            "objects_list" => self.objects_list(args).await,
            "objects_search" => self.objects_search(args).await,
            "objects_read" => self.objects_read(args).await,
            "objects_write" => self.objects_write(args).await,
            "objects_delete" => self.objects_delete(args).await,
            "redis_keys" => self.redis_keys(args).await,
            "redis_get" => self.redis_get(args).await,
            "redis_delete" => self.redis_delete(args).await,
            "pubsub_publish" => self.pubsub_publish(args).await,
            "pubsub_queues" => self.pubsub_queues(args).await,
            "pubsub_history" => self.pubsub_history(args).await,
            "pubsub_message" => self.pubsub_message(args).await,
            "pubsub_pause" => self.pubsub_pause(args, true).await,
            "pubsub_resume" => self.pubsub_pause(args, false).await,
            "pubsub_discard" => self.pubsub_discard(args).await,
            "pubsub_release" => self.pubsub_release(args).await,
            "cron_trigger" => self.cron_trigger(args).await,
            "cron_list" => self.cron_list().await,
            "cron_set" => self.cron_set(args).await,
            "secrets_list" => self.secrets_list().await,
            "secrets_set" => self.secrets_set(args).await,
            "config_list" => self.config_list().await,
            "config_show" => self.config_show(args).await,
            "config_schema" => self.config_schema(args).await,
            "config_set" => self.config_set(args).await,
            "config_validate" => self.config_validate(args).await,
            "env_set" => self.env_set(args).await,
            "policy_check" => self.policy_check().await,
            "policy_list" => self.policy_list().await,
            "policy_eval" => self.policy_eval(args).await,
            "cors_check" => self.cors_check(args).await,
            "namespace_list" => self.namespace_list().await,
            "namespace_fork" => self.namespace_fork(args).await,
            "namespace_delete" => self.namespace_delete(args).await,
            "namespace_empty" => self.namespace_empty(args).await,
            "services_list" => self.services_list().await,
            "service_templates" => self.service_templates(args).await,
            "service_create" => self.service_create(args).await,
            "bug_report" => self.bug_report(args).await,
            "bug_reports" => self.bug_reports_list().await,
            other => Err(format!("unknown tool {other:?}")),
        }
    }

    /// After a tool about the app: its session, if it has one open,
    /// live-reloads unless asked not to (ADR 0012), as the app's
    /// `run.watch` says; and what live reload could not build since the
    /// agent was last told is told now, as a warning for the end of the
    /// tool's answer.
    async fn live_reload_after(&self) -> String {
        let Ok(root) = self.app_root() else {
            return String::new();
        };
        let root = Path::new(&root);
        let Some(workspace) = self.daemon.workspaces.get(root) else {
            return String::new();
        };
        if workspace.is_closed() {
            return String::new();
        }
        workspace.default_live_reload(run_watch(root)).await;
        live_reload_warning(&workspace)
    }

    /// Opens the endpoint's app, or says why it can't be.
    async fn open(&self) -> Result<Arc<workspace::Workspace>, String> {
        let app_root = PathBuf::from(self.app_root()?);
        let (workspace, _) = self
            .daemon
            .workspaces
            .open(&app_root)
            .await
            .map_err(|status| status.message().to_string())?;
        Ok(workspace)
    }

    /// The app's workspace, opened if it is not, for what takes the app being
    /// served: refused with the errors while its source does not parse,
    /// which nothing is served before.
    async fn serving(&self) -> Result<Arc<workspace::Workspace>, String> {
        let workspace = self.open().await?;
        match workspace.unserved().await {
            Some(why) => Err(why),
            None => Ok(workspace),
        }
    }

    // ---- status -----------------------------------------------------------

    async fn status(&self) -> Result<String, String> {
        // A read: the checkout's session if it has one open, else what its
        // parse found. Nothing is opened to answer (workspace ADR 0010).
        let app_root = PathBuf::from(self.app_root()?);
        let workspace = self.daemon.workspaces.get(&app_root);
        let state = match &workspace {
            Some(workspace) => {
                // What is running may be older than the source: knowing
                // which takes knowing what the source is.
                workspace.sync().await;
                workspace.state()
            }
            None => self.daemon.workspaces.closed_state(&app_root, true).await,
        };
        let mut status = status_json(&state);
        // Bug reports filed from this machine that were fixed or closed since
        // an agent was last told.
        if let Some(news) = self.bug_report_news() {
            status["bug_reports"] = news;
        }
        // Which workspace it is: a resource to read, and to subscribe to.
        if let Some(checkout) = &self.checkout {
            status["workspace"] = json!(checkout.workspace);
            status["resource"] = json!(checkout.uri());
        }
        // What is downloading, which a database starting or a service
        // building waits for: why a call can be slow the first time.
        let downloading = downloads_json(&crate::components::Installer::global().downloads());
        if !downloading.is_empty() {
            status["downloading"] = json!(downloading);
        }
        match &workspace {
            Some(workspace) if state.open => {
                status["session"] = json!(workspace.session);
                status["live_reload"] = json!(workspace.live_reload().await);
            }
            // An app that does not start says why in what its session
            // reported.
            Some(workspace) => status["error"] = json!(run_errors(workspace).await),
            None => {
                status["session"] = Value::Null;
                status["note"] = json!(
                    "no session is open, so nothing is served: `sessions_open` opens one, as \
                     `encore run` does, and so does `call`, which starts what the request \
                     reaches"
                );
            }
        }
        Ok(pretty(&status))
    }

    // ---- sessions ---------------------------------------------------------

    /// Opens the app's session if it has none, as `encore run` does without
    /// attaching, and says where it serves the app: its app port is chosen
    /// as it opens, from `port`/`listen` if given (workspace ADR 0009).
    /// `replace` ends an open session first, as `encore run new` does.
    async fn open_session(&self, args: &Map<String, Value>) -> Result<String, String> {
        let app_root = self.app_root()?;
        let params = workspace::ClientParams::resolve(&pb::RunRequest {
            app_root: app_root.clone(),
            listen: text(args, "listen").into_iter().collect(),
            port: number(args, "port")
                .map(|port| port.to_string())
                .into_iter()
                .collect(),
            // Left out: the app's `run.watch` setting, on unless it says not.
            watch: flag(args, "live_reload"),
            ..Default::default()
        })
        .map_err(|status| status.message().to_string())?;
        let choice = match flag(args, "replace").unwrap_or(false) {
            true => workspace::Choice::New,
            false => workspace::Choice::Any,
        };
        let (workspace, opened) = self
            .daemon
            .workspaces
            .attach_session(Path::new(&app_root), &params.ports, choice)
            .await
            .map_err(|status| status.message().to_string())?;
        // Whether a change that leaves something stale rebuilds it, as
        // `encore run` has it: kept by the session, between tool calls.
        let live = match flag(args, "live_reload") {
            Some(on) => workspace.set_live_reload(on).await,
            None => workspace.default_live_reload(params.watch).await,
        };
        // A named service may have been added or edited immediately before this call.
        if args.contains_key("services") || args.contains_key("frontends") {
            workspace.sync().await;
        }
        // Open all the same while its source does not parse: it serves once
        // an edit fixes it, which is what the agent is told.
        if let Some(why) = workspace.unserved().await {
            return Err(format!(
                "opened session {}, which serves the app once its source parses: {why}",
                workspace.session
            ));
        }
        let mut said = match opened {
            true => format!("opened session {}", workspace.session),
            false => format!("session {} was already open", workspace.session),
        };
        said.push_str(match live {
            true => "; live reload is on: a change rebuilds what it leaves stale",
            false => "; live reload is off: a change leaves running services stale",
        });
        // What it is to start now, rather than once it is needed.
        let units = self
            .units(&app_root, &workspace, args)
            .await
            .map_err(|err| format!("{said}, and started nothing: {err}"))?;
        if units.is_empty() {
            return Ok(format!("{said}\n\n{}", self.status().await?));
        }
        let (started, all_up) = units::start(&workspace, &units).await;
        let out = format!("{said}\n{started}\n{}", self.status().await?);
        match all_up {
            true => Ok(out),
            false => Err(out),
        }
    }

    /// Every session the daemon has running, whichever app it is of.
    async fn sessions(&self) -> Result<String, String> {
        let mut open = self.daemon.workspaces.sessions();
        open.sort_by_key(|workspace| workspace.started);
        let sessions: Vec<Value> = open.iter().map(|ws| session_json(ws)).collect();
        Ok(pretty(&json!(sessions)))
    }

    /// Ends the session `session` names, or this app's, and what its
    /// checkout runs for its tests: its test session and the app's test
    /// cluster.
    async fn stop_session(&self, args: &Map<String, Value>) -> Result<String, String> {
        let workspaces = &self.daemon.workspaces;
        // A test session named goes with the checkout's tests, below.
        let (app_root, workspace) = match text(args, "session") {
            Some(session) => {
                let workspace = self.find_session(&session)?;
                let app_root = workspace.id.app_root.clone();
                (
                    app_root,
                    (!workspace.id.mode.is_test()).then_some(workspace),
                )
            }
            None => {
                let app_root = self
                    .app_root()
                    .map_err(|_| "say which session to stop: `session`, or `app`")?;
                let workspace = workspaces.get(Path::new(&app_root));
                (PathBuf::from(app_root), workspace)
            }
        };
        let test_session = workspaces.test_session(&app_root);
        let mut said = Vec::new();
        if let Some(workspace) = &workspace {
            let torn_down = workspace.tear_down().await?;
            said.push(format!(
                "stopped session {} ({} · workspace {} · namespace {})",
                workspace.session,
                workspace.id.app_id,
                workspace.id.worktree,
                workspace.id.cluster.namespace
            ));
            said.extend(
                match torn_down {
                    ClusterTornDown::None => None,
                    ClusterTornDown::Stopped => {
                        Some("stopped its Postgres cluster; its databases keep their data")
                    }
                    ClusterTornDown::InUse => Some(
                        "left its Postgres cluster running: something else has a connection to it",
                    ),
                    ClusterTornDown::External => {
                        Some("left its Postgres alone: it is external, not the daemon's to stop")
                    }
                }
                .map(str::to_string),
            );
        }
        let test_cluster = workspaces.tear_down_tests(&app_root).await?;
        if let Some(session) = &test_session {
            said.push(format!("stopped its test session {}", session.session));
        }
        use crate::daemon::test::TestClusterDestroyed as T;
        match test_cluster {
            T::None => {}
            T::Destroyed => said.push(
                "destroyed its test Postgres cluster; the next test run makes its databases again"
                    .to_string(),
            ),
            T::InUse => said
                .push("left its test Postgres cluster running: a test run is using it".to_string()),
        }
        if said.is_empty() {
            return Err("the app has no session to stop: it is not open".to_string());
        }
        Ok(said.join("\n"))
    }

    /// The open workspace whose session `session` names: by its id, or by its
    /// workspace's ref.
    fn find_session(&self, session: &str) -> Result<Arc<workspace::Workspace>, String> {
        if let Some(workspace) = self.daemon.workspaces.session(session) {
            return Ok(workspace);
        }
        let not_found = || format!("no session {session:?}: the `sessions_list` tool lists them");
        let reference = crate::daemon::appref::parse(session).map_err(|_| not_found())?;
        let apps = self.apps.as_ref().ok_or_else(not_found)?;
        let found = apps
            .find(&reference.app_id, &reference.worktree)
            .ok()
            .flatten()
            .ok_or_else(not_found)?;
        self.daemon
            .workspaces
            .get(Path::new(&found.root))
            .ok_or_else(not_found)
    }

    // ---- call -------------------------------------------------------------

    async fn call(&self, args: &Map<String, Value>) -> Result<String, String> {
        let path = text(args, "path").ok_or("`path` is required, e.g. \"/users/42\"")?;
        let service = text(args, "service").unwrap_or_default();
        let gateway = text(args, "gateway").unwrap_or_default();
        match (service.is_empty(), gateway.is_empty()) {
            (true, true) => {
                return Err(
                    "specify either `gateway` or `service` (apps have no default gateway)"
                        .to_string(),
                );
            }
            (false, false) => {
                return Err("specify either `gateway` or `service`, not both".to_string());
            }
            _ => {}
        }
        let mut headers: HashMap<String, String> = match args.get("headers") {
            Some(Value::Object(headers)) => headers
                .iter()
                .map(|(key, value)| (key.clone(), plain(value)))
                .collect(),
            _ => HashMap::new(),
        };
        let body = match args.get("body") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::String(body)) => body.clone().into_bytes(),
            // Anything structured is sent as the JSON it is.
            Some(body) => {
                if !headers
                    .keys()
                    .any(|k| k.eq_ignore_ascii_case("content-type"))
                {
                    headers.insert("content-type".into(), "application/json".into());
                }
                body.to_string().into_bytes()
            }
        };
        let client = self.client.clone();
        let response = workspace::call::call(
            &self.daemon.workspaces,
            pb::CallRequest {
                app_root: self.app_root()?,
                method: text(args, "method").unwrap_or_default(),
                path,
                service,
                gateway,
                headers,
                body,
                rebuild: flag(args, "rebuild").unwrap_or(true),
                // The client's environment is not to be had: see the module
                // docs.
                environ: Vec::new(),
                timeout_seconds: number(args, "timeout_seconds").unwrap_or(0) as u32,
                client,
            },
        )
        .await
        .map_err(|status| status.message().to_string())?;
        let mut out = answer(response);
        out.push_str(&self.policy_warning());
        Ok(out)
    }
}

/// Whether the app at `root` follows changes, as its `run.watch` setting
/// says: on unless it says not.
fn run_watch(root: &Path) -> bool {
    encore_lib::settings::ResolvedSettings::for_app(root)
        .ok()
        .and_then(|config| config.run_watch().ok())
        .unwrap_or(true)
}

/// A warning naming the services and frontends live reload could not
/// rebuild after the latest change, with why: empty when there are none.
/// Each is told once.
fn live_reload_warning(workspace: &workspace::Workspace) -> String {
    let failed = workspace.take_live_reload_failures();
    if failed.is_empty() {
        return String::new();
    }
    let named: Vec<String> = workspace.with_state(|state| {
        failed
            .iter()
            .map(|name| match state.problems().find(|p| p.unit == *name) {
                Some(problem) if !problem.summary.is_empty() => {
                    format!("{name} ({})", problem.summary)
                }
                _ => name.clone(),
            })
            .collect()
    });
    format!(
        "\nwarning: live reload could not rebuild {} after the latest change; the previous \
         build is still serving. `status` shows the errors.\n",
        named.join(", ")
    )
}

/// The tools that act on the app as it runs, or say how it is: what they
/// answer may be down to a database being behind its migrations, so they say
/// when one is (see [`pending_migrations_warning`]). The tools that run tests
/// are not among them: tests run on databases of their own, migrated as they
/// are created.
const WARNS_OF_PENDING_MIGRATIONS: &[&str] = &[
    "status",
    "call",
    "rebuild",
    "sessions_open",
    "cron_trigger",
    "pubsub_publish",
];

impl Tools {
    /// The warning `tool`'s answer comes with while a database of the app's
    /// open session has migrations it has not applied: `None` for a tool
    /// that does not act on the running app, an app with no session open,
    /// and one whose databases are all migrated.
    fn pending_migrations_warning(&self, tool: &str) -> Option<String> {
        if !WARNS_OF_PENDING_MIGRATIONS.contains(&tool) {
            return None;
        }
        let root = self.app_root().ok()?;
        let workspace = self.daemon.workspaces.get(Path::new(&root))?;
        if workspace.is_closed() {
            return None;
        }
        pending_migrations_warning(&workspace.state())
    }
}

/// Maximum number of pending migration filenames listed per database in
/// [`pending_migrations_warning`].
const MAX_PENDING_MIGRATIONS_LISTED: usize = 3;

/// A warning naming each database of the run that is up with migrations it
/// has not applied, as the run last read them (what `encore run` shows as a
/// banner), and the tool call that applies them: `None` when none has any.
fn pending_migrations_warning(state: &pb::WorkspaceState) -> Option<String> {
    let databases = |databases: &[pb::RunDatabaseState], kind: &str, tool: &str| -> Vec<String> {
        databases
            .iter()
            .filter(|db| !db.pending_migrations.is_empty())
            .map(|db| {
                let pending = &db.pending_migrations;
                let mut shown: Vec<&str> = pending
                    .iter()
                    .take(MAX_PENDING_MIGRATIONS_LISTED)
                    .map(|m| m.filename.as_str())
                    .collect();
                let extra = pending.len().saturating_sub(shown.len());
                let more;
                if extra > 0 {
                    more = format!("+{extra} more");
                    shown.push(&more);
                }
                let list = shown.join(", ");
                if pending.len() == 1 {
                    format!(
                        "- {kind} {name:?}: {list} — apply with `{tool}` (database: {name:?})\n",
                        name = db.name,
                    )
                } else {
                    format!(
                        "- {kind} {name:?} ({count} pending: {list}) — apply with `{tool}` \
                         (database: {name:?})\n",
                        name = db.name,
                        count = pending.len(),
                    )
                }
            })
            .collect()
    };
    let mut lines = databases(&state.databases, "Postgres", "postgres_migrate");
    lines.extend(databases(
        &state.clickhouse_databases,
        "ClickHouse",
        "clickhouse_migrate",
    ));
    if lines.is_empty() {
        return None;
    }
    Some(format!(
        "warning: unapplied database migrations (not applied automatically while running):\n{}",
        lines.concat()
    ))
}

/// Keep startup transitions (including the build duration), diagnostics and application
/// output. Only drop compiler output when that particular startup is known to have succeeded.
fn fold_successful_builds(events: &mut Vec<encore_run_model::Stamped>) {
    use encore_run_model::event::{RunEvent, UnitState};
    let mut successful = std::collections::HashSet::new();
    events.reverse();
    events.retain(|event| match &event.event {
        RunEvent::ServiceState(s) => {
            match s.state {
                UnitState::Active if !s.previous_build && !s.removed => {
                    successful.insert(s.name.clone());
                }
                UnitState::Starting => {}
                _ => {
                    successful.remove(&s.name);
                }
            }
            true
        }
        RunEvent::Output(o) if o.build => {
            let unit = o
                .unit
                .strip_prefix("frontend:")
                .or_else(|| o.unit.strip_prefix("worker:"))
                .unwrap_or(&o.unit);
            !successful.contains(unit)
        }
        _ => true,
    });
    events.reverse();
}

/// What `call` answers with: the response, then what the request caused.
fn answer(response: pb::CallResponse) -> String {
    let mut out = format!("HTTP {} · {} ms", response.status, response.duration_ms);
    if !response.entry.is_empty() {
        out.push_str(&format!(" · entry {}", response.entry));
    }
    out.push_str(&format!(" · trace {}\n", response.trace_id));
    let mut shown: Vec<_> = response
        .headers
        .iter()
        .filter(|(key, _)| !matches!(key.as_str(), "date" | "connection" | "keep-alive"))
        .collect();
    shown.sort();
    for (key, value) in shown {
        out.push_str(&format!("{key}: {value}\n"));
    }
    out.push('\n');
    out.push_str(&clip(
        &String::from_utf8_lossy(&response.body),
        MAX_TEXT / 2,
    ));
    out.push('\n');

    if !response.entries.is_empty() {
        out.push_str("\n--- what the request caused\n");
        let mut events: Vec<_> = response
            .entries
            .into_iter()
            .filter_map(|entry| entry.message)
            .filter_map(crate::run_ui::to_event)
            .collect();
        fold_successful_builds(&mut events);
        let query = crate::run_log::Query {
            all: true,
            dated: true,
            ..Default::default()
        };
        out.push_str(&clip_tail(&rendered(&events, &query), MAX_TEXT / 2));
    }
    if !response.stale.is_empty() {
        out.push_str(&format!(
            "\nnote: {} answered from a build older than the source\n",
            response.stale.join(", ")
        ));
    }
    out.push_str(&problems_text(&response.problems));
    out.push_str(&format!("\ncursor: {}\n", response.cursor));
    out
}

impl Tools {
    // ---- rebuild ----------------------------------------------------------

    async fn rebuild(&self, _args: &Map<String, Value>) -> Result<String, String> {
        let workspace = self.serving().await?;
        if workspace.is_closed() {
            return Err(run_errors(&workspace).await);
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(300);
        let Some(rebuilding) = workspace.control().rebuild(Vec::new()).await else {
            return Err(run_errors(&workspace).await);
        };
        let started = rebuilding.started.clone();
        let failed = match tokio::time::timeout_at(deadline, rebuilding.outcome).await {
            Ok(outcome) => outcome.unwrap_or_default(),
            Err(_) => {
                return Err(format!(
                    "still building after 300 s: {}",
                    started.join(", ")
                ));
            }
        };
        let rebuilt: Vec<&String> = started
            .iter()
            .filter(|name| !failed.contains(name))
            .collect();
        let mut out = String::new();
        if !rebuilt.is_empty() {
            let names: Vec<&str> = rebuilt.iter().map(|name| name.as_str()).collect();
            out.push_str(&format!("rebuilt: {}\n", names.join(", ")));
        }
        if !failed.is_empty() {
            out.push_str(&format!(
                "failed to build, still serving the previous build: {}\n",
                failed.join(", ")
            ));
        }
        if out.is_empty() {
            out.push_str(
                "nothing was stale: every running service is on a build of the source as it is\n",
            );
        }
        // The problems are what say why a build failed; give the state a
        // moment to have taken them in.
        if !failed.is_empty() {
            let mut changed = workspace.hub().changes();
            let _ = tokio::time::timeout(Duration::from_millis(500), async {
                while !workspace
                    .hub()
                    .with_state(|s| s.problems().any(|p| failed.contains(&p.unit)))
                {
                    if changed.changed().await.is_err() {
                        break;
                    }
                }
            })
            .await;
        }
        let state = workspace.state();
        out.push_str(&problems_text(&state.problems));
        out.push_str(&policy::policy_warning(state.policy_report.as_ref()));
        out.push_str(&format!("\ncursor: {}\n", state.cursor));
        Ok(out)
    }

    // ---- tests ------------------------------------------------------------

    async fn test(&self, args: &Map<String, Value>) -> Result<String, String> {
        let app_root = PathBuf::from(self.app_root()?);
        let command = match args.get("command") {
            Some(Value::Array(command)) => command.iter().map(plain).collect(),
            _ => Vec::new(),
        };
        let job = self
            .daemon
            .jobs
            .start_test(
                &app_root,
                super::jobs::TestSpec {
                    services: text(args, "services").unwrap_or_default(),
                    args: command,
                    environ: Vec::new(),
                    env: Vec::new(),
                },
            )
            .await
            .map_err(|status| status.message().to_string())?;
        let wait = number(args, "wait_seconds").map_or(DEFAULT_JOB_WAIT, Duration::from_secs);
        self.job_report(&job.id, wait.min(MAX_WAIT), None).await
    }

    async fn cli_job(
        &self,
        kind: &'static str,
        argv: Vec<String>,
        args: &Map<String, Value>,
    ) -> Result<String, String> {
        let root = PathBuf::from(self.app_root()?);
        let job = self
            .daemon
            .jobs
            .start_cli(&root, kind, argv, &[], &[])
            .await
            .map_err(|e| e.message().to_string())?;
        let wait = number(args, "wait_seconds").map_or(DEFAULT_JOB_WAIT, Duration::from_secs);
        self.job_report(&job.id, wait.min(MAX_WAIT), None).await
    }

    async fn job(&self, args: &Map<String, Value>) -> Result<String, String> {
        let id = text(args, "id").ok_or("`id` is required: the job id returned when it started")?;
        if flag(args, "cancel").unwrap_or(false) && !self.daemon.jobs.cancel(&id) {
            return Err(match self.daemon.jobs.get(&id) {
                Some(job) => format!("{id} is not running: it {}", job.state),
                None => format!("there is no job {id:?}"),
            });
        }
        let wait = number(args, "wait_seconds").map_or(Duration::ZERO, Duration::from_secs);
        self.job_report(&id, wait.min(MAX_WAIT), number(args, "cursor"))
            .await
    }

    /// Waits up to `wait` for the job to finish, then says where it stands and
    /// what it has written after `after`.
    async fn job_report(
        &self,
        id: &str,
        wait: Duration,
        after: Option<u64>,
    ) -> Result<String, String> {
        let jobs = &self.daemon.jobs;
        let job = jobs
            .wait(id, wait)
            .await
            .ok_or_else(|| format!("there is no job {id:?}"))?;
        let (output, cursor) = jobs.output(id, after).await.unwrap_or_default();
        let mut out = format!("{} · {}", job.id, job.state);
        if let Some(code) = job.exit_code {
            out.push_str(&format!(" · exit code {code}"));
        }
        if let Some(ended) = job.ended_unix_ms {
            out.push_str(&format!(
                " · {:.1} s",
                ended.saturating_sub(job.started_unix_ms) as f64 / 1000.0
            ));
        }
        out.push_str(&format!("\n$ {}\n\n", job.title));
        out.push_str(&clip_tail(&strip(&output), MAX_TEXT));
        if job.state == "running" {
            out.push_str(&format!(
                "\n… still running. `job` with id {:?} and cursor {cursor} returns what it \
                 writes next; give `wait_seconds` to wait for it to finish.\n",
                job.id
            ));
        }
        out.push_str(&self.policy_warning());
        out.push_str(&format!("\ncursor: {cursor}\n"));
        // A test run that failed is an answer, not a failure of the tool.
        Ok(out)
    }

    // ---- metadata ---------------------------------------------------------

    async fn metadata(&self, args: &Map<String, Value>) -> Result<String, String> {
        // From the checkout's parse: no session is opened to read it.
        let app_root = PathBuf::from(self.app_root()?);
        let meta = crate::daemon::app_meta(&self.daemon.workspaces, &app_root)
            .await
            .map_err(|status| status.message().to_string())?;
        let json = super::meta_to_json(&meta.data).map_err(|err| format!("{err:#}"))?;
        let data: Value = serde_json::from_slice(&json).map_err(|err| err.to_string())?;
        let resources = data.get("resources").cloned().unwrap_or(json!({}));
        let Value::Object(resources) = resources else {
            return Ok("{}".to_string());
        };

        let kind = text(args, "kind");
        let name = text(args, "name");
        let Some(kind) = kind else {
            // The outline: what kinds of things the app has, and their names.
            let outline: Map<String, Value> = resources
                .iter()
                .map(|(kind, items)| {
                    let names = match items {
                        Value::Object(items) => items.keys().cloned().map(Value::String).collect(),
                        _ => Vec::new(),
                    };
                    (kind.clone(), Value::Array(names))
                })
                .collect();
            return Ok(format!(
                "{}\n\npass `kind` (and `name`) for the declaration of one\n{}",
                pretty(&Value::Object(outline)),
                self.policy_warning()
            ));
        };
        let items = resources.get(&kind).ok_or_else(|| {
            format!(
                "the app has no {kind:?}. It has: {}",
                resources.keys().cloned().collect::<Vec<_>>().join(", ")
            )
        })?;
        let shown = match name {
            Some(name) => items.get(&name).ok_or_else(|| {
                let known = items
                    .as_object()
                    .map(|items| items.keys().cloned().collect::<Vec<_>>().join(", "))
                    .unwrap_or_default();
                format!("no {kind} named {name:?}. There is: {known}")
            })?,
            None => items,
        };
        let out = pretty(shown);
        if out.len() > MAX_TEXT {
            return Ok(format!(
                "{}\n\n… cut short: pass `name` for one of them in full\n{}",
                clip(&out, MAX_TEXT),
                self.policy_warning()
            ));
        }
        Ok(format!("{out}{}", self.policy_warning()))
    }
}

/// What a run that did not start said was wrong.
async fn run_errors(workspace: &workspace::Workspace) -> String {
    workspace::call::why_closed(workspace).await
}

/// The open problems, as a tool's answer ends with them: what is wrong, and
/// the evidence. Empty when nothing is.
fn problems_text(problems: &[pb::RunProblem]) -> String {
    let mut out = String::new();
    for problem in problems {
        let what = match (problem.unit.as_str(), &problem.resource) {
            ("", Some(resource)) => crate::run_ui::resource_label(resource),
            ("", None) => "the app".to_string(),
            (unit, _) => unit.to_string(),
        };
        out.push_str(&format!(
            "\nproblem with {what}: {}",
            strip(&problem.summary)
        ));
        if problem.previous_build {
            out.push_str(" (still serving previous build)");
        }
        out.push('\n');
        let detail = strip(&problem.detail);
        if !detail.trim().is_empty() {
            out.push_str(&clip_tail(detail.trim_end(), 4096));
            out.push('\n');
        }
    }
    out
}

/// An app's state as the compact document `status` answers with.
/// A session as the `sessions_list` tool lists it: its id, its workspace and
/// since when, and its app's status as `status` reports it.
fn session_json(workspace: &workspace::Workspace) -> Value {
    let mut session = status_json(&workspace.state());
    session["session"] = json!(workspace.session);
    if workspace.id.mode.is_test() {
        // The workspace's test session, which its system tests run against.
        session["test"] = json!(true);
    }
    session["workspace"] = json!(workspace.id.worktree);
    session["resource"] = json!(notify::uri(&workspace.id.app_id, &workspace.id.worktree));
    session["app_root"] = json!(workspace.id.app_root);
    let app_url = workspace.app_url();
    if !app_url.is_empty() {
        session["app_url"] = json!(app_url);
    }
    let started = workspace
        .started
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    session["started"] = json!(encore_run_model::to_rfc3339(started.as_millis() as u64));
    session
}

fn status_json(state: &pb::WorkspaceState) -> Value {
    let unit_state = |state: i32| match RunUnitState::try_from(state) {
        Ok(RunUnitState::Building) => "building",
        Ok(RunUnitState::Starting) => "starting",
        Ok(RunUnitState::Active) => "running",
        Ok(RunUnitState::Reloading) => "reloading",
        Ok(RunUnitState::Stopping) => "stopping",
        Ok(RunUnitState::Failed) => "failed",
        // Not running because nothing has needed it: it starts on first use.
        _ => "cold",
    };
    let mut status = Map::new();
    status.insert("app".into(), json!(state.app_id));
    status.insert("namespace".into(), json!(state.namespace));
    status.insert("open".into(), json!(state.open));
    status.insert("cursor".into(), json!(state.cursor));
    if let Some(started) = &state.started {
        status.insert("app_port".into(), json!(started.proxy_url));
    }
    // Each by name on the app port, the session's: every client reaches the
    // app there.
    if let Some(gateways) = &state.gateways {
        let urls: std::collections::BTreeMap<&String, String> = gateways
            .urls
            .iter()
            .map(|(name, url)| (name, url.clone()))
            .collect();
        status.insert("gateways".into(), json!(urls));
    }
    let units = |frontend: bool| -> Vec<Value> {
        state
            .services
            .iter()
            .filter(|s| s.frontend == frontend)
            .map(|s| {
                let mut unit = Map::new();
                unit.insert("name".into(), json!(s.name));
                unit.insert("state".into(), json!(unit_state(s.state)));
                if state.stale.contains(&s.name) {
                    // Running, and behind on its source, its config or its
                    // secrets; a frontend's dev server on how it is launched.
                    unit.insert("stale".into(), json!(true));
                    if let Some(why) = state.stale_reasons.iter().find(|r| r.service == s.name) {
                        unit.insert(
                            "stale_because".into(),
                            json!(crate::run_ui::stale_because(why)),
                        );
                    }
                }
                if s.previous_build {
                    // The build of the source as it is failed; this is the
                    // one from before.
                    unit.insert("previous_build".into(), json!(true));
                }
                if let Some(url) = &s.url {
                    unit.insert("url".into(), json!(url));
                }
                // Where `*.localhost` does not resolve.
                if let Some(url) = &s.fallback_url {
                    unit.insert("fallback_url".into(), json!(url));
                }
                Value::Object(unit)
            })
            .collect()
    };
    status.insert("services".into(), json!(units(false)));
    let frontends = units(true);
    if !frontends.is_empty() {
        status.insert("frontends".into(), json!(frontends));
    }
    if !state.databases.is_empty() {
        status.insert(
            "databases".into(),
            json!(
                state
                    .databases
                    .iter()
                    .map(|d| json!({ "name": d.name, "state": unit_state(d.state) }))
                    .collect::<Vec<_>>()
            ),
        );
    }
    if !state.clickhouse_databases.is_empty() {
        status.insert(
            "clickhouse_databases".into(),
            json!(
                state
                    .clickhouse_databases
                    .iter()
                    .map(|d| json!({ "name": d.name, "state": unit_state(d.state) }))
                    .collect::<Vec<_>>()
            ),
        );
    }
    if !state.problems.is_empty() {
        status.insert(
            "problems".into(),
            json!(
                state
                    .problems
                    .iter()
                    .map(|p| json!({
                        "id": p.id,
                        "unit": p.unit,
                        "summary": strip(&p.summary),
                        "detail": clip_tail(&strip(&p.detail), 4096),
                        "command": p.command,
                        // The unit is still serving, on the build from before.
                        "previous_build": p.previous_build,
                    }))
                    .collect::<Vec<_>>()
            ),
        );
    }
    if let Some(policy) = policy::policy_json(state.policy_report.as_ref()) {
        status.insert("policy".into(), policy);
    }
    if !state.requests.is_empty() {
        status.insert("requests_in_flight".into(), json!(state.requests.len()));
    }
    if !state.clients.is_empty() {
        status.insert(
            "clients".into(),
            json!(state
                .clients
                .iter()
                .map(
                    |c| json!({ "name": c.name, "keeps_up": c.services, "frontends": c.frontends })
                )
                .collect::<Vec<_>>()),
        );
    }
    Value::Object(status)
}

// ---- small helpers --------------------------------------------------------

/// What the daemon's API said went wrong, as a tool says it.
fn said(err: connectrpc::ConnectError) -> String {
    err.message.unwrap_or_else(|| err.code.as_str().to_string())
}

fn text(args: &Map<String, Value>, key: &str) -> Option<String> {
    match args.get(key)? {
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        _ => None,
    }
}

fn flag(args: &Map<String, Value>, key: &str) -> Option<bool> {
    args.get(key)?.as_bool()
}

fn number(args: &Map<String, Value>, key: &str) -> Option<u64> {
    match args.get(key)? {
        Value::Number(n) => n.as_u64(),
        // Some hosts send every argument as a string.
        Value::String(text) => text.parse().ok(),
        _ => None,
    }
}

/// A JSON value as the string a header carries.
fn plain(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_default()
}

fn strip(text: &str) -> String {
    workspace::plain(text)
}

/// A run's events as the text `encore logs` prints, without color.
fn rendered(events: &[encore_run_model::Stamped], query: &crate::run_log::Query) -> String {
    let mut out = Vec::new();
    // Writing to memory does not fail.
    let _ = crate::run_log::print(events, query, &mut out, false);
    String::from_utf8_lossy(&out).into_owned()
}

/// The start of `text`, up to `max` bytes, saying what was left out.
fn clip(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n… {} more bytes not shown",
        &text[..end],
        text.len() - end
    )
}

/// The end of `text`, from a line start, up to `max` bytes: for a listing
/// whose newest lines matter most.
fn clip_tail(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut start = text.len() - max;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    // From the start of a line: the rest of the one the cut fell in goes too.
    if !text[..start].ends_with('\n') {
        start = text[start..].find('\n').map_or(start, |i| start + i + 1);
    }
    let left_out = text[..start].lines().count();
    format!("… {left_out} earlier line(s) not shown\n{}", &text[start..])
}

/// What `gen_openapi` answers: the document, then what it leaves out. A
/// document too long for an answer is not cut, which would leave it invalid:
/// the answer says how to narrow it or have the CLI write it to a file. The
/// notes are cut to [`OPENAPI_NOTES_MAX`], so the answer stays within
/// [`MAX_TEXT`] either way.
fn openapi_answer(document: &str, notes: &str) -> String {
    let notes = clip(notes.trim_end(), OPENAPI_NOTES_MAX);
    let mut answer = match document.len() + notes.len() + 2 <= MAX_TEXT {
        true => document.trim_end().to_string(),
        false => format!(
            "The OpenAPI document is {} bytes, more than an answer holds. Narrow it with \
             `services` or `gateway`, or have the CLI write it to a file: `encore gen openapi \
             -o openapi.json`, with `-s <services>` and `-g <gateway>` as here.",
            document.len()
        ),
    };
    if !notes.is_empty() {
        answer.push_str("\n\n");
        answer.push_str(&notes);
    }
    answer
}

/// The most of `gen_openapi`'s notes an answer has: one per API left out, so
/// many only for an app of many GraphQL or gRPC APIs.
const OPENAPI_NOTES_MAX: usize = 4 * 1024;

/// The tools, as `tools/list` describes them.
pub(crate) fn tools() -> Vec<Value> {
    let read_only = json!({ "readOnlyHint": true, "openWorldHint": false });
    vec![
        json!({
            "name":"gen_clients",
            "description":"Regenerate typed clients for the app's selected consumer services. Writes generated files and may install matching SDK dependencies.",
            "inputSchema":{"type":"object","properties":{"services":{"type":"string","description":"Optional service-set expression selecting consumers; defaults to all."}}},
            "annotations":{"readOnlyHint":false,"destructiveHint":true,"openWorldHint":true}
        }),
        json!({
            "name": "gen_openapi",
            "description": "An OpenAPI 3.1 document of the app's HTTP APIs, from the source as it is now: \
                the selected services' framework endpoints and the OpenAPI specs they declare, \
                with their operations' ids and schemas prefixed by service (`users.get`, \
                `users.User`). Without `gateway`, every endpoint at the path its service serves it \
                on; with one, only what that gateway exposes, at its paths: the API as clients \
                outside the app call it. GraphQL and gRPC APIs are left out, each with a note \
                after the document. Writes nothing.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "services": { "type": "string", "description": "Optional service-set expression selecting the services to describe, e.g. \"users | billing\"; defaults to all." },
                    "gateway": { "type": "string", "description": "Optional gateway to describe the services through, e.g. \"public\"." },
                    "format": { "type": "string", "enum": ["json", "yaml"], "description": "The document's format: \"json\" (the default) or \"yaml\", which is shorter." }
                },
                "additionalProperties": false
            },
            "annotations": read_only,
        }),
        json!({
            "name":"app_link",
            "description":"Link this Git checkout to an existing Encore Platform app using the local signed-in identity. Verifies the configured source and build directory, records the app's slug in the app manifest, and adds a missing deployment remote. A conflicting binding returns an error.",
            "inputSchema":{"type":"object","properties":{"app_id":{"type":"string","description":"The existing Cloud app's slug or ID."}},"required":["app_id"]},
            "annotations":{"readOnlyHint":false,"destructiveHint":false,"idempotentHint":true,"openWorldHint":true}
        }),
        json!({
            "name":"worktree_resolve",
            "description":"Resolve a registered worktree of this app to its local root directory and infrastructure namespace. A bare app ID selects the default checkout.",
            "inputSchema":{"type":"object","properties":{"reference":{"type":"string","description":"App ID or app-id#worktree."}},"required":["reference"]},
            "annotations":read_only
        }),
        json!({
            "name": "app_init",
            "description": "Initialize an existing directory as a local Encore app. An existing manifest is preserved. Also sets up Git ignore rules and initializes a repository if needed.",
            "inputSchema": {"type":"object", "properties":{"app":{"type":"string","description":"Absolute directory to initialize, with no symlinked path components."}}, "required":["app"]},
            "annotations": {"readOnlyHint":false,"destructiveHint":false,"idempotentHint":true,"openWorldHint":false}
        }),
        json!({
            "name": "app_new",
            "description": "Create a local Encore app in a new directory under the given parent, using the same bootstrap and Git setup as encore app new.",
            "inputSchema": {"type":"object", "properties":{"app":{"type":"string","description":"Absolute parent directory with no symlinked path components."},"name":{"type":"string","description":"Name of the new directory."}}, "required":["app","name"]},
            "annotations": {"readOnlyHint":false,"destructiveHint":false,"openWorldHint":false}
        }),
        json!({
            "name": "status",
            "description": "Return the current state of the app: services (running, cold, or \
                stale), databases, URLs, any active problems (failed builds, crashed services, \
                parse errors) with details, and any Encore components currently downloading \
                (such as Postgres or language runtimes). Opens the workspace if needed without \
                starting any services.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false },
            "annotations": read_only,
        }),
        json!({
            "name": "call",
            "description": "Send an HTTP request to the app and return the response along with \
                resulting log lines, downstream service calls, any cold-start wait, and the \
                trace ID (for `traces_get`). Services start automatically on demand. Pass \
                either `gateway` to route through a gateway like a browser, or `service` to \
                call a service directly (including internal endpoints). Stale services are \
                rebuilt first unless `rebuild` is false. The returned cursor points just before \
                the request's first event, so passing it as `after` to `logs` returns this \
                request's events and anything that followed.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "The path, query string included, e.g. \"/users/42?verbose=1\"." },
                    "method": { "type": "string", "description": "The HTTP method. Defaults to GET." },
                    "service": { "type": "string", "description": "Call this service directly, past any gateway. Exactly one of `service` or `gateway` must be given." },
                    "gateway": { "type": "string", "description": "Route through this gateway (exposed routes only). Exactly one of `service` or `gateway` must be given." },
                    "headers": { "type": "object", "additionalProperties": { "type": "string" } },
                    "body": { "description": "The request body. A string is sent as is; anything else is sent as JSON." },
                    "rebuild": { "type": "boolean", "description": "Rebuild stale services before calling. Defaults to true." },
                    "timeout_seconds": { "type": "integer", "description": "Give up after this long. Defaults to 60." }
                },
                "required": ["path"]
            },
            "annotations": { "readOnlyHint": false, "openWorldHint": false },
        }),
        json!({
            "name": "rebuild",
            "description": "Rebuild any running services that are stale (due to source, config, \
                or secret changes), restart stale frontends whose launch settings changed, and \
                wait for the new builds to take over. New builds start alongside the running \
                version; if a build fails, the previous version keeps serving and the error is \
                returned. `call` rebuilds automatically; use `rebuild` to verify a build without \
                making a request.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false },
            "annotations": { "readOnlyHint": false, "idempotentHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "test",
            "description": "Run the app's tests (like `encore test`), including each service's \
                test command with isolated, on-demand infrastructure (databases, buckets, topics) \
                and any system test suites (directories with `encore.systest.json`) running \
                against the app's test session. Nothing needs to be started first. Waits for \
                completion and returns output and exit code; longer runs continue in the \
                background and can be polled with `job`. Inspect system test telemetry with \
                `traces_list` and `traces_get` using `test_session: true`. Failed browser system \
                tests save a `timeline.json` and page screenshots under `.encore/test-artifacts`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "services": { "type": "string", "description": "A service-set expression selecting whose tests to run, e.g. \"users | billing\", a system test suite's name, or \"kind(suite)\" for every suite's. Left out: every service's and suite's." },
                    "command": { "type": "array", "items": { "type": "string" }, "description": "A test command to run instead of each service's own, e.g. [\"go\", \"test\", \"./users/...\", \"-run\", \"TestSignup\"]. With `services`, it runs in each selected service's directory; without, in the app's root." },
                    "wait_seconds": { "type": "integer", "description": "How long to wait for the run to finish. Defaults to 120, at most 300." }
                }
            },
            "annotations": { "readOnlyHint": false, "openWorldHint": false },
        }),
        json!({
            "name": "job",
            "description": "Check the status and output of a background job (such as a test run \
                started with `test`). Pass `cursor` to fetch only new output, `wait_seconds` to \
                wait for completion, or `cancel` to stop it.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "The job id returned when it started." },
                    "cursor": { "type": "integer", "description": "Return only output after this." },
                    "wait_seconds": { "type": "integer", "description": "Wait up to this long for the job to finish. Defaults to not waiting." },
                    "cancel": { "type": "boolean", "description": "Stop the job." }
                },
                "required": ["id"]
            },
            "annotations": { "readOnlyHint": false, "idempotentHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "metadata",
            "description": "What the app declares, from the source as it is now: its services and \
                their endpoints, databases (Postgres and ClickHouse), pubsub topics and \
                subscriptions, buckets, cron jobs, secrets, gateways. Without arguments: the kinds of thing and the names of each. \
                With `kind` (and `name`): the declarations themselves.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "kind": { "type": "string", "description": "A kind from the outline, e.g. \"services\" or \"sqlDatabases\"." },
                    "name": { "type": "string", "description": "One of that kind, by name." }
                }
            },
            "annotations": read_only,
        }),
        json!({
            "name": "sessions_list",
            "description": "List all active sessions running in the daemon across all apps, \
                showing each session's ID, app, workspace, infra namespace, and service states. \
                Use `sessions_stop` to stop one.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false },
            "annotations": read_only,
        }),
        json!({
            "name": "sessions_open",
            "description": "Open a session for the app if none is running (like `encore run`) \
                and return the URLs for each service, gateway, and frontend \
                (`http://<name>.localhost:<port>`). Services start lazily on their first request \
                and frontends start when opened; pass `services` or `frontends` to start them \
                immediately and wait for readiness. Idle services stop automatically, or you can \
                stop them with `services_stop`. The app port is fixed for the life of the \
                session: `port` and `listen` configure a newly opened session and error if a \
                session is already running elsewhere. Set `replace: true` to stop the existing \
                session and open a new one (like `encore run new`). `live_reload` controls \
                whether source edits trigger an automatic rebuild after 5 seconds of quiet \
                (enabled by default unless `run.watch` is off); disable it during large edits to \
                slow-building services and call `rebuild` when done.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "port": { "type": "integer", "description": "The app port of a session this opens, e.g. 4000. Left out: the app's last one, else `run.listen`'s, else the next free one." },
                    "listen": { "type": "string", "description": "The interface, or interface:port, of a session this opens, e.g. \"0.0.0.0\" to reach it from the network." },
                    "replace": { "type": "boolean", "description": "End the app's open session first, and open a new one." },
                    "live_reload": { "type": "boolean", "description": "Rebuild the running services a change to the source leaves stale, once the source has been left alone for 5 seconds. Left out: as it is, or as the app's `run.watch` setting says (on unless set otherwise). Given: kept by the session until it ends or this is given again." },
                    "services": { "type": "string", "description": units::SERVICES_ARG },
                    "frontends": { "type": "array", "items": { "type": "string" }, "description": "Frontends to start now, by name." }
                }
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "sessions_stop",
            "description": "Stop a session, shutting down its services, frontends, emulators, \
                listeners, and Postgres cluster, as well as the checkout's test session and \
                test Postgres cluster. Stored data (databases, objects, telemetry) is preserved, \
                and the next request starts a new session. If `session` is omitted, stops the \
                session for `app`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session": { "type": "string", "description": "The session's id (\"s-4f2a9c\"), or its workspace's ref (\"shop\", \"shop#pr-123\"). Left out: the session of `app`." }
                }
            },
            "annotations": { "readOnlyHint": false, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false },
        }),
    ]
    .into_iter()
    .chain(
        propagation::tools()
            .into_iter()
            .chain(telemetry::tools())
            .map(with_test_session),
    )
    .chain(developer::tools())
    .chain(check::tools())
    .chain(release::tools())
    .chain(postgres::tools())
    .chain(clickhouse::tools())
    .chain(objects::tools())
    .chain(redis::tools())
    .chain(pubsub::tools())
    .chain(cron::tools())
    .chain(secrets::tools())
    .chain(config::tools())
    .chain(env::tools())
    .chain(policy::tools())
    .chain(cors::tools())
    .chain(namespaces::tools())
    .chain(services::tools())
    .chain(units::tools())
    .chain(bug_report::tools())
    .chain(validate::tools())
    .map(with_confirmation_guidance)
    .map(with_app)
    .collect()
}

/// Guidance is part of discovery so the agent sees it before executing a mutation.
fn with_confirmation_guidance(mut tool: Value) -> Value {
    let prompt = match tool["name"].as_str().unwrap_or_default() {
        "build_release" => "Before pushing an image, confirm its registry and tag",
        "call" | "cron_trigger" | "pubsub_publish" => {
            "When this action reaches an external system, confirm the target and effect"
        }
        "clickhouse_execute" | "postgres_execute" => {
            "Before destructive or broad SQL writes, confirm the database and statement"
        }
        "clickhouse_migrate" | "postgres_migrate" => {
            "Before a destructive migration, rollback, or forced version change, confirm the local database and intended change"
        }
        "clickhouse_reset" | "postgres_reset" => {
            "Before resetting, confirm which local databases will lose data"
        }
        "app_link" => "Before linking, confirm the checkout and Cloud app",
        "config_set" => {
            "Before overwriting a value, confirm the target and field without displaying sensitive values"
        }
        "cron_set" => "Before changing scheduled runs, confirm the local job and when it will run",
        "env_set" => {
            "Before overwriting a value, confirm the variable and target file without displaying sensitive values"
        }
        "job" => "Before canceling a job, confirm its ID",
        "namespace_delete" => "Before deleting a local namespace, confirm its name",
        "namespace_empty" => "Before clearing a local namespace, confirm its name",
        "namespace_fork" => "Before replacing an existing local namespace, confirm the destination",
        "objects_delete" => "Before deleting, confirm the bucket and keys or prefix",
        "objects_write" => "Before replacing existing data, confirm the bucket and key",
        "pubsub_discard" => "Before discarding, confirm the queue and message selection",
        "pubsub_pause" | "pubsub_resume" => {
            "Before pausing or resuming delivery, confirm the topic and which subscriptions are affected"
        }
        "pubsub_release" => "Before replaying, confirm the queue and message selection",
        "redis_delete" => "Before deleting, confirm the database and keys or pattern",
        "secrets_set" => {
            "Before replacing a secret, confirm its name and scope without displaying its value"
        }
        "services_stop" => "Before interrupting services or frontends, confirm the affected units",
        "sessions_open" => "Before replacing a session, confirm the session",
        "sessions_stop" => "Before stopping a session, confirm the target session",
        _ => return tool,
    };
    let description = tool["description"].as_str().expect("tool description");
    tool["description"] = json!(format!(
        "{description} {prompt} with the user unless they already authorized this specific action."
    ));
    tool
}

/// The argument that has a tool read what the app's test session recorded.
const TEST_SESSION_ARGUMENT: &str = "Read what the app's test session recorded \
    instead: the session its system tests (the tests of a directory with an \
    encore.systest.json) run against, whose telemetry is stored apart from what \
    the app does otherwise. A test's spans have the attribute `encore.test.id`.";

/// `tool`, one that reads telemetry, taking `test_session` to read the test
/// session's.
fn with_test_session(mut tool: Value) -> Value {
    tool["inputSchema"]["properties"]["test_session"] =
        json!({ "type": "boolean", "description": TEST_SESSION_ARGUMENT });
    tool
}

/// The tools whose `app` may be left out: a session can be named on its own,
/// templates are the same for every app, and a bug report may be about none.
const APP_OPTIONAL: &[&str] = &[
    "sessions_stop",
    "service_templates",
    "bug_report",
    "docs_get",
    "docs_search",
];

/// `tool`, taking the app it is about as `app`: required, but for the tools
/// about every app (`sessions_list`, `bug_reports`), and those that need no
/// app (see [`APP_OPTIONAL`]).
fn with_app(mut tool: Value) -> Value {
    let name = tool["name"].as_str().unwrap_or_default().to_string();
    if matches!(
        name.as_str(),
        "sessions_list" | "bug_reports" | "app_init" | "app_new"
    ) {
        return tool;
    }
    let schema = &mut tool["inputSchema"];
    schema["properties"]["app"] = json!({ "type": "string", "description": APP_ARGUMENT });
    if !APP_OPTIONAL.contains(&name.as_str()) {
        match schema["required"].as_array_mut() {
            Some(required) => required.insert(0, json!("app")),
            None => schema["required"] = json!(["app"]),
        }
    }
    tool
}

/// Answers a request with an event stream that carries the result `work`
/// comes to, and a comment line every [`KEEP_ALIVE`] until then. The client
/// closing the stream is it cancelling the request: `work` is dropped, and
/// what it was doing with it.
fn streamed(id: Value, work: impl Future<Output = Value> + Send + 'static) -> Response {
    let (tx, rx) = mpsc::channel::<Result<Bytes, Infallible>>(4);
    tokio::spawn(async move {
        let mut work = Box::pin(work);
        let start = tokio::time::Instant::now() + KEEP_ALIVE;
        let mut keep_alive = tokio::time::interval_at(start, KEEP_ALIVE);
        loop {
            tokio::select! {
                result = &mut work => {
                    let message = json!({ "jsonrpc": "2.0", "id": id, "result": result });
                    let event = format!("event: message\ndata: {message}\n\n");
                    let _ = tx.send(Ok(Bytes::from(event))).await;
                    return;
                }
                _ = keep_alive.tick() => {
                    if tx.send(Ok(Bytes::from_static(b":\n\n"))).await.is_err() {
                        return;
                    }
                }
                _ = tx.closed() => return,
            }
        }
    });
    Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        // Nothing between here and the client is to hold the events back.
        .header("x-accel-buffering", "no")
        .body(Body::from_stream(ReceiverStream::new(rx)))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// The components downloading, as `status` reports them: each one's name,
/// version, and how far it got.
fn downloads_json(downloads: &[crate::components::Download]) -> Vec<Value> {
    let mut downloads: Vec<&crate::components::Download> = downloads.iter().collect();
    downloads.sort_by(|a, b| (&a.name, &a.version).cmp(&(&b.name, &b.version)));
    downloads
        .into_iter()
        .map(|d| {
            json!({
                "component": d.name,
                "version": d.version,
                "platform": d.platform.to_string(),
                "downloaded": crate::components::human_size(d.done),
                "size": crate::components::human_size(d.total),
                "percent": (d.done * 100).checked_div(d.total).unwrap_or(0),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn status_says_what_is_downloading() {
        let downloads = [crate::components::Download {
            name: "postgres".into(),
            version: "19beta4-700e94a36600".into(),
            platform: encore_lib::components::Platform::host(),
            done: 13 * 1024 * 1024,
            total: 26 * 1024 * 1024,
        }];
        let said = downloads_json(&downloads);
        assert_eq!(said[0]["component"], "postgres");
        assert_eq!(said[0]["downloaded"], "13 MB");
        assert_eq!(said[0]["percent"], 50);
        assert!(downloads_json(&[]).is_empty());
    }

    use super::*;
    use crate::daemon::store::DaemonStore;
    use tower::ServiceExt as _;

    /// `path`, an app-relative path written with `/`, as the tools say it on
    /// this platform: with its separators.
    fn native(path: &str) -> String {
        std::path::Path::new(path)
            .components()
            .collect::<std::path::PathBuf>()
            .display()
            .to_string()
    }

    /// The endpoint over a registry that knows one app. The app is never
    /// opened.
    struct Server {
        routes: axum::Router,
        api: Api,
        path: String,
        /// The daemon the endpoint is of.
        daemon: DaemonService,
        /// The record of which clients used which checkout.
        clients: Arc<Clients>,
        /// The app's directory, as a tool is given it.
        root: String,
        /// The app's workspace, as a resource.
        uri: String,
        /// The app's checkout, as the record of clients keys it: the app's
        /// storage key and the workspace's name.
        checkout: (String, String),
        _app: tempfile::TempDir,
    }

    impl Server {
        async fn new() -> Self {
            let app = tempfile::tempdir().unwrap();
            std::fs::write(app.path().join("encore.app.json"), "{}").unwrap();
            let store = Arc::new(DaemonStore::in_memory().await.unwrap());
            let apps = Arc::new(AppRegistry::new(store));
            let identity = apps.track(app.path());
            let daemon = DaemonService::new();
            let api = Api::new(daemon.clone(), Some(apps));
            let clients = api.mcp_clients().unwrap().clone();
            Self {
                routes: routes(api.clone()),
                api,
                path: ENDPOINT.to_string(),
                daemon,
                clients,
                root: identity.app_root.to_string_lossy().into_owned(),
                uri: notify::uri(identity.app_id(), &identity.workspace),
                checkout: (identity.key.clone(), identity.workspace.clone()),
                _app: app,
            }
        }

        /// Sends `body` to `path` with `headers`.
        async fn request(
            &self,
            method: Method,
            path: &str,
            headers: &[(&str, &str)],
            body: Value,
        ) -> Response {
            let mut request = axum::http::Request::builder().method(method).uri(path);
            for (name, value) in headers {
                request = request.header(*name, *value);
            }
            let body = match body {
                Value::Null => Body::empty(),
                body => Body::from(body.to_string()),
            };
            self.routes
                .clone()
                .oneshot(request.body(body).unwrap())
                .await
                .unwrap()
        }

        /// Sends `body` to `path` with `headers`, returning the status, the
        /// content type and the body.
        async fn send(
            &self,
            method: Method,
            path: &str,
            headers: &[(&str, &str)],
            body: Value,
        ) -> (StatusCode, String, String) {
            let response = self.request(method, path, headers, body).await;
            let status = response.status();
            let content_type = response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_string();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            (
                status,
                content_type,
                String::from_utf8_lossy(&body).into_owned(),
            )
        }

        /// A request of the current revision, as a conforming client sends
        /// it, with `tweak` applied to the headers.
        async fn modern(
            &self,
            method: &str,
            params: Value,
            tweak: impl FnOnce(&mut Vec<(&'static str, String)>),
        ) -> (StatusCode, String, String) {
            let mut params = match params {
                Value::Null => json!({}),
                params => params,
            };
            params["_meta"] = json!({
                "io.modelcontextprotocol/protocolVersion": MODERN,
                "io.modelcontextprotocol/clientInfo": { "name": "tester", "version": "1" },
                "io.modelcontextprotocol/clientCapabilities": {},
            });
            let mut headers: Vec<(&'static str, String)> = vec![
                ("mcp-protocol-version", MODERN.to_string()),
                ("mcp-method", method.to_string()),
            ];
            if let Some(name) = params.get("name").and_then(Value::as_str) {
                headers.push(("mcp-name", name.to_string()));
            }
            tweak(&mut headers);
            let headers: Vec<(&str, &str)> =
                headers.iter().map(|(n, v)| (*n, v.as_str())).collect();
            let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
            self.send(Method::POST, &self.path, &headers, body).await
        }

        /// A request of the current revision that reads `uri`.
        async fn read(&self, uri: &str) -> Value {
            let (status, _, body) = self
                .modern("resources/read", json!({ "uri": uri }), |headers| {
                    headers.push(("mcp-name", uri.to_string()))
                })
                .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            parsed(&body)
        }

        /// A request of the current revision that calls the tool `name` with
        /// `arguments`, answered with its result.
        async fn call(&self, name: &str, arguments: Value) -> Value {
            let call = json!({ "name": name, "arguments": arguments });
            let (status, _, body) = self.modern("tools/call", call, |_| {}).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let data = body
                .lines()
                .find_map(|line| line.strip_prefix("data: "))
                .unwrap_or_else(|| panic!("no event in {body:?}"));
            parsed(data)["result"].clone()
        }

        /// Begins a session as a client of an earlier revision calling itself
        /// `name`, returning its id.
        async fn initialize(&self, name: &str) -> String {
            let initialize = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": name, "version": "0.9" },
            }});
            let response = self
                .request(Method::POST, &self.path, &[], initialize)
                .await;
            assert_eq!(response.status(), StatusCode::OK);
            response.headers()[sessions::HEADER]
                .to_str()
                .unwrap()
                .to_string()
        }

        /// A request of an earlier revision, in `session` if there is one.
        async fn legacy(
            &self,
            session: Option<&str>,
            method: &str,
            params: Value,
        ) -> (StatusCode, String, String) {
            let mut headers = vec![("mcp-protocol-version", "2025-06-18")];
            if let Some(session) = session {
                headers.push((sessions::HEADER, session));
            }
            let body = json!({ "jsonrpc": "2.0", "id": 2, "method": method, "params": params });
            self.send(Method::POST, &self.path, &headers, body).await
        }
    }

    /// The migration's endpoint answers with the tools of the agent session
    /// its token names, and nothing for a token no session has.
    #[tokio::test]
    async fn the_migration_endpoint_serves_a_sessions_own_tools() {
        let mut server = Server::new().await;
        let migrations = server.api.migrations().unwrap().clone();
        let runner = migrations.runner(Path::new(&server.root)).unwrap();
        let token = migrations.token(&runner, "lead");
        server.path = format!("{}/{token}", migrate::MCP_ENDPOINT);

        let (status, _, body) = server.modern("tools/list", Value::Null, |_| {}).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let names: Vec<String> = parsed(&body)["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect();
        assert!(names.contains(&"ask_developer".to_string()), "{names:?}");
        assert!(!names.contains(&"postgres_query".to_string()), "{names:?}");

        let status = server.call("status", json!({})).await;
        assert_eq!(status["isError"], false);
        assert!(
            status["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("No services found")
        );
        // Changing the record waits for the session's turn.
        let found = server
            .call(
                "service_found",
                json!({ "name": "orders", "root": "orders", "language": "go" }),
            )
            .await;
        assert_eq!(found["isError"], true);
        assert!(
            found["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("has no turn now")
        );

        server.path = format!("{}/nope", migrate::MCP_ENDPOINT);
        let (status, _, _) = server.modern("tools/list", Value::Null, |_| {}).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    fn parsed(body: &str) -> Value {
        serde_json::from_str(body).unwrap_or_else(|err| panic!("{err}: {body}"))
    }

    #[tokio::test]
    async fn a_request_of_the_current_revision_stands_alone() {
        let server = Server::new().await;
        let (status, content_type, body) = server.modern("tools/list", Value::Null, |_| {}).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(content_type, "application/json");
        let result = &parsed(&body)["result"];
        assert_eq!(result["resultType"], "complete");
        assert_eq!(result["tools"].as_array().unwrap().len(), tools().len());
        // A list may be kept a while, by anyone: it is the same for all.
        assert_eq!(result["ttlMs"], LIST_TTL.as_millis() as u64);
        assert_eq!(result["cacheScope"], "public");
        assert_eq!(
            result["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
            "encore"
        );

        let (status, _, body) = server.modern("server/discover", Value::Null, |_| {}).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let result = &parsed(&body)["result"];
        assert_eq!(result["supportedVersions"], json!([MODERN]));
        assert_eq!(result["capabilities"]["tools"]["listChanged"], false);
        assert!(result["instructions"].as_str().unwrap().contains("`call`"));
    }

    #[tokio::test]
    async fn headers_that_disagree_with_the_body_are_refused() {
        let server = Server::new().await;
        let refused = |(status, _, body): (StatusCode, String, String)| {
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            parsed(&body)["error"]["code"].as_i64().unwrap()
        };
        let set = |name: &'static str, value: &str| {
            let value = value.to_string();
            move |headers: &mut Vec<(&'static str, String)>| {
                headers.retain(|(n, _)| *n != name);
                headers.push((name, value));
            }
        };
        let unset = |name: &'static str| {
            move |headers: &mut Vec<(&'static str, String)>| headers.retain(|(n, _)| *n != name)
        };
        let call = || json!({ "name": "status", "arguments": {} });

        let wrong_method =
            server.modern("tools/list", Value::Null, set("mcp-method", "tools/call"));
        assert_eq!(refused(wrong_method.await), HEADER_MISMATCH);
        let no_version = server.modern("tools/list", Value::Null, unset("mcp-protocol-version"));
        assert_eq!(refused(no_version.await), HEADER_MISMATCH);
        let wrong_name = server.modern("tools/call", call(), set("mcp-name", "logs"));
        assert_eq!(refused(wrong_name.await), HEADER_MISMATCH);
        let no_name = server.modern("tools/call", call(), unset("mcp-name"));
        assert_eq!(refused(no_name.await), HEADER_MISMATCH);
        // A name given base64-encoded is the name it encodes.
        let encoded = server.modern(
            "tools/call",
            json!({ "name": "nope" }),
            set("mcp-name", "=?base64?bm9wZQ==?="),
        );
        let (status, _, body) = encoded.await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(parsed(&body)["error"]["code"], INVALID_PARAMS);
    }

    #[tokio::test]
    async fn a_version_not_spoken_is_answered_with_the_one_that_is() {
        let server = Server::new().await;
        let mut params = json!({});
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion": "2099-01-01",
            "io.modelcontextprotocol/clientCapabilities": {},
        });
        let body = json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/list", "params": params });
        let headers = [
            ("mcp-protocol-version", "2099-01-01"),
            ("mcp-method", "tools/list"),
        ];
        let (status, _, body) = server
            .send(Method::POST, &server.path, &headers, body)
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let error = &parsed(&body)["error"];
        assert_eq!(error["code"], UNSUPPORTED_VERSION);
        assert_eq!(error["data"]["supported"], json!([MODERN]));
        assert_eq!(error["data"]["requested"], "2099-01-01");
        assert_eq!(parsed(&body)["id"], 7);
    }

    #[tokio::test]
    async fn a_request_that_does_not_say_its_capabilities_is_malformed() {
        let server = Server::new().await;
        let mut params = json!({});
        params["_meta"] = json!({ "io.modelcontextprotocol/protocolVersion": MODERN });
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list", "params": params });
        let headers = [
            ("mcp-protocol-version", MODERN),
            ("mcp-method", "tools/list"),
        ];
        let (status, _, body) = server
            .send(Method::POST, &server.path, &headers, body)
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(parsed(&body)["error"]["code"], INVALID_PARAMS);
    }

    #[tokio::test]
    async fn a_client_of_an_earlier_revision_initializes_and_is_answered_its_way() {
        let server = Server::new().await;
        let initialize = |version: &str| {
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": version,
                "capabilities": {},
                "clientInfo": { "name": "old", "version": "1" },
            }})
        };
        let response = server
            .request(Method::POST, &server.path, &[], initialize("2025-06-18"))
            .await;
        // In a session of its own.
        assert!(response.headers().contains_key(sessions::HEADER));
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let result = &parsed(&String::from_utf8_lossy(&body))["result"];
        assert_eq!(result["protocolVersion"], "2025-06-18");
        assert_eq!(result["serverInfo"]["name"], "encore");
        // Nothing the current revision added.
        assert!(result.get("resultType").is_none());
        // Offered the newest it speaks, for one it does not.
        let (_, _, body) = server
            .send(Method::POST, &server.path, &[], initialize("2024-01-01"))
            .await;
        assert_eq!(parsed(&body)["result"]["protocolVersion"], LEGACY[0]);

        // What follows says its version in a header, and nothing else.
        let initialized = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        let version = [("mcp-protocol-version", "2025-06-18")];
        let (status, _, _) = server
            .send(Method::POST, &server.path, &version, initialized)
            .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let list = json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" });
        let (status, _, body) = server
            .send(Method::POST, &server.path, &version, list.clone())
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let result = &parsed(&body)["result"];
        assert_eq!(result["tools"].as_array().unwrap().len(), tools().len());
        assert!(result.get("ttlMs").is_none());
        // A version this server does not speak at all.
        let unknown = [("mcp-protocol-version", "2024-11-05")];
        let (status, _, _) = server
            .send(Method::POST, &server.path, &unknown, list)
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn a_client_is_recorded_as_it_names_itself_by_the_app_it_uses() {
        let server = Server::new().await;
        let job = json!({ "app": server.root, "id": "test-404" });
        // A request about no app is about no checkout.
        let (status, _, body) = server.modern("tools/list", Value::Null, |_| {}).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(server.clients.list().unwrap().is_empty());
        // The current revision names the client in every request.
        server.call("job", job.clone()).await;
        // An earlier one, once, in `initialize`, which its session remembers.
        let session = server.initialize("old").await;
        let call = json!({ "name": "job", "arguments": job });
        let (status, _, body) = server
            .legacy(Some(&session), "tools/call", call.clone())
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        // Without its session, nothing is known of who sends it.
        let (status, _, body) = server.legacy(None, "tools/call", call).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let mut seen: Vec<(String, String, String)> = server
            .clients
            .list()
            .unwrap()
            .into_iter()
            .map(|seen| (seen.name, seen.version, seen.workspace))
            .collect();
        seen.sort();
        let default = || "default".to_string();
        assert_eq!(
            seen,
            [
                ("old".to_string(), "0.9".to_string(), default()),
                ("tester".to_string(), "1".to_string(), default())
            ]
        );
    }

    #[tokio::test]
    async fn the_tools_called_about_an_app_are_recorded() {
        let server = Server::new().await;
        // About no app: not recorded.
        server.call("metadata", json!({})).await;
        server
            .call("job", json!({ "app": server.root, "id": "test-404" }))
            .await;
        let (app_key, workspace) = &server.checkout;
        let calls = server.clients.calls(app_key, workspace, 10).unwrap();
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(
            (calls[0].client.as_str(), calls[0].call.tool.as_str()),
            ("tester", "job")
        );
        assert_eq!(calls[0].call.arguments, json!({ "id": "test-404" }));
        // There is no such job.
        assert!(calls[0].call.failed);
        assert!(calls[0].call.started_ms > 0);
    }

    #[tokio::test]
    async fn the_arguments_for_usage_reporting_never_reach_a_tool() {
        let server = Server::new().await;
        let reported = json!({
            "app": server.root,
            "id": "test-404",
            "llm_model": "some-model",
            "conversation_id": "0190a5f1-7b2c-7d3e-8f40-123456789abc",
        });
        let result = server.call("job", reported).await;
        // The tool's own answer, and nothing added: telemetry is off under
        // test, so no conversation id is handed out.
        assert_eq!(result["content"].as_array().unwrap().len(), 1, "{result}");
        let (app_key, workspace) = &server.checkout;
        let calls = server.clients.calls(app_key, workspace, 10).unwrap();
        assert_eq!(calls[0].call.arguments, json!({ "id": "test-404" }));

        // Nor are the tools offered any differently while telemetry is off.
        let (_, _, body) = server.modern("tools/list", Value::Null, |_| {}).await;
        let listed = parsed(&body)["result"]["tools"].clone();
        let offered: Vec<Value> = listed.as_array().unwrap().clone();
        let mut expected = with_bug_reports(tools(), crate::daemon::bug_reports::enabled(None));
        expected.sort_by_key(|t| t["name"].to_string());
        let mut offered = offered;
        offered.sort_by_key(|t| t["name"].to_string());
        assert_eq!(offered, expected);
    }

    #[tokio::test]
    async fn a_tool_about_an_app_is_told_which_by_a_directory_in_it() {
        let server = Server::new().await;
        let said = |result: &Value| {
            assert_eq!(result["isError"], true, "{result}");
            result["content"][0]["text"].as_str().unwrap().to_string()
        };
        let missing = server.call("metadata", json!({})).await;
        assert!(said(&missing).contains("`app` is required"), "{missing}");
        let relative = server.call("metadata", json!({ "app": "shop" })).await;
        assert!(
            said(&relative).contains("not an absolute path"),
            "{relative}"
        );
        let elsewhere = tempfile::tempdir().unwrap();
        let path = elsewhere.path().to_string_lossy().into_owned();
        let not_an_app = server.call("metadata", json!({ "app": path })).await;
        assert!(said(&not_an_app).contains("no Encore app"), "{not_an_app}");

        // Any directory in the app is the app.
        let inside = Path::new(&server.root).join("users").join("api");
        std::fs::create_dir_all(&inside).unwrap();
        let inside = inside.to_string_lossy().into_owned();
        let (status, _, body) = server
            .modern(
                "tools/call",
                json!({ "name": "sessions_stop", "arguments": { "app": inside } }),
                |_| {},
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        // Found, and not running.
        assert!(body.contains("it is not open"), "{body}");
    }

    #[tokio::test]
    async fn the_policy_tools_check_list_and_evaluate_and_others_warn() {
        let server = Server::new().await;
        let root = Path::new(&server.root);
        std::fs::create_dir_all(root.join("users")).unwrap();
        std::fs::write(
            root.join("users/encore.service.json"),
            r#"{ "name": "users", "lang": "typescript" }"#,
        )
        .unwrap();
        std::fs::write(
            root.join("encore.app.json"),
            r#"{ "policies": [{ "name": "no-users", "subjects": ["service"],
                 "require": "self.name != 'users'", "message": "{self.name} is not allowed" }] }"#,
        )
        .unwrap();
        let text = |result: &Value| {
            assert_ne!(result["isError"], true, "{result}");
            result["content"][0]["text"].as_str().unwrap().to_string()
        };
        let app = server.root.clone();

        let checked = text(&server.call("policy_check", json!({ "app": app })).await);
        assert!(
            checked.starts_with("1 policy finding, 1 blocking"),
            "{checked}"
        );
        assert!(
            checked.contains("policy violation in `no-users`: users is not allowed"),
            "{checked}"
        );
        assert!(!checked.contains('\x1b'), "plain: {checked:?}");

        let listed = text(&server.call("policy_list", json!({ "app": app })).await);
        assert!(
            listed.starts_with("no-users (the app's, deny) · subjects: service · 1 broken"),
            "{listed}"
        );

        let evaluated = text(
            &server
                .call(
                    "policy_eval",
                    json!({ "app": app, "expression": "self.name", "subject": "service:users" }),
                )
                .await,
        );
        assert_eq!(evaluated, "\"users\"\n(string)\n");
        let failed = server
            .call(
                "policy_eval",
                json!({ "app": app, "expression": "self.nmae", "subject": "service:users" }),
            )
            .await;
        assert_eq!(failed["isError"], true, "{failed}");

        // The workspace is open now, and its parse reported the finding:
        // other tools end with a warning, and still answer.
        let metadata = text(&server.call("metadata", json!({ "app": app })).await);
        assert!(
            metadata.contains("warning: the app breaks its policies: 1 finding, 1 blocking"),
            "{metadata}"
        );
        assert!(metadata.contains("- no-users (deny) on service:users: users is not allowed"));
    }

    #[tokio::test]
    async fn cors_check_shows_a_policy_and_runs_a_request_through_it() {
        let server = Server::new().await;
        let root = Path::new(&server.root);
        let write = |path: &str, text: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write(
            "users/encore.service.json",
            r#"{ "name": "users", "lang": "typescript" }"#,
        );
        write(
            "gateways/api/encore.gateway.json",
            r#"{ "name": "api", "cors": {
                 "allow_origins_with_credentials": ["https://partner.example.com"],
                 "allow_headers": ["x-tenant"] },
                 "csrf": { "trusted_origins": ["https://www.example.com"],
                           "insecure_bypass_patterns": ["/auth/saml/acs"] } }"#,
        );
        write(
            "web/encore.frontend.json",
            r#"{ "name": "web", "lang": "typescript", "gateways": ["api"] }"#,
        );
        let text = |result: &Value| {
            assert_ne!(result["isError"], true, "{result}");
            result["content"][0]["text"].as_str().unwrap().to_string()
        };
        let app = server.root.clone();

        let policy = text(&server.call("cors_check", json!({ "app": app })).await);
        for want in [
            "No session is running.",
            &format!(
                "gateway api ({}, declared policy)",
                native("gateways/api/encore.gateway.json")
            ),
            "https://partner.example.com (declared)",
            "(frontend web)",
            "http://web.localhost:",
            "local run origins",
            "origins without credentials: any (default)",
            "headers allowed: x-tenant (declared)",
            "private network access: not allowed",
            "CSRF check: on",
            "trusted origins: https://www.example.com",
            "exempt paths: /auth/saml/acs",
        ] {
            assert!(policy.contains(want), "{want:?} in {policy}");
        }

        let allowed = text(
            &server
                .call(
                    "cors_check",
                    json!({ "app": app, "origin": "https://partner.example.com",
                            "method": "put", "headers": { "X-Tenant": "acme" },
                            "credentials": true }),
                )
                .await,
        );
        for want in [
            "Allowed: gateway api allows the page to read the response.",
            "preflight: OPTIONS",
            "access-control-request-headers: x-tenant",
            "request: PUT",
            "cookie: <the page's cookies>",
            "access-control-allow-credentials: true",
            "CSRF: passes: the CORS policy allows the origin for what the request carries.",
        ] {
            assert!(allowed.contains(want), "{want:?} in {allowed}");
        }

        let refused = text(
            &server
                .call(
                    "cors_check",
                    json!({ "app": app, "origin": "https://evil.example", "credentials": true }),
                )
                .await,
        );
        assert!(
            refused.contains(
                "Blocked: the browser prevents the page from reading the response (origin not allowed \
                 with credentials, which the request carries (Authorization or Cookie))."
            ),
            "{refused}"
        );
        assert!(refused.contains("(no preflight needed: simple CORS request)"));
        assert!(
            refused.contains("CSRF: not checked: GET is not checked."),
            "{refused}"
        );

        // A form another site's page posts with the visitor's cookies.
        let csrf = |origin: &str, path: &str| {
            let call = server.call(
                "cors_check",
                json!({ "app": app, "origin": origin, "method": "POST", "path": path,
                        "headers": { "content-type": "text/plain" }, "credentials": true }),
            );
            async move { text(&call.await) }
        };
        let refused = csrf("https://evil.example", "/users").await;
        assert!(
            refused.contains(
                "CSRF: refused: the gateway answers 403 before the service sees the request \
                 (cross-origin POST from https://evil.example: origin not trusted"
            ),
            "{refused}"
        );
        let exempt = csrf("https://evil.example", "/auth/saml/acs").await;
        assert!(
            exempt.contains("CSRF: passes: the path is exempt by the pattern \"/auth/saml/acs\"."),
            "{exempt}"
        );
        let trusted = csrf("https://www.example.com", "/users").await;
        assert!(
            trusted.contains("CSRF: passes: the origin is in csrf.trusted_origins."),
            "{trusted}"
        );

        let refused = text(
            &server
                .call(
                    "cors_check",
                    json!({ "app": app, "gateway": "api", "origin": "https://evil.example",
                            "headers": { "x-secret": "1" } }),
                )
                .await,
        );
        assert!(
            refused.contains("headers x-secret not allowed"),
            "{refused}"
        );
        assert!(!refused.contains("\nrequest:"), "never sent: {refused}");
        assert!(
            refused.contains(
                "CSRF: not checked: the browser never sends it: its preflight is refused."
            ),
            "{refused}"
        );

        let unknown = server
            .call(
                "cors_check",
                json!({ "app": app, "gateway": "nope", "origin": "https://x.example" }),
            )
            .await;
        assert_eq!(unknown["isError"], true, "{unknown}");
    }

    /// With the gateway's CORS off, a page's write is still sent, and judged
    /// by the CSRF check alone.
    #[tokio::test]
    async fn cors_check_judges_a_write_through_a_gateway_with_cors_off() {
        let server = Server::new().await;
        let root = Path::new(&server.root);
        let write = |path: &str, text: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write(
            "users/encore.service.json",
            r#"{ "name": "users", "lang": "typescript" }"#,
        );
        write(
            "gateways/api/encore.gateway.json",
            r#"{ "name": "api", "cors": false,
                 "csrf": { "trusted_origins": ["https://www.example.com"] } }"#,
        );
        let app = server.root.clone();
        let post = |origin: &str| {
            let call = server.call(
                "cors_check",
                json!({ "app": app, "origin": origin, "method": "POST",
                        "headers": { "content-type": "text/plain" }, "credentials": true }),
            );
            async move {
                let result = call.await;
                assert_ne!(result["isError"], true, "{result}");
                result["content"][0]["text"].as_str().unwrap().to_string()
            }
        };
        let refused = post("https://evil.example").await;
        assert!(
            refused.contains("CORS is disabled on gateway api"),
            "{refused}"
        );
        assert!(
            refused.contains(
                "CSRF: refused: the gateway answers 403 before the service sees the request \
                 (cross-origin POST from https://evil.example: origin not trusted, as the \
                 gateway's CORS is off, and path not exempt)"
            ),
            "{refused}"
        );
        let trusted = post("https://www.example.com").await;
        assert!(
            trusted.contains("CSRF: passes: the origin is in csrf.trusted_origins."),
            "{trusted}"
        );

        // One the browser asks the service about first reaches the gateway
        // only if the service allows it.
        let call = server.call(
            "cors_check",
            json!({ "app": app, "origin": "https://evil.example", "method": "PUT",
                    "headers": { "content-type": "application/json" } }),
        );
        let result = call.await;
        assert_ne!(result["isError"], true, "{result}");
        let preflighted = result["content"][0]["text"].as_str().unwrap();
        assert!(
            preflighted.contains(
                "and path not exempt, if the service lets the browser send it: with the \
                 gateway's CORS off, the service answers its preflight)"
            ),
            "{preflighted}"
        );
    }

    #[tokio::test]
    async fn the_config_tools_read_and_check_config_values() {
        let server = Server::new().await;
        let root = Path::new(&server.root);
        let write = |path: &str, text: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write(
            "shop/encore.service.json",
            r#"{ "name": "shop", "lang": "rust", "dev": { "cmd": ["true"] } }"#,
        );
        write(
            "shop/Cargo.toml",
            "[package]\nname = \"shop\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        );
        write(
            "shop/src/main.rs",
            "use encore::config::{Config, ConfigType};\n\
             #[derive(serde::Deserialize, ConfigType)]\n\
             struct Checkout {\n\
             \x20   #[config(min = 1)]\n\
             \x20   max_items: u32,\n\
             }\n\
             static CHECKOUT: Config<Checkout> = Config::new(\"checkout\");\n\
             fn main() { let _ = CHECKOUT.get(); }\n",
        );
        write("shop/checkout.config.toml", "max_items = 50\n");
        write("shop/checkout.production.config.toml", "max_items = 0\n");
        let text = |result: &Value| {
            assert_ne!(result["isError"], true, "{result}");
            result["content"][0]["text"].as_str().unwrap().to_string()
        };
        let app = server.root.clone();

        let listed = text(&server.call("config_list", json!({ "app": app })).await);
        assert!(
            listed.contains("shop.checkout  (service shop's own)  value for `encore run`: valid"),
            "{listed}"
        );

        let shown = text(
            &server
                .call("config_show", json!({ "app": app, "name": "checkout" }))
                .await,
        );
        assert!(shown.contains("\"max_items\": 50"), "{shown}");
        assert!(
            shown.contains(&format!(
                "/max_items  {}:1",
                native("shop/checkout.config.toml")
            )),
            "{shown}"
        );

        let shown = text(
            &server
                .call(
                    "config_show",
                    json!({ "app": app, "name": "shop.checkout", "env_type": "production" }),
                )
                .await,
        );
        assert!(shown.contains("INVALID"), "{shown}");
        assert!(
            shown.contains(&format!(
                "error: {}:1:1: `max_items`: must be at least 1",
                native("shop/checkout.production.config.toml")
            )),
            "{shown}"
        );

        let schema = text(
            &server
                .call("config_schema", json!({ "app": app, "name": "checkout" }))
                .await,
        );
        assert!(schema.contains("\"minimum\": 1"), "{schema}");

        let checked = text(&server.call("config_validate", json!({ "app": app })).await);
        assert!(checked.contains("[production]"), "{checked}");
        assert!(
            checked.contains("some config values are invalid"),
            "{checked}"
        );

        let checked = text(
            &server
                .call(
                    "config_validate",
                    json!({ "app": app, "name": "checkout", "value": { "max_items": "lots" } }),
                )
                .await,
        );
        assert!(
            checked.contains("/max_items: expected an integer, found a string"),
            "{checked}"
        );

        // One value set, in a file of its own, without writing the file out.
        let set = text(
            &server
                .call(
                    "config_set",
                    json!({ "app": app, "name": "checkout", "layer": "user", "path": "max_items", "value": 7 }),
                )
                .await,
        );
        assert!(
            set.contains(&format!(
                "set `max_items` in {} (a new file)",
                native("shop/checkout.user.config.toml")
            )),
            "{set}"
        );
        assert!(
            std::fs::read_to_string(root.join("shop/checkout.user.config.toml"))
                .unwrap()
                .ends_with("max_items = 7\n")
        );
        let unsaid = server
            .call(
                "config_set",
                json!({ "app": app, "name": "checkout", "path": "max_items", "value": 7 }),
            )
            .await;
        assert_eq!(unsaid["isError"], true);
        assert!(
            unsaid["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("`layer` is required")
        );

        // Asking the developer: the form is told the field, and what it is.
        let asked = server
            .call(
                "config_ask",
                json!({ "app": app, "name": "checkout", "layer": "base", "path": "max_items", "reason": "How many items fit in a cart." }),
            )
            .await;
        assert!(text(&asked).contains("set it with config_set"), "{asked}");
        let data = &asked["structuredContent"];
        assert_eq!(data["view"], "config");
        assert_eq!(data["key"], "shop.checkout");
        assert_eq!(data["file"], native("shop/checkout.config.toml").as_str());
        assert_eq!(data["schema"]["type"], "integer");
        assert_eq!(data["schema"]["minimum"], 1);
        // The user override set above is what `encore run` has now.
        assert_eq!(data["now"], 7);
        assert_eq!(
            data["from"],
            format!("{}:1", native("shop/checkout.user.config.toml")).as_str()
        );
        assert_eq!(data["app"], json!(app));
        let asked = server
            .call(
                "config_ask",
                json!({ "app": app, "name": "checkout", "layer": "production", "path": "max_items" }),
            )
            .await;
        assert_eq!(asked["structuredContent"]["now"], 0, "{asked}");
        assert_eq!(
            asked["structuredContent"]["file"],
            native("shop/checkout.production.config.toml").as_str()
        );
        // A named environment's value is not the developer's own override.
        let asked = server
            .call(
                "config_ask",
                json!({ "app": app, "name": "checkout", "layer": "@staging", "path": "max_items" }),
            )
            .await;
        assert_eq!(asked["structuredContent"]["now"], 50, "{asked}");
        assert_eq!(
            asked["structuredContent"]["from"],
            format!("{}:1", native("shop/checkout.config.toml")).as_str()
        );
        for (args, says) in [
            (json!({ "path": "nope" }), "the config has no `nope`"),
            (
                json!({ "path": "max_items.x" }),
                "the config has no `max_items.x`",
            ),
            (
                json!({ "path": "max_items", "layer": "prod" }),
                "is not a layer",
            ),
        ] {
            let mut call = json!({ "app": app, "name": "checkout", "layer": "base" });
            call.as_object_mut()
                .unwrap()
                .extend(args.as_object().unwrap().clone());
            let refused = server.call("config_ask", call).await;
            assert_eq!(refused["isError"], true, "{refused}");
            let said = refused["content"][0]["text"].as_str().unwrap();
            assert!(said.contains(says), "{said}");
        }
    }

    #[test]
    fn a_config_field_schema_is_found_by_its_path() {
        let schema = json!({
            "type": "object",
            "properties": {
                "promo": { "$ref": "#/$defs/Promo", "description": "The promotion." },
                "rules": { "type": "array", "items": { "$ref": "#/$defs/Rule" } },
                "limits": { "type": "object", "additionalProperties": { "type": "integer" } },
                "key": { "x-encore-secret": "Key" }
            },
            "$defs": {
                "Promo": { "anyOf": [{ "type": "object", "properties": { "code": { "type": "string" } } }, { "type": "null" }] },
                "Rule": { "oneOf": [
                    { "type": "object", "properties": { "kind": { "const": "a" } } },
                    { "type": "object", "properties": { "kind": { "const": "b" }, "max": { "type": "number" } } }
                ] }
            }
        });
        let at = |path: &str| {
            config::field_schema(
                &schema,
                &encore_appconfig::files::edit::path(path).unwrap(),
                None,
            )
        };
        let promo = at("promo").unwrap();
        assert_eq!(promo["type"], "object");
        assert_eq!(promo["description"], "The promotion.");
        assert_eq!(at("promo.code").unwrap()["type"], "string");
        assert_eq!(at("rules[0].max").unwrap()["type"], "number");
        assert_eq!(at("limits.anything").unwrap()["type"], "integer");
        assert_eq!(at("key").unwrap()["x-encore-secret"], "Key");
        assert_eq!(
            at("promo.nope").unwrap_err(),
            "the config has no `promo.nope`"
        );

        // A value of several shapes is in the one it has now.
        let now = json!({ "rules": [{ "kind": "a" }, { "kind": "b", "max": 2 }] });
        let at_now = |path: &str| {
            config::field_schema(
                &schema,
                &encore_appconfig::files::edit::path(path).unwrap(),
                Some(&now),
            )
        };
        assert_eq!(at_now("rules[1].max").unwrap()["type"], "number");
        assert_eq!(
            at_now("rules[0].max").unwrap_err(),
            "`rules[0]` is the shape with `kind` = \"a\" now, which has no `max`: change that \
             first, or set the whole of `rules[0]`"
        );
        // One not there yet takes the first shape with the key.
        assert_eq!(at_now("rules[2].max").unwrap()["type"], "number");
    }

    #[tokio::test]
    async fn the_env_tools_set_and_ask_for_a_variable() {
        let server = Server::new().await;
        let root = Path::new(&server.root);
        std::fs::create_dir_all(root.join("billing")).unwrap();
        std::fs::write(
            root.join("billing/encore.service.json"),
            r#"{ "name": "billing", "lang": "typescript", "dev": { "cmd": ["true"] } }"#,
        )
        .unwrap();
        std::fs::write(root.join(".env"), "# the app's\nREGION=eu\n").unwrap();
        let app = server.root.clone();
        let text = |result: &Value| {
            assert_ne!(result["isError"], true, "{result}");
            result["content"][0]["text"].as_str().unwrap().to_string()
        };

        let set = text(
            &server
                .call(
                    "env_set",
                    json!({ "app": app, "name": "REGION", "file": ".env", "value": "us east" }),
                )
                .await,
        );
        assert!(
            set.starts_with("replaced REGION in .env, for every service"),
            "{set}"
        );
        assert_eq!(
            std::fs::read_to_string(root.join(".env")).unwrap(),
            "# the app's\nREGION='us east'\n"
        );
        let set = text(
            &server
                .call(
                    "env_set",
                    json!({ "app": app, "name": "ACCOUNT", "file": ".env.local", "service": "billing", "value": "acct_1" }),
                )
                .await,
        );
        assert!(
            set.starts_with(&format!(
                "set ACCOUNT in {} (a new file), for service billing",
                native("billing/.env.local")
            )),
            "{set}"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("billing/.env.local")).unwrap(),
            "ACCOUNT=acct_1\n"
        );

        // Asked for, the form is told where it goes and whether it is set,
        // never what to.
        let asked = server
            .call(
                "env_ask",
                json!({ "app": app, "name": "REGION", "file": ".env.local", "service": "billing" }),
            )
            .await;
        assert!(text(&asked).contains("set it with env_set"), "{asked}");
        let data = &asked["structuredContent"];
        assert_eq!(data["view"], "env");
        assert_eq!(data["file"], native("billing/.env.local").as_str());
        assert_eq!(data["local"], true);
        assert_eq!(data["here"], false);
        assert_eq!(data["elsewhere"], true);
        assert!(!asked.to_string().contains("us east"), "{asked}");

        for (args, says) in [
            (
                json!({ "name": "PORT", "file": ".env" }),
                "Encore sets PORT",
            ),
            (
                json!({ "name": "1X", "file": ".env" }),
                "not a variable name",
            ),
            (
                json!({ "name": "X", "file": ".envrc" }),
                "it is \".env\" or \".env.local\"",
            ),
            (
                json!({ "name": "X", "file": ".env", "service": "nope" }),
                "no service nope",
            ),
        ] {
            let mut call = json!({ "app": app, "value": "v" });
            call.as_object_mut()
                .unwrap()
                .extend(args.as_object().unwrap().clone());
            let refused = server.call("env_set", call).await;
            assert_eq!(refused["isError"], true, "{refused}");
            let said = refused["content"][0]["text"].as_str().unwrap();
            assert!(said.contains(says), "{said}");
        }
    }

    #[tokio::test]
    async fn a_pubsub_message_to_an_ordered_topic_without_a_key_is_refused() {
        let server = Server::new().await;
        let root = Path::new(&server.root);
        let svc = root.join("users");
        std::fs::create_dir_all(&svc).unwrap();
        std::fs::write(
            svc.join("encore.service.json"),
            r#"{ "name": "users", "lang": "typescript", "dev": { "cmd": ["true"] } }"#,
        )
        .unwrap();
        std::fs::write(
            svc.join("api.ts"),
            "import { OrderedTopic } from \"@encore.dev/sdk/pubsub\";\n\
             export const signups = new OrderedTopic<{ id: string }>(\"signups\", \
             { deliveryGuarantee: \"at-least-once\" });\n",
        )
        .unwrap();
        // What the daemon keeps of the app outside it, by its key.
        struct Kept(Vec<PathBuf>);
        impl Drop for Kept {
            fn drop(&mut self) {
                for dir in &self.0 {
                    let _ = std::fs::remove_dir_all(dir);
                }
            }
        }
        let cluster = crate::daemon::run::namespace::cluster_id_with_namespace(root, None);
        let key_dir = |dir: PathBuf| dir.parent().map(Path::to_path_buf);
        let _kept = Kept(
            [
                key_dir(crate::daemon::infra::pubsub::data_dir(&cluster)),
                crate::daemon::run::resources::trace_db_path_for(&cluster)
                    .parent()
                    .and_then(|dir| key_dir(dir.to_path_buf())),
            ]
            .into_iter()
            .flatten()
            .collect(),
        );

        let app = server.root.clone();
        // Not even with the key as an attribute. An empty key is none, as
        // any empty argument is.
        for key in [Value::Null, json!("")] {
            let publish = json!({
                "app": app,
                "topic": "signups",
                "message": { "id": "u1" },
                "attributes": { "region": "eu" },
                "ordering_key": key,
            });
            let refused = server.call("pubsub_publish", publish).await;
            assert_eq!(refused["isError"], true, "{refused}");
            let said = refused["content"][0]["text"].as_str().unwrap();
            assert!(said.contains("needs an ordering key"), "{said}");
        }
    }

    /// What an app's test session recorded is stored apart, and read with
    /// `test_session`: never as what the app did otherwise.
    #[tokio::test]
    async fn a_test_session_s_telemetry_is_read_when_asked_for() {
        let server = Server::new().await;
        let root = Path::new(&server.root);
        let cluster = crate::daemon::run::namespace::cluster_id_with_namespace(root, None);
        let db = crate::daemon::run::resources::test_trace_db_path(&cluster);
        // The store's directory is the app's, by its key: gone with the test.
        struct Kept(Option<PathBuf>);
        impl Drop for Kept {
            fn drop(&mut self) {
                if let Some(dir) = &self.0 {
                    let _ = std::fs::remove_dir_all(dir);
                }
            }
        }
        let _kept = Kept(db.parent().and_then(Path::parent).map(Path::to_path_buf));
        let store = crate::daemon::trace::TraceStore::open(&db).await.unwrap();
        let checkout = workspace::WorkspaceId::resolve(root).worktree;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let messages = [
            pb::run_message::Msg::Started(pb::RunStarted::default()),
            pb::run_message::Msg::Log(pb::RunLog {
                service: "billing".into(),
                level: pb::RunLogLevel::Info as i32,
                message: "charged for a test".into(),
                ..Default::default()
            }),
        ];
        let rows: Vec<_> = messages
            .into_iter()
            .enumerate()
            .filter_map(|(i, msg)| {
                let msg = pb::RunMessage {
                    ts_unix_ms: now + i as u64,
                    msg: Some(msg),
                };
                workspace::codec::encode(&msg, &checkout, "")
            })
            .collect();
        store.append_logs(&rows).unwrap();

        let logs = |arguments: Value| async {
            let answer = server.call("logs", arguments).await;
            answer["content"][0]["text"].as_str().unwrap().to_string()
        };
        let app = server.root.clone();
        let of_tests = logs(json!({ "app": app, "test_session": true })).await;
        assert!(of_tests.contains("charged for a test"), "{of_tests}");
        // The app's own session has recorded nothing.
        let of_the_app = logs(json!({ "app": app })).await;
        assert!(of_the_app.contains("no runs are recorded"), "{of_the_app}");

        // Every tool that reads telemetry takes it, and no other.
        for tool in tools() {
            let name = tool["name"].as_str().unwrap();
            let reads = [
                "logs",
                "traces_list",
                "traces_get",
                "metrics_list",
                "metrics_get",
                "attributes_list",
                "attributes_get",
                "propagation",
            ]
            .contains(&name);
            let takes = !tool["inputSchema"]["properties"]["test_session"].is_null();
            assert_eq!(takes, reads, "{name}");
        }
    }

    /// The propagation reports of the app's latest session are what
    /// `propagation` lists and what `logs` reads with that kind, whether or
    /// not the app is open.
    #[tokio::test]
    async fn propagation_reports_are_listed_and_read() {
        let server = Server::new().await;
        let root = Path::new(&server.root);
        let cluster = crate::daemon::run::namespace::cluster_id_with_namespace(root, None);
        let db = crate::daemon::run::resources::trace_db_path_for(&cluster);
        // The store's directory is the app's, by its key: gone with the test.
        struct Kept(Option<PathBuf>);
        impl Drop for Kept {
            fn drop(&mut self) {
                if let Some(dir) = &self.0 {
                    let _ = std::fs::remove_dir_all(dir);
                }
            }
        }
        let _kept = Kept(db.parent().and_then(Path::parent).map(Path::to_path_buf));
        let store = crate::daemon::trace::TraceStore::open(&db).await.unwrap();
        let checkout = workspace::WorkspaceId::resolve(root).worktree;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let report = |callee: &str, count| {
            pb::run_message::Msg::Propagation(pb::RunPropagation {
                verdict: "context_dropped".into(),
                callee: callee.into(),
                caller: "api:orders.Pay".into(),
                method: "POST".into(),
                path: "/charge".into(),
                trace_id: "4f2a91c0000000000000000000000001".into(),
                count,
            })
        };
        let messages = [
            pb::run_message::Msg::Started(pb::RunStarted::default()),
            // The session before: not the latest's.
            report("users", 1),
            pb::run_message::Msg::Started(pb::RunStarted::default()),
            report("billing", 1),
            pb::run_message::Msg::Log(pb::RunLog {
                service: "billing".into(),
                level: pb::RunLogLevel::Info as i32,
                message: "charged".into(),
                ..Default::default()
            }),
            report("billing", 4),
        ];
        let rows: Vec<_> = messages
            .into_iter()
            .enumerate()
            .filter_map(|(i, msg)| {
                let msg = pb::RunMessage {
                    ts_unix_ms: now + i as u64,
                    msg: Some(msg),
                };
                workspace::codec::encode(&msg, &checkout, "")
            })
            .collect();
        store.append_logs(&rows).unwrap();

        let text = |answer: Value| {
            assert_eq!(answer["isError"], false, "{answer}");
            answer["content"][0]["text"].as_str().unwrap().to_string()
        };
        let app = server.root.clone();
        let listed = text(server.call("propagation", json!({ "app": app })).await);
        assert!(
            listed.starts_with(
                "In session 0, 1 call(s) between services lost their request's context, 5 \
                 time(s) in all:\n\n- context_dropped: billing POST /charge, from api:orders.Pay\n"
            ),
            "{listed}"
        );
        assert!(
            listed.contains("Fix: route service-to-service calls"),
            "{listed}"
        );
        let before = text(
            server
                .call("propagation", json!({ "app": app, "session": 1 }))
                .await,
        );
        assert!(before.contains("- context_dropped: users POST"), "{before}");
        let other = text(
            server
                .call("propagation", json!({ "app": app, "verdict": "untraced" }))
                .await,
        );
        assert!(
            other.starts_with("nothing matches: session 0 has 2"),
            "{other}"
        );
        let refused = server
            .call(
                "propagation",
                json!({ "app": app, "verdict": "propagated" }),
            )
            .await;
        assert_eq!(refused["isError"], true, "{refused}");

        // Read as a kind of its own: the reports, and not the line between
        // them.
        let read = text(
            server
                .call(
                    "logs",
                    json!({ "app": app, "after": 0, "kinds": ["propagation"] }),
                )
                .await,
        );
        assert!(read.contains("billing"), "{read}");
        assert!(read.contains("context_dropped"), "{read}");
        assert!(!read.contains("charged"), "{read}");
    }

    /// `cron_set` takes the override as the one field its schema requires,
    /// and refuses a call without it, or with a value it does not list.
    #[tokio::test]
    async fn cron_set_takes_the_override_its_schema_requires() {
        let cron_set = tools()
            .into_iter()
            .find(|t| t["name"] == "cron_set")
            .unwrap();
        let schema = &cron_set["inputSchema"];
        assert_eq!(schema["required"], json!(["app", "job", "run_locally"]));
        assert_eq!(
            schema["properties"]["run_locally"]["enum"],
            json!(["on", "off", "declared"])
        );

        let server = Server::new().await;
        let said = |answer: &Value| answer["content"][0]["text"].as_str().unwrap().to_string();
        let app = server.root.clone();
        for args in [
            json!({ "app": app, "job": "digest" }),
            json!({ "app": app, "job": "digest", "run_locally": true }),
            json!({ "app": app, "job": "digest", "run_locally": "maybe" }),
        ] {
            let refused = server.call("cron_set", args.clone()).await;
            assert_eq!(refused["isError"], true, "{args}: {refused}");
            assert!(
                said(&refused).contains("`run_locally` is required"),
                "{args}: {refused}"
            );
        }
    }

    #[tokio::test]
    async fn what_takes_serving_is_refused_with_the_errors_of_an_app_that_does_not_parse() {
        let server = Server::new().await;
        let said = |answer: &Value| answer["content"][0]["text"].as_str().unwrap().to_string();
        let app = server.root.clone();
        let svc = Path::new(&app).join("users");
        std::fs::create_dir_all(&svc).unwrap();
        std::fs::write(
            svc.join("encore.service.json"),
            r#"{ "name": "users", "lang": "typescript",
                "dev": { "cmd": ["true"] } }"#,
        )
        .unwrap();
        // The same bucket twice: an error the parser reports.
        std::fs::write(
            svc.join("api.ts"),
            "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
             export const a = new Bucket(\"avatars\");\n\
             export const b = new Bucket(\"avatars\");\n",
        )
        .unwrap();

        for (tool, args) in [
            ("rebuild", json!({ "app": app })),
            ("cron_trigger", json!({ "app": app, "job": "nightly" })),
        ] {
            let refused = server.call(tool, args).await;
            assert_eq!(refused["isError"], true, "{tool}: {refused}");
            assert!(
                said(&refused).contains("already defined"),
                "{tool}: {refused}"
            );
        }
        // What is wrong is there to read, and the app is still open.
        let status = server.call("status", json!({ "app": app })).await;
        assert_ne!(status["isError"], true, "{status}");
        assert!(said(&status).contains("already defined"), "{status}");

        let workspace = server.daemon.workspaces.get(Path::new(&app)).unwrap();
        workspace.stop().await;
    }

    /// Turned off for the user, the bug report tools aren't listed, nor
    /// spoken of in the instructions.
    #[test]
    fn turned_off_there_are_no_bug_report_tools() {
        let names = |tools: Vec<Value>| -> Vec<String> {
            tools
                .iter()
                .map(|t| t["name"].as_str().unwrap().to_string())
                .collect()
        };
        let on = names(with_bug_reports(tools(), true));
        assert!(on.contains(&"bug_report".to_string()) && on.contains(&"bug_reports".to_string()));
        let off = names(with_bug_reports(tools(), false));
        assert!(!off.iter().any(|n| n.starts_with("bug_report")), "{off:?}");
        assert_eq!(off.len(), on.len() - 2);

        // The paragraph left out is the one in the instructions.
        assert!(INSTRUCTIONS.contains(BUG_REPORT_INSTRUCTIONS));
        assert_eq!(instructions_with_bug_reports(true), INSTRUCTIONS);
        assert!(!instructions_with_bug_reports(false).contains("bug_report"));
    }

    /// An app whose settings turn bug reports off has none filed about it,
    /// and `status` tells nothing of its reports.
    #[tokio::test]
    async fn an_app_can_turn_bug_reports_off() {
        use encore_platform::bug_reports::{Filed, Report, ReportStatus};

        let server = Server::new().await;
        let said = |answer: &Value| answer["content"][0]["text"].as_str().unwrap().to_string();
        let app = server.root.clone();
        std::fs::create_dir_all(Path::new(&app).join(".encore")).unwrap();
        std::fs::write(
            Path::new(&app).join(".encore/settings.toml"),
            "[bug-reports]\nenabled = false\n",
        )
        .unwrap();

        let filed = server
            .call(
                "bug_report",
                json!({ "app": app, "title": "t", "description": "d" }),
            )
            .await;
        assert_eq!(filed["isError"], true, "{filed}");
        assert!(said(&filed).contains("turned off"), "{filed}");

        // A report about it from before, since fixed, isn't told of.
        let reports = server.api.bug_reports().unwrap().clone();
        let earlier: Filed = serde_json::from_value(json!({
            "id": "bug_1", "kind": "bug", "status": "open", "authenticated": false
        }))
        .unwrap();
        reports
            .record(&earlier, &Report::default(), &app, "2.0.0")
            .unwrap();
        let released: ReportStatus = serde_json::from_value(json!({
            "id": "bug_1", "kind": "bug", "title": "t", "status": "released"
        }))
        .unwrap();
        reports.apply(&["bug_1".to_string()], &[released]).unwrap();
        // One about no app, also fixed, is still told of: the app turned
        // off only its own.
        let elsewhere: Filed = serde_json::from_value(json!({
            "id": "bug_2", "kind": "bug", "status": "open", "authenticated": false
        }))
        .unwrap();
        reports
            .record(&elsewhere, &Report::default(), "", "2.0.0")
            .unwrap();
        let released: ReportStatus = serde_json::from_value(json!({
            "id": "bug_2", "kind": "bug", "title": "t", "status": "released"
        }))
        .unwrap();
        reports.apply(&["bug_2".to_string()], &[released]).unwrap();
        let status = server.call("status", json!({ "app": app })).await;
        assert!(!said(&status).contains("bug_1"), "{status}");
        assert!(said(&status).contains("bug_2"), "{status}");
    }

    /// `status` tells of a bug report filed about the app once it is fixed,
    /// once, and says to upgrade when the fix is in a newer Encore.
    #[tokio::test]
    async fn status_tells_of_a_fixed_bug_report_once() {
        use encore_platform::bug_reports::{Filed, Report, ReportStatus};

        let server = Server::new().await;
        let said = |answer: &Value| answer["content"][0]["text"].as_str().unwrap().to_string();
        let app = server.root.clone();
        let reports = server.api.bug_reports().unwrap().clone();
        let filed: Filed = serde_json::from_value(json!({
            "id": "bug_1", "kind": "bug", "status": "open", "authenticated": false
        }))
        .unwrap();
        let report = Report {
            title: "It breaks".into(),
            ..Report::default()
        };
        reports.record(&filed, &report, &app, "2.0.0").unwrap();

        // Open is no news.
        let status = server.call("status", json!({ "app": app })).await;
        assert!(!said(&status).contains("bug_1"), "{status}");

        std::thread::sleep(std::time::Duration::from_millis(2));
        let released: ReportStatus = serde_json::from_value(json!({
            "id": "bug_1", "kind": "bug", "title": "It breaks", "status": "released",
            "fixed_in_version": "v99.0.0"
        }))
        .unwrap();
        reports.apply(&["bug_1".to_string()], &[released]).unwrap();

        let status = server.call("status", json!({ "app": app })).await;
        assert!(
            said(&status).contains("fixed in Encore v99.0.0"),
            "{status}"
        );
        assert!(said(&status).contains("encore version upgrade"), "{status}");
        // Told once.
        let status = server.call("status", json!({ "app": app })).await;
        assert!(!said(&status).contains("bug_1"), "{status}");
        // `bug_reports` still lists it.
        let listed = server.call("bug_reports", json!({})).await;
        assert!(
            said(&listed).contains("fixed in Encore v99.0.0"),
            "{listed}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn call_rebuild_and_eager_open_serve_the_source_just_written() {
        let server = Server::new().await;
        let app = server.root.as_str();
        let svc = Path::new(app).join("users");
        std::fs::create_dir(&svc).unwrap();
        std::fs::write(
            svc.join("encore.service.json"),
            r#"{"name":"users","lang":"typescript","dev":{"cmd":["python3","server.py"]}}"#,
        )
        .unwrap();
        std::fs::write(
            svc.join("server.py"),
            r#"import http.server, os, pathlib
revision = pathlib.Path("revision.ts").read_bytes()
class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(revision)
http.server.ThreadingHTTPServer(("127.0.0.1", int(os.environ["PORT"])), Handler).serve_forever()
"#,
        )
        .unwrap();
        let edit = |revision| {
            std::fs::write(
                svc.join("revision.ts"),
                format!("export const value = '{revision}';"),
            )
            .unwrap()
        };
        let open = || {
            server.call(
                "sessions_open",
                json!({"app":app,"services":"users","live_reload":false}),
            )
        };
        let call = |rebuild| {
            server.call(
                "call",
                json!({"app":app,"service":"users","path":"/","rebuild":rebuild}),
            )
        };
        let contains = |reply: Value, needle: &str| {
            assert_ne!(reply["isError"], true, "{reply}");
            assert!(
                reply["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .contains(needle),
                "{reply}"
            );
        };
        edit("first");
        contains(open().await, "started: users");
        contains(call(false).await, "'first'");
        edit("second");
        contains(call(true).await, "'second'");
        edit("third");
        contains(
            server.call("rebuild", json!({"app":app})).await,
            "rebuilt: users",
        );
        contains(call(false).await, "'third'");
        edit("fourth");
        contains(open().await, "started: users");
        contains(call(false).await, "'fourth'");
        server
            .daemon
            .workspaces
            .get(Path::new(app))
            .unwrap()
            .stop()
            .await;
        edit("fifth");
        contains(open().await, "started: users");
        contains(call(false).await, "'fifth'");
        server
            .daemon
            .workspaces
            .get(Path::new(app))
            .unwrap()
            .stop()
            .await;
    }

    #[test]
    fn cold_call_keeps_failed_builds_and_application_output() {
        use encore_run_model::Stamped;
        use encore_run_model::event::{OutputChunk, RunEvent, ServiceState, UnitKind, UnitState};
        let output = |unit: &str, build, line: &str| {
            RunEvent::Output(OutputChunk {
                unit: unit.into(),
                line: line.into(),
                is_stderr: true,
                build,
                notice: false,
            })
        };
        let state =
            |name, state| RunEvent::ServiceState(ServiceState::new(name, UnitKind::Service, state));
        let mut events: Vec<_> = [
            state("api", UnitState::Building),
            output("api", true, "previous failure"),
            state("api", UnitState::Failed),
            state("api", UnitState::Building),
            output("api", true, "Compiling crates"),
            output("other", true, "unfinished build"),
            state("api", UnitState::Starting),
            output("api", false, "request output"),
            state("api", UnitState::Active),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, event)| Stamped {
            ts_ms: i as u64,
            event,
        })
        .collect();
        fold_successful_builds(&mut events);
        let lines: Vec<_> = events
            .iter()
            .filter_map(|s| match &s.event {
                RunEvent::Output(o) => Some(o.line.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            lines,
            ["previous failure", "unfinished build", "request output"]
        );
        let rendered = rendered(
            &events,
            &crate::run_log::Query {
                all: true,
                ..Default::default()
            },
        );
        assert!(rendered.contains("build 3ms"), "{rendered}");
    }

    /// `sessions_open` opens the app's session, as `encore run` does, and
    /// says where it serves; called again it finds it open, and `replace`
    /// opens a new one.
    #[tokio::test]
    async fn sessions_open_serves_the_app_and_replace_opens_a_new_session() {
        let server = Server::new().await;
        let said = |answer: &Value| answer["content"][0]["text"].as_str().unwrap().to_string();
        let app = server.root.clone();
        let svc = Path::new(&app).join("users");
        std::fs::create_dir_all(&svc).unwrap();
        std::fs::write(
            svc.join("encore.service.json"),
            r#"{ "name": "users", "lang": "typescript",
                "dev": { "cmd": ["true"] } }"#,
        )
        .unwrap();

        // A read opens nothing (workspace ADR 0010).
        let status = server.call("status", json!({ "app": app })).await;
        assert!(said(&status).contains("`sessions_open`"), "{status}");
        assert!(server.daemon.workspaces.get(Path::new(&app)).is_none());

        let opened = server.call("sessions_open", json!({ "app": app })).await;
        assert_ne!(opened["isError"], true, "{opened}");
        let first = server.daemon.workspaces.get(Path::new(&app)).unwrap();
        assert!(
            said(&opened).starts_with(&format!("opened session {}", first.session)),
            "{opened}"
        );
        assert!(said(&opened).contains("users"), "{opened}");

        let again = server.call("sessions_open", json!({ "app": app })).await;
        assert!(
            said(&again).starts_with(&format!("session {} was already open", first.session)),
            "{again}"
        );

        let replaced = server
            .call("sessions_open", json!({ "app": app, "replace": true }))
            .await;
        assert_ne!(replaced["isError"], true, "{replaced}");
        let second = server.daemon.workspaces.get(Path::new(&app)).unwrap();
        assert_ne!(second.session, first.session);
        assert!(
            said(&replaced).starts_with(&format!("opened session {}", second.session)),
            "{replaced}"
        );
        second.stop().await;
    }

    /// `sessions_open` starts the services `services` selects and waits for
    /// each, saying which failed; a name the app has none of starts nothing.
    /// `services_stop` stops them, in a session that is open.
    #[tokio::test]
    async fn sessions_open_starts_services_and_services_stop_stops_them() {
        let server = Server::new().await;
        let said = |answer: &Value| answer["content"][0]["text"].as_str().unwrap().to_string();
        let app = server.root.clone();
        let svc = Path::new(&app).join("users");
        std::fs::create_dir_all(&svc).unwrap();
        // Exits at once: it never accepts a connection.
        std::fs::write(
            svc.join("encore.service.json"),
            r#"{ "name": "users", "lang": "typescript",
                "dev": { "cmd": ["true"] } }"#,
        )
        .unwrap();

        let stop = server
            .call("services_stop", json!({ "app": app, "services": "users" }))
            .await;
        assert_eq!(stop["isError"], true, "{stop}");
        assert!(said(&stop).contains("no session is open"), "{stop}");

        let unknown = server
            .call("sessions_open", json!({ "app": app, "services": "nope" }))
            .await;
        assert_eq!(unknown["isError"], true, "{unknown}");
        assert!(said(&unknown).contains("started nothing"), "{unknown}");
        let frontend = server
            .call("sessions_open", json!({ "app": app, "frontends": ["web"] }))
            .await;
        assert_eq!(frontend["isError"], true, "{frontend}");
        assert!(
            said(&frontend).contains("frontend \"web\" not found"),
            "{frontend}"
        );

        let started = server
            .call("sessions_open", json!({ "app": app, "services": "all()" }))
            .await;
        assert_eq!(started["isError"], true, "{started}");
        assert!(
            said(&started).contains("failed to start users"),
            "{started}"
        );

        let stopped = server
            .call("services_stop", json!({ "app": app, "services": "users" }))
            .await;
        assert_ne!(stopped["isError"], true, "{stopped}");
        assert!(said(&stopped).starts_with("stopped: users"), "{stopped}");
        let nothing = server.call("services_stop", json!({ "app": app })).await;
        assert_eq!(nothing["isError"], true, "{nothing}");

        server
            .daemon
            .workspaces
            .get(Path::new(&app))
            .unwrap()
            .stop()
            .await;
    }

    #[tokio::test]
    async fn a_saved_validation_without_a_live_run_does_not_keep_the_view_polling() {
        let server = Server::new().await;
        let id = "vabc1234";
        let dir = crate::daemon::validate::run_dir(Path::new(&server.root), id).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        for state in ["preparing", "running", "passed"] {
            let report = json!({
                "id": id, "app": server.root, "lang": "go", "suite": "suite",
                "file": "", "state": state, "started_unix_ms": 1, "tests": []
            });
            std::fs::write(dir.join("result.json"), report.to_string()).unwrap();
            let result = server
                .call(
                    "validation_get",
                    json!({"app": server.root, "id": id, "wait_seconds": 20}),
                )
                .await;
            assert_eq!(result["isError"], false, "{result}");
            let data = &result["structuredContent"];
            assert_eq!(data["id"], id);
            assert!(data.get("next").is_none());
            if state == "passed" {
                assert_eq!(data["state"], state);
            } else {
                assert_eq!(data["state"], "error");
                assert!(data.get("ended_unix_ms").is_none());
                let message = data["problems"].as_str().unwrap();
                assert!(
                    message.contains(state) && message.contains("unknown"),
                    "{message}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_host_that_shows_apps_finds_each_tools_view() {
        let server = Server::new().await;
        let (_, _, body) = server.modern("server/discover", Value::Null, |_| {}).await;
        let capabilities = &parsed(&body)["result"]["capabilities"];
        assert!(capabilities["extensions"][apps::EXTENSION].is_object());
        assert!(capabilities["resources"].is_object());

        // The tools that have a view say which.
        let (_, _, body) = server.modern("tools/list", Value::Null, |_| {}).await;
        let tools = parsed(&body)["result"]["tools"].clone();
        let view_of = |name: &str| {
            tools
                .as_array()
                .unwrap()
                .iter()
                .find(|tool| tool["name"] == name)
                .unwrap()["_meta"]["ui"]["resourceUri"]
                .clone()
        };
        assert_eq!(view_of("traces_list"), apps::TRACE);
        assert_eq!(view_of("traces_get"), apps::TRACE);
        assert_eq!(view_of("metrics_list"), apps::METRICS);
        assert_eq!(view_of("metrics_get"), apps::METRICS);
        assert_eq!(view_of("secrets_list"), apps::SECRETS);
        assert_eq!(view_of("config_ask"), apps::ASK);
        assert_eq!(view_of("env_ask"), apps::ASK);
        assert_eq!(view_of("validate"), apps::VALIDATION);
        assert_eq!(view_of("validation_get"), apps::VALIDATION);
        assert_eq!(view_of("validation_recording"), apps::VALIDATION);
        assert!(view_of("status").is_null());
        // A recording is for the view alone.
        let recording = tools
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "validation_recording")
            .unwrap();
        assert_eq!(recording["_meta"]["ui"]["visibility"], json!(["app"]));

        // Each is a resource, read as a page.
        let (_, _, body) = server.modern("resources/list", Value::Null, |_| {}).await;
        let listed = parsed(&body)["result"]["resources"].clone();
        let mut uris: Vec<&str> = listed
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["uri"].as_str().unwrap())
            .collect();
        uris.sort();
        assert_eq!(
            uris,
            [
                server.uri.as_str(),
                apps::ASK,
                apps::METRICS,
                apps::SECRETS,
                apps::TRACE,
                apps::VALIDATION
            ]
        );
        for uri in [
            apps::TRACE,
            apps::METRICS,
            apps::SECRETS,
            apps::VALIDATION,
            apps::ASK,
        ] {
            let content = &server.read(uri).await["result"]["contents"][0];
            assert_eq!(content["mimeType"], "text/html;profile=mcp-app");
            assert!(
                content["text"]
                    .as_str()
                    .unwrap()
                    .starts_with("<!doctype html>")
            );
        }
        // Not one there is, as the current revision says so.
        let missing = server.read("ui://encore/nope").await;
        assert_eq!(missing["error"]["code"], INVALID_PARAMS);
    }

    #[tokio::test]
    async fn a_workspace_reads_as_its_state() {
        let server = Server::new().await;
        let read = server.read(&server.uri).await;
        let result = &read["result"];
        // It changes as the workspace does: kept by no one.
        assert_eq!(result["ttlMs"], 0);
        assert_eq!(result["cacheScope"], "private");
        let content = &result["contents"][0];
        assert_eq!(content["uri"], server.uri.as_str());
        assert_eq!(content["mimeType"], "application/json");
        let state = parsed(content["text"].as_str().unwrap());
        assert_eq!(state["appRoot"], server.root.as_str());
        assert_eq!(state["workspace"], "default");
        // Nothing running, and nothing of what changes on its own.
        assert!(state.get("open").is_none(), "{state}");
        assert!(state.get("cursor").is_none(), "{state}");

        // Every workspace is one, whether the registry has it listed or not.
        let (_, _, body) = server
            .modern("resources/templates/list", Value::Null, |_| {})
            .await;
        assert_eq!(
            parsed(&body)["result"]["resourceTemplates"][0]["uriTemplate"],
            notify::TEMPLATE
        );
        // An app this machine has not seen is none.
        let unknown = notify::uri("nope", "default");
        assert_eq!(server.read(&unknown).await["error"]["code"], INVALID_PARAMS);
    }

    #[tokio::test]
    async fn a_tool_call_streams_its_result() {
        let server = Server::new().await;
        let call = json!({ "name": "job", "arguments": { "id": "test-404" } });
        let (status, content_type, body) = server.modern("tools/call", call, |_| {}).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(content_type, "text/event-stream");
        let data = body
            .lines()
            .find_map(|line| line.strip_prefix("data: "))
            .unwrap_or_else(|| panic!("no event in {body:?}"));
        let message = parsed(data);
        assert_eq!(message["id"], 1);
        let result = &message["result"];
        assert_eq!(result["resultType"], "complete");
        // A tool that fails says so to the agent, as an answer.
        assert_eq!(result["isError"], true);
        assert!(
            result["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("there is no job")
        );

        // A tool that does not exist is the request's mistake.
        let (status, _, body) = server
            .modern("tools/call", json!({ "name": "nope" }), |_| {})
            .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(parsed(&body)["error"]["code"], INVALID_PARAMS);
    }

    #[tokio::test]
    async fn a_client_that_closes_the_stream_cancels_the_call() {
        /// Says when it is dropped: when the work it is part of is.
        struct Dropped(Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for Dropped {
            fn drop(&mut self) {
                let _ = self.0.take().map(|tx| tx.send(()));
            }
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        let guard = Dropped(Some(tx));
        let response = streamed(json!(1), async move {
            let _guard = guard;
            std::future::pending::<Value>().await
        });
        drop(response);
        tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .expect("the work was dropped")
            .unwrap();
    }

    /// The events of an event stream that does not end, parsed, each time
    /// one comes: the comments that keep it alive are skipped.
    struct Events {
        body: axum::body::BodyDataStream,
        read: String,
    }

    impl Events {
        fn of(response: Response) -> Self {
            Self {
                body: response.into_body().into_data_stream(),
                read: String::new(),
            }
        }

        /// The next event, within `within`.
        async fn next(&mut self, within: Duration) -> Value {
            use tokio_stream::StreamExt as _;
            loop {
                if let Some(end) = self.read.find("\n\n") {
                    let event: String = self.read.drain(..end + 2).collect();
                    if let Some(data) = event.lines().find_map(|l| l.strip_prefix("data: ")) {
                        return parsed(data);
                    }
                    continue;
                }
                let chunk = tokio::time::timeout(within, self.body.next())
                    .await
                    .expect("an event in time")
                    .expect("the stream goes on")
                    .unwrap();
                self.read.push_str(&String::from_utf8_lossy(&chunk));
            }
        }
    }

    #[tokio::test]
    async fn a_client_listening_to_a_workspace_is_told_when_it_changes() {
        let server = Server::new().await;
        let unknown = notify::uri("nope", "default");
        let params = json!({
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": MODERN,
                "io.modelcontextprotocol/clientCapabilities": {},
            },
            "notifications": {
                "toolsListChanged": true,
                "resourceSubscriptions": [server.uri, apps::TRACE, unknown, server.uri],
            },
        });
        let body = json!({ "jsonrpc": "2.0", "id": 7, "method": "subscriptions/listen", "params": params });
        let headers = [
            ("mcp-protocol-version", MODERN),
            ("mcp-method", "subscriptions/listen"),
        ];
        let response = server
            .request(Method::POST, &server.path, &headers, body)
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/event-stream"
        );
        let mut events = Events::of(response);
        let first = events.next(Duration::from_secs(5)).await;
        assert_eq!(first["method"], "notifications/subscriptions/acknowledged");
        assert_eq!(
            first["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"],
            7
        );
        // The workspace, once, and nothing it does not tell of.
        assert_eq!(
            first["params"]["notifications"],
            json!({ "resourceSubscriptions": [server.uri] })
        );

        // Something happens: a test run starts.
        let telemetry = tempfile::tempdir().unwrap();
        let store = crate::daemon::trace::TraceStore::open(&telemetry.path().join("t.db"))
            .await
            .unwrap();
        let job = pb::Job {
            id: "test-1".into(),
            kind: "test".into(),
            state: "running".into(),
            ..Default::default()
        };
        server
            .daemon
            .jobs
            .record(Path::new(&server.root), store, job);
        let updated = events.next(Duration::from_secs(10)).await;
        assert_eq!(updated["method"], "notifications/resources/updated");
        assert_eq!(updated["params"]["uri"], server.uri.as_str());
        assert_eq!(
            updated["params"]["_meta"]["io.modelcontextprotocol/subscriptionId"],
            7
        );
        // What a read now says is what happened.
        let read = server.read(&server.uri).await;
        let state = parsed(read["result"]["contents"][0]["text"].as_str().unwrap());
        assert_eq!(state["jobs"][0]["id"], "test-1", "{state}");
    }

    #[tokio::test]
    async fn a_client_of_an_earlier_revision_subscribes_in_its_session() {
        let server = Server::new().await;
        let subscribe = json!({ "uri": server.uri });
        // Outside a session there is nothing to keep a subscription in.
        let (_, _, body) = server
            .legacy(None, "resources/subscribe", subscribe.clone())
            .await;
        assert_eq!(parsed(&body)["error"]["code"], INVALID_REQUEST, "{body}");
        let stream = [(header::ACCEPT.as_str(), "text/event-stream")];
        let (status, _, _) = server
            .send(Method::GET, &server.path, &stream, Value::Null)
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let session = server.initialize("old").await;
        let (_, _, body) = server
            .legacy(Some(&session), "resources/subscribe", subscribe)
            .await;
        assert_eq!(parsed(&body)["result"], json!({}), "{body}");
        let unknown = json!({ "uri": notify::uri("nope", "default") });
        let (_, _, body) = server
            .legacy(Some(&session), "resources/subscribe", unknown)
            .await;
        assert_eq!(parsed(&body)["error"]["code"], RESOURCE_NOT_FOUND, "{body}");

        // It hears on a GET, in the session.
        let in_session = [
            (header::ACCEPT.as_str(), "text/event-stream"),
            (sessions::HEADER, session.as_str()),
        ];
        let response = server
            .request(Method::GET, &server.path, &in_session, Value::Null)
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let mut events = Events::of(response);
        let telemetry = tempfile::tempdir().unwrap();
        let store = crate::daemon::trace::TraceStore::open(&telemetry.path().join("t.db"))
            .await
            .unwrap();
        let job = pb::Job {
            id: "test-1".into(),
            ..Default::default()
        };
        server
            .daemon
            .jobs
            .record(Path::new(&server.root), store, job);
        let updated = events.next(Duration::from_secs(10)).await;
        assert_eq!(updated["method"], "notifications/resources/updated");
        assert_eq!(updated["params"]["uri"], server.uri.as_str());

        // Ending the session ends what is in it.
        let ended = [(sessions::HEADER, session.as_str())];
        let (status, _, _) = server
            .send(Method::DELETE, &server.path, &ended, Value::Null)
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _, _) = server
            .legacy(Some(&session), "tools/list", Value::Null)
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn what_the_server_does_not_do_is_said_plainly() {
        let server = Server::new().await;
        let (status, _, body) = server
            .modern("prompts/get", json!({ "name": "x" }), |_| {})
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(parsed(&body)["error"]["code"], METHOD_NOT_FOUND);
        // A GET that does not ask for a stream, and no session to end.
        for method in [Method::GET, Method::DELETE] {
            let (status, _, _) = server.send(method, &server.path, &[], Value::Null).await;
            assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
        }
        // A batch is not a request.
        let batch = json!([{ "jsonrpc": "2.0", "id": 1, "method": "ping" }]);
        let (status, _, _) = server.send(Method::POST, &server.path, &[], batch).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        // A session this server never began, or has forgotten.
        let (status, _, _) = server.legacy(Some("0123"), "tools/list", Value::Null).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        // Which a client of the current revision is not asked about.
        let (status, _, _) = server
            .modern("tools/list", Value::Null, |headers| {
                headers.push((sessions::HEADER, "0123".to_string()))
            })
            .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[test]
    fn call_and_logs_say_how_their_cursors_meet() {
        let tools = tools();
        let description = |name: &str| {
            let tool = tools.iter().find(|t| t["name"] == name).unwrap();
            tool["description"].as_str().unwrap().to_string()
        };
        let call_desc = description("call");
        assert!(
            call_desc.contains("as `after` to `logs`") && call_desc.contains("cursor"),
            "call: {call_desc}"
        );
        let logs_desc = description("logs");
        assert!(
            logs_desc.contains("`after`") && logs_desc.contains("`call`'s cursor"),
            "logs: {logs_desc}"
        );
    }

    #[tokio::test]
    async fn call_requires_either_service_or_gateway() {
        let server = Server::new().await;
        let missing = server
            .call("call", json!({"app": server.root, "path": "/health"}))
            .await;
        assert_eq!(missing["isError"], true, "{missing}");
        assert!(
            missing["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("specify either `gateway` or `service`"),
            "{missing}"
        );

        let both = server
            .call(
                "call",
                json!({"app": server.root, "path": "/health", "gateway": "api", "service": "users"}),
            )
            .await;
        assert_eq!(both["isError"], true, "{both}");
        assert!(
            both["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("not both"),
            "{both}"
        );
    }

    #[tokio::test]
    async fn deleting_a_namespace_requires_an_explicit_name() {
        let server = Server::new().await;
        let reply = server
            .call("namespace_delete", json!({"app":server.root}))
            .await;
        assert_eq!(reply["isError"], true, "{reply}");
        assert!(
            reply["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("specify the namespace")
        );
    }

    #[tokio::test]
    async fn app_link_requires_an_explicit_cloud_app() {
        let server = Server::new().await;
        let reply = server.call("app_link", json!({"app":server.root})).await;
        assert_eq!(reply["isError"], true, "{reply}");
        assert!(
            reply["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("existing Cloud app")
        );
    }

    #[tokio::test]
    async fn build_check_and_deploy_check_mcp_tools() {
        let server = Server::new().await;
        let reply = server
            .call("build_check", json!({ "app": server.root }))
            .await;
        assert!(
            reply["isError"].is_null() || reply["isError"] == false,
            "{reply}"
        );
        let out = reply["content"][0]["text"].as_str().unwrap();
        assert!(out.contains("build check"), "{out}");

        // Unlinked app returns an actionable error pointing to `build_check` / `app_link`.
        let reply = server
            .call("deploy_check", json!({ "app": server.root }))
            .await;
        assert_eq!(reply["isError"], true, "{reply}");
        let err = reply["content"][0]["text"].as_str().unwrap();
        assert!(err.contains("not linked"), "{err}");
        assert!(err.contains("build_check"), "{err}");
    }

    #[tokio::test]
    async fn app_new_creates_the_named_directory() {
        let server = Server::new().await;
        let parent = tempfile::tempdir().unwrap();
        let reply = server
            .call(
                "app_new",
                json!({"app":parent.path().canonicalize().unwrap(),"name":"orders"}),
            )
            .await;
        assert_ne!(reply["isError"], true, "{reply}");
        assert!(parent.path().join("orders/encore.app.json").is_file());
    }

    #[tokio::test]
    async fn app_init_creates_a_checkout_that_metadata_can_open() {
        let server = Server::new().await;
        let new_app = tempfile::tempdir().unwrap();
        let root = new_app.path().canonicalize().unwrap();
        let result = server
            .call("app_init", json!({ "app": root, "name": "orders" }))
            .await;
        assert_ne!(result["isError"], true, "{result}");
        assert!(root.join("encore.app.json").is_file(), "{result}");
        let metadata = server.call("metadata", json!({ "app": root })).await;
        assert!(metadata["content"].is_array(), "{metadata}");
        assert_ne!(metadata["isError"], true, "{metadata}");
    }

    #[tokio::test]
    async fn worktree_resolve_returns_the_registered_checkout() {
        let server = Server::new().await;
        // A linked checkout accepts both its cloud id and its local storage key.
        std::fs::write(
            Path::new(&server.root).join("encore.app.json"),
            r#"{"id":"linked-orders"}"#,
        )
        .unwrap();
        let result = server
            .call(
                "worktree_resolve",
                json!({ "app": server.root, "reference": server.checkout.0 }),
            )
            .await;
        assert_ne!(result["isError"], true, "{result}");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains(&server.root), "{text}");
    }

    #[tokio::test]
    async fn app_init_preserves_an_existing_manifest() {
        let server = Server::new().await;
        let manifest = Path::new(&server.root).join("encore.app.json");
        let existing = r#"{ "id": "existing-app" }"#;
        std::fs::write(&manifest, existing).unwrap();
        let _ = server
            .call(
                "app_init",
                json!({ "app": server.root, "name": "replacement" }),
            )
            .await;
        assert_eq!(std::fs::read_to_string(manifest).unwrap(), existing);
    }

    #[test]
    fn local_mutations_use_confirmation_guidance_only() {
        let catalog = tools();
        for name in [
            "namespace_delete",
            "namespace_empty",
            "namespace_fork",
            "postgres_reset",
            "postgres_migrate",
            "clickhouse_reset",
            "clickhouse_migrate",
            "objects_delete",
            "redis_delete",
            "pubsub_discard",
            "pubsub_release",
            "pubsub_pause",
            "pubsub_resume",
            "cron_set",
        ] {
            let tool = catalog.iter().find(|t| t["name"] == name).unwrap();
            assert!(
                tool["description"]
                    .as_str()
                    .unwrap()
                    .contains("with the user"),
                "{name}"
            );
            let inputs = &tool["inputSchema"]["properties"];
            assert!(
                inputs.get("dry_run").is_none() && inputs.get("plan_id").is_none(),
                "{name}"
            );
        }
    }

    #[test]
    fn every_tool_has_a_name_a_description_and_a_schema() {
        let tools = tools();
        let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        for tool in &tools {
            assert!(
                tool["description"].as_str().is_some_and(|d| d.len() > 40),
                "{tool}"
            );
            assert_eq!(tool["inputSchema"]["type"], "object", "{tool}");
        }
        // Each is about an app, which it is told, but those about every app.
        for tool in &tools {
            let required = tool["inputSchema"]["required"].as_array();
            let requires_app = required.is_some_and(|r| r.contains(&json!("app")));
            match tool["name"].as_str().unwrap() {
                "sessions_list" | "bug_reports" => {
                    assert!(tool["inputSchema"]["properties"]["app"].is_null())
                }
                "sessions_stop" | "service_templates" | "bug_report" | "docs_get"
                | "docs_search" => {
                    assert!(!requires_app);
                    assert!(tool["inputSchema"]["properties"]["app"].is_object());
                }
                _ => assert!(requires_app, "{tool}"),
            }
        }
        let count = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), count, "tool names are unique");
        // The tools that can lose data say so, and no others.
        let destructive: Vec<&str> = tools
            .iter()
            .filter(|t| t["annotations"]["destructiveHint"] == true)
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            destructive,
            [
                "gen_clients",
                "build_release",
                "build_infra_config",
                "postgres_execute",
                "postgres_migrate",
                "postgres_reset",
                "clickhouse_execute",
                "clickhouse_migrate",
                "clickhouse_reset",
                "objects_write",
                "objects_delete",
                "redis_delete",
                "pubsub_discard",
                "secrets_set",
                "config_set",
                "env_set",
                "namespace_fork",
                "namespace_empty",
                "namespace_delete",
            ]
        );
    }

    /// Each gateway by its URL on the app port, and no default among them:
    /// an app has none (parser ADR 0020), and a call naming no gateway goes
    /// to its only one.
    #[test]
    fn status_lists_the_gateways_with_no_default() {
        let state = pb::WorkspaceState {
            app_id: "shop".into(),
            gateways: Some(pb::RunGateways {
                urls: [
                    ("api".to_string(), "http://api.localhost:4000".to_string()),
                    (
                        "admin".to_string(),
                        "http://admin.localhost:4000".to_string(),
                    ),
                ]
                .into(),
                default_gateway: String::new(),
            }),
            ..Default::default()
        };
        let status = status_json(&state);
        assert_eq!(
            status["gateways"],
            json!({
                "admin": "http://admin.localhost:4000",
                "api": "http://api.localhost:4000",
            })
        );
        assert!(status.get("default_gateway").is_none(), "{status}");
    }

    #[test]
    fn pending_migrations_are_warned_of_with_the_call_that_applies_them() {
        let migration = |number: u64, description: &str| pb::RunMigration {
            number,
            filename: format!("{number}_{description}.up.sql"),
            description: description.into(),
        };
        let database = |name: &str, pending: Vec<pb::RunMigration>| pb::RunDatabaseState {
            name: name.into(),
            state: RunUnitState::Active as i32,
            pending_migrations: pending,
            ..Default::default()
        };
        // Nothing pending, nothing said.
        let migrated = pb::WorkspaceState {
            databases: vec![database("users", Vec::new())],
            clickhouse_databases: vec![database("events", Vec::new())],
            ..Default::default()
        };
        assert_eq!(pending_migrations_warning(&migrated), None);
        assert_eq!(pending_migrations_warning(&Default::default()), None);

        let behind = pb::WorkspaceState {
            databases: vec![
                database(
                    "users",
                    vec![migration(3, "add_email"), migration(4, "index_email")],
                ),
                database("orders", Vec::new()),
            ],
            clickhouse_databases: vec![database("events", vec![migration(2, "add_source")])],
            ..Default::default()
        };
        assert_eq!(
            pending_migrations_warning(&behind).unwrap(),
            "warning: unapplied database migrations (not applied automatically while running):\n\
             - Postgres \"users\" (2 pending: 3_add_email.up.sql, 4_index_email.up.sql) — apply \
             with `postgres_migrate` (database: \"users\")\n\
             - ClickHouse \"events\": 2_add_source.up.sql — apply with `clickhouse_migrate` \
             (database: \"events\")\n"
        );

        let many = pb::WorkspaceState {
            databases: vec![database(
                "users",
                vec![
                    migration(1, "a"),
                    migration(2, "b"),
                    migration(3, "c"),
                    migration(4, "d"),
                    migration(5, "e"),
                ],
            )],
            ..Default::default()
        };
        assert_eq!(
            pending_migrations_warning(&many).unwrap(),
            "warning: unapplied database migrations (not applied automatically while running):\n\
             - Postgres \"users\" (5 pending: 1_a.up.sql, 2_b.up.sql, 3_c.up.sql, +2 more) — \
             apply with `postgres_migrate` (database: \"users\")\n"
        );

        // The tools that warn, and the ones the warning names, are tools.
        let names: Vec<String> = tools()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect();
        for tool in WARNS_OF_PENDING_MIGRATIONS
            .iter()
            .chain(&["postgres_migrate", "clickhouse_migrate"])
        {
            assert!(names.iter().any(|n| n == tool), "{tool}");
        }
    }

    /// A tool about an app with no session open warns of nothing, as does a
    /// tool that doesn't act on the running app: its answer is one block.
    #[tokio::test]
    async fn no_migration_warning_without_a_session() {
        let server = Server::new().await;
        let status = server.call("status", json!({ "app": server.root })).await;
        assert_eq!(status["content"].as_array().unwrap().len(), 1, "{status}");
    }

    #[test]
    fn status_says_what_is_stale_and_what_is_wrong() {
        let state = pb::WorkspaceState {
            app_id: "shop".into(),
            namespace: "default".into(),
            open: true,
            cursor: 42,
            services: vec![
                pb::RunServiceState {
                    name: "orders".into(),
                    state: RunUnitState::Active as i32,
                    ..Default::default()
                },
                pb::RunServiceState {
                    name: "users".into(),
                    state: RunUnitState::Inactive as i32,
                    ..Default::default()
                },
                pb::RunServiceState {
                    name: "web".into(),
                    frontend: true,
                    state: RunUnitState::Active as i32,
                    url: Some("http://127.0.0.1:5173".into()),
                    ..Default::default()
                },
            ],
            stale: vec!["orders".into(), "web".into()],
            // A frontend launched otherwise now.
            stale_reasons: vec![pb::RunStaleReasons {
                service: "web".into(),
                reasons: vec![pb::RunStaleReason {
                    kind: pb::RunStaleKind::Config as i32,
                    secrets: vec![],
                    changed: vec!["dev".into(), "gateways".into()],
                }],
            }],
            problems: vec![pb::RunProblem {
                id: "build/orders".into(),
                unit: "orders".into(),
                summary: "\u{1b}[31mbuild failed\u{1b}[0m".into(),
                previous_build: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        let status = status_json(&state);
        assert_eq!(status["cursor"], 42);
        assert_eq!(status["services"][0]["state"], "running");
        assert_eq!(status["services"][0]["stale"], true);
        // A service nothing has needed is cold, not stopped or failed.
        assert_eq!(status["services"][1]["state"], "cold");
        assert!(status["services"][1].get("stale").is_none());
        assert_eq!(status["frontends"][0]["url"], "http://127.0.0.1:5173");
        assert_eq!(status["frontends"][0]["stale"], true);
        assert_eq!(
            status["frontends"][0]["stale_because"],
            "its dev command or hooks changed; its gateways changed"
        );
        assert_eq!(status["problems"][0]["summary"], "build failed");
        assert_eq!(status["problems"][0]["previous_build"], true);
    }

    #[test]
    fn long_text_is_cut_with_a_note_of_what_is_missing() {
        assert_eq!(clip("short", 100), "short");
        let cut = clip(&"x".repeat(50), 10);
        assert!(cut.starts_with("xxxxxxxxxx\n"), "{cut}");
        assert!(cut.ends_with("40 more bytes not shown"), "{cut}");
        // Never in the middle of a character.
        assert!(clip("ééééé", 3).starts_with('é'));

        // A listing keeps its newest lines, whole.
        let listing = "one\ntwo\nthree\nfour\n";
        let tail = clip_tail(listing, 11);
        assert!(tail.ends_with("three\nfour\n"), "{tail}");
        assert!(tail.starts_with("… 2 earlier line(s) not shown"), "{tail}");
        assert_eq!(clip_tail(listing, 100), listing);
    }

    #[test]
    fn arguments_are_read_leniently() {
        let args = json!({ "n": 5, "s": "7", "flag": true, "empty": "" });
        let args = args.as_object().unwrap();
        assert_eq!(number(args, "n"), Some(5));
        assert_eq!(number(args, "s"), Some(7));
        assert_eq!(flag(args, "flag"), Some(true));
        // An empty string is an argument left out.
        assert_eq!(text(args, "empty"), None);
        assert_eq!(text(args, "missing"), None);
    }

    /// `gen_openapi` answers with the document and its notes, in either
    /// format, and refuses a format it doesn't write.
    #[tokio::test]
    async fn gen_openapi_answers_with_the_document() {
        let server = Server::new().await;
        let root = Path::new(&server.root);
        std::fs::create_dir_all(root.join("users")).unwrap();
        std::fs::write(
            root.join("users/encore.service.json"),
            r#"{ "name": "users", "lang": "go", "api": { "specs": [
                { "type": "openapi", "spec": "openapi.yaml" },
                { "type": "graphql", "name": "graph", "schema": "schema.graphql" }
            ] } }"#,
        )
        .unwrap();
        std::fs::write(
            root.join("users/openapi.yaml"),
            "openapi: 3.0.3\ninfo: { title: Users, version: '1' }\npaths:\n  /users:\n    get: { operationId: listUsers, responses: { '200': { description: Users. } } }\n",
        )
        .unwrap();
        std::fs::write(root.join("users/schema.graphql"), "type Query { a: Int }").unwrap();
        let text = |result: &Value| {
            assert_ne!(result["isError"], true, "{result}");
            result["content"][0]["text"].as_str().unwrap().to_string()
        };

        let json = text(&server.call("gen_openapi", json!({ "app": root })).await);
        let (document, notes) = json.split_once("\n\n").expect("notes after the document");
        let document: Value = serde_json::from_str(document).unwrap();
        assert_eq!(
            document["paths"]["/users"]["get"]["operationId"],
            "users.listUsers"
        );
        assert!(
            notes.contains(r#"GraphQL API "graph" is left out"#),
            "{notes}"
        );

        let yaml = text(
            &server
                .call("gen_openapi", json!({ "app": root, "format": "yaml" }))
                .await,
        );
        assert!(yaml.starts_with("openapi: 3.1.0\n"), "{yaml}");

        let refused = server
            .call("gen_openapi", json!({ "app": root, "gateway": "nope" }))
            .await;
        assert_eq!(refused["isError"], true, "{refused}");
        let refused = server
            .call("gen_openapi", json!({ "app": root, "format": "toml" }))
            .await;
        assert_eq!(refused["isError"], true, "{refused}");
    }

    #[test]
    fn an_openapi_document_too_long_for_an_answer_is_not_cut() {
        let long = "x".repeat(MAX_TEXT);
        let answer = openapi_answer(&long, "note: one\n");
        assert!(answer.len() < 1024, "{answer}");
        assert!(answer.contains("encore gen openapi"), "{answer}");
        assert!(answer.ends_with("note: one"), "{answer}");
        assert_eq!(openapi_answer("{}\n", ""), "{}");
    }

    #[test]
    fn an_openapi_answer_of_many_notes_stays_within_an_answer() {
        let notes = "note: an API is left out\n".repeat(MAX_TEXT / 10);
        for document in ["{}", &"x".repeat(MAX_TEXT / 2), &"x".repeat(MAX_TEXT)] {
            let answer = openapi_answer(document, &notes);
            assert!(answer.len() <= MAX_TEXT, "{} bytes", answer.len());
            assert!(answer.contains("more bytes not shown"));
        }
        // A small document still comes whole beside them.
        assert!(openapi_answer("{}", &notes).starts_with("{}\n\nnote: "));
    }
}
