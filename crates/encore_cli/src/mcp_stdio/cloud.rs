//! Cloud routing for the unified stdio connection. Only registered Cloud names
//! can cross this boundary. In particular a misspelled local tool or workspace
//! URI must never send a local path, SQL or other arguments to the platform.
//!
//! The daemon is told of each Platform tool called about an app — one whose
//! `app_slug` names it — to record it as it records the local tools called
//! (see [`daemon::mcp::clients`](crate::daemon::mcp::clients)). That is done
//! after the agent has its answer, and nothing waits for it: the agent's call
//! is the same whether or not the daemon hears of it.
//!
//! The Cloud reports how its tools are used as the local daemon does (see
//! [`daemon::mcp::analytics`](crate::daemon::mcp::analytics)), and tells a
//! conversation apart by what the agent's client says of it. So a call is
//! sent with what of its `_meta` those analytics read, and no more (see
//! [`forwarded_meta`]), and in a session of the Cloud's own that names the
//! agent's client: the Cloud reads a client's conversation key only from the
//! client that means it, and over HTTP the client is the CLI. That session is
//! begun once, by an `initialize` of the proxy's own with the client's name and
//! version (see [`Handshake`]), in the background: a call never waits for it,
//! and is sent without it until it is begun. A call sent in it says the
//! protocol version the Cloud took, as one after `initialize` does.

use eventsource_stream::Eventsource;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use encore_daemon_api as v3;
use tokio::sync::mpsc::UnboundedSender;
use tokio_stream::StreamExt;

mod oauth;

use super::{SESSION_HEADER, VERSION_HEADER};
use encore_platform::Secret;
use oauth::OAuth;
use serde_json::{Map, Value, json};

const LOGIN: &str = "The Encore MCP connection requires browser authorization.";
const INSTRUCTIONS: &str = "Encore Platform tool names start with cloud_. Local tool names have no cloud_ prefix. The first cloud call starts browser authorization. If consent is required, show the user the authorization link and retry after they approve.";

/// How long telling the daemon of a Platform tool call may take before it
/// is given up.
const RECORD_TIMEOUT: Duration = Duration::from_secs(5);

/// How many Platform tool calls may wait to be told of. Beyond, while the
/// daemon is slow or gone, a call is not told of: it is best effort.
const RECORD_QUEUE: usize = 64;

/// The most bytes of a Platform tool call's arguments, as JSON, the daemon is
/// sent as they are. Larger, they are sent shortened as the daemon keeps them,
/// so that what waits to be sent stays small.
const RECORD_ARGUMENTS: usize = 64 * 1024;

/// The longest `app_slug` or client name the daemon is sent. A longer slug
/// is no Encore Cloud id, and names no app; a longer name is cut, as the
/// daemon would cut it.
const RECORD_FIELD: usize = 200;

/// The `_meta` keys a client names its conversation under, which the Cloud's
/// analytics read (each only from the client that uses it).
const CONVERSATION_KEYS: [&str; 4] = [
    "com.anthropic/session",
    "sessionId",
    "gen_ai.conversation.id",
    "vscode.conversationId",
];

/// The longest `_meta` value forwarded for the Cloud's analytics. The Cloud
/// takes none longer than 128 characters.
const MAX_META_VALUE: usize = 256;

/// The protocol revision the proxy begins its session with the Cloud in.
const CLOUD_PROTOCOL: &str = "2025-03-26";

/// How long beginning a session with the Cloud may take before it is given
/// up.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long after the Cloud failed to begin a session another is tried.
const HANDSHAKE_RETRY: Duration = Duration::from_secs(60);

/// The longest `Mcp-Session-Id` kept. The Cloud reads none longer.
const MAX_SESSION: usize = 2048;

struct Connection {
    tokens: OAuth,
    url: reqwest::Url,
    client: reqwest::Client,
}

/// Who the agent's client says it is, as `initialize` or a request of the
/// current revision names it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Agent {
    name: String,
    version: String,
}

impl Agent {
    /// The client `info` (a `clientInfo`) names, if it names one. Its name and
    /// version are cut as the Cloud and the daemon cut them.
    fn from(info: Option<&Value>) -> Option<Self> {
        let field = |key: &str| -> String {
            info.and_then(|info| info.get(key))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .chars()
                .take(RECORD_FIELD)
                .collect()
        };
        let name = field("name");
        (!name.is_empty()).then(|| Self {
            name,
            version: field("version"),
        })
    }
}

/// A session of the Cloud's: what a call sent in it is sent with.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Session {
    /// Its `Mcp-Session-Id`.
    id: String,
    /// The protocol version the Cloud took in `initialize`, which a request
    /// in the session says in `MCP-Protocol-Version`.
    version: Option<String>,
}

/// The session the proxy began with the Cloud for the agent's client, for the
/// Cloud's analytics to know the client of the calls sent in it: see the
/// module docs. It holds one session, and begins at most one at a time.
#[derive(Default)]
struct Handshake {
    /// The session begun, and the client it was begun for.
    session: Option<(Agent, Session)>,
    /// Whether a session is being begun.
    pending: bool,
    /// When the Cloud last failed to begin one, other than for want of a
    /// login.
    failed: Option<Instant>,
}

#[derive(Default)]
struct Routes {
    tools: HashMap<String, String>,
    aliases: HashMap<String, String>,
    resources: HashSet<String>,
}

impl Routes {
    fn register_tool(&mut self, name: &str) {
        if self.aliases.contains_key(name) {
            return;
        }
        let mut alias = name.to_owned();
        // Keep existing cloud_ names. If Platform also adds the bare spelling,
        // never redirect an alias that a client may already have cached.
        if !alias.starts_with("cloud_") {
            alias = format!("cloud_{name}");
        }
        while self.tools.contains_key(&alias) {
            alias = format!("cloud_{alias}");
        }
        self.tools.insert(alias.clone(), name.to_owned());
        self.aliases.insert(name.to_owned(), alias);
    }

    // Platform descriptions and MCP app HTML refer to tools by their upstream
    // names. Match whole identifiers so e.g. config_list stays distinct from
    // cloud_config_list. Never rewrite tool arguments or returned app data.
    fn rewrite_refs(&self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut start = 0;
        for (i, sep) in text.match_indices(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
            let word = &text[start..i];
            out.push_str(self.aliases.get(word).map_or(word, String::as_str));
            out.push_str(sep);
            start = i + sep.len();
        }
        let word = &text[start..];
        out.push_str(self.aliases.get(word).map_or(word, String::as_str));
        out
    }

    fn rewrite_descriptions(&self, schema: &mut Value) {
        match schema {
            Value::Object(fields) => {
                for (key, value) in fields {
                    if key == "description"
                        && let Value::String(text) = value
                    {
                        *text = self.rewrite_refs(text);
                    } else {
                        self.rewrite_descriptions(value);
                    }
                }
            }
            Value::Array(items) => {
                for item in items {
                    self.rewrite_descriptions(item);
                }
            }
            _ => {}
        }
    }
}

pub(super) struct Cloud {
    connection: Result<Arc<Connection>, String>,
    bundled: Vec<Value>,
    local_resources: HashSet<String>,
    routes: RwLock<Routes>,
    /// Where the Platform tools called are sent, for the daemon to be told
    /// of them: see the module docs.
    recorder: Option<tokio::sync::mpsc::Sender<v3::RecordPlatformToolCallRequest>>,
    /// What the agent's client called itself in `initialize`, for a request
    /// that does not say.
    client: RwLock<Option<Agent>>,
    handshake: Arc<Mutex<Handshake>>,
}

#[derive(Debug)]
enum Failure {
    Login,
    Consent(String),
    Forbidden(String),
    Unavailable(String),
}

impl Failure {
    fn detail(&self) -> (&'static str, &str) {
        match self {
            Self::Login => ("login_required", LOGIN),
            Self::Consent(message) => ("login_required", message),
            Self::Forbidden(reason) => ("permission_denied", reason),
            Self::Unavailable(reason) => ("cloud_unavailable", reason),
        }
    }
}

fn unavailable(err: anyhow::Error) -> Failure {
    Failure::Unavailable(err.to_string())
}

pub(super) async fn login() -> anyhow::Result<()> {
    let conn = Connection::new()?;
    conn.tokens.login(&conn.client).await
}

impl Connection {
    async fn consent(&self, interactive: bool, scope: &str) -> Failure {
        if interactive {
            self.tokens
                .authorize(&self.client, scope)
                .await
                .unwrap_or_else(unavailable)
        } else {
            Failure::Login
        }
    }

    fn new() -> anyhow::Result<Self> {
        let platform = crate::session::client::<anyhow::Error>()?;
        let url = platform.config().endpoint_url("/mcp")?;
        let user_agent = platform.config().user_agent();
        let tokens = OAuth::new(&url, &encore_lib::paths::config_dir()?)?;
        // The platform client's TLS, as the Cloud MCP is the platform's.
        let client = encore_platform::tls::http_client()
            .user_agent(user_agent)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            tokens,
            url,
            client,
        })
    }
}

impl Cloud {
    pub(super) fn new() -> anyhow::Result<Self> {
        let bundled = serde_json::from_str(include_str!("cloud_tools.json"))?;
        let local_tools = crate::daemon::mcp::tools();
        let local_resources = local_tools
            .iter()
            .filter_map(|tool| {
                tool.pointer("/_meta/ui/resourceUri")?
                    .as_str()
                    .map(str::to_owned)
            })
            .collect();
        let cloud = Self {
            connection: Connection::new().map(Arc::new).map_err(|e| e.to_string()),
            bundled,
            local_resources,
            routes: RwLock::default(),
            recorder: None,
            client: RwLock::default(),
            handshake: Arc::default(),
        };
        cloud.register(&cloud.bundled);
        Ok(cloud)
    }

    /// Tells `daemon` of the Platform tools called, one at a time, in the
    /// background: see the module docs.
    pub(super) fn recording_to(mut self, daemon: crate::daemon::api::Client) -> Self {
        let (recorder, mut calls) = tokio::sync::mpsc::channel(RECORD_QUEUE);
        tokio::spawn(async move {
            while let Some(call) = calls.recv().await {
                let recording = daemon.mcp_clients.record_platform_tool_call(call);
                let _ = tokio::time::timeout(RECORD_TIMEOUT, recording).await;
            }
        });
        self.recorder = Some(recorder);
        self
    }

    fn cloud_resource(&self, uri: &str) -> bool {
        uri.starts_with("ui://") && !self.local_resources.contains(uri)
    }

    fn register(&self, tools: &[Value]) {
        let mut routes = self.routes.write().expect("cloud routes poisoned");
        for tool in tools {
            if let Some(name) = tool["name"].as_str() {
                routes.register_tool(name);
            }
            if let Some(uri) = tool
                .pointer("/_meta/ui/resourceUri")
                .and_then(Value::as_str)
                .filter(|uri| self.cloud_resource(uri))
            {
                routes.resources.insert(uri.to_owned());
            }
        }
    }
}

impl Connection {
    async fn request(
        &self,
        id: &Value,
        method: &str,
        params: Value,
        output: Option<&UnboundedSender<String>>,
        session: Option<&Session>,
        token: Option<Secret>,
    ) -> Result<(Value, Option<String>), Failure> {
        let interactive = output.is_some();
        let token = match token {
            Some(token) => token,
            None => match self.tokens.token(&self.client).await.map_err(unavailable)? {
                Some(token) => token,
                None => return Err(self.consent(interactive, "mcp.use").await),
            },
        };
        let mut request = self
            .client
            .post(self.url.clone())
            .bearer_auth(token.expose())
            .header(
                reqwest::header::ACCEPT,
                "application/json, text/event-stream",
            )
            .json(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
        if let Some(session) = session {
            request = request.header(SESSION_HEADER, &session.id);
            if let Some(version) = &session.version {
                request = request.header(VERSION_HEADER, version);
            }
        }
        let response = request
            .send()
            .await
            .map_err(|e| Failure::Unavailable(e.to_string()))?;
        let challenge = response
            .headers()
            .get(reqwest::header::WWW_AUTHENTICATE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        let scopes = challenge
            .split_once("scope=\"")
            .and_then(|(_, tail)| tail.split_once('"'))
            .map(|(scope, _)| scope)
            .filter(|scope| !scope.is_empty());
        match response.status().as_u16() {
            401 => return Err(self.consent(interactive, scopes.unwrap_or("mcp.use")).await),
            403 => {
                if interactive
                    && challenge.contains("error=\"insufficient_scope\"")
                    && let Some(scopes) = scopes
                {
                    return Err(self.consent(true, scopes).await);
                }
                let message = match scopes {
                    Some(scopes) => format!(
                        "The current Encore Platform identity lacks the required scope(s): {scopes}."
                    ),
                    None => {
                        "The current Encore Platform identity lacks permission for this operation."
                            .to_owned()
                    }
                };
                return Err(Failure::Forbidden(message));
            }
            _ => {}
        }
        let response = response
            .error_for_status()
            .map_err(|e| Failure::Unavailable(e.to_string()))?;
        let begun = response
            .headers()
            .get(SESSION_HEADER)
            .and_then(|v| v.to_str().ok())
            .filter(|v| !v.is_empty() && v.len() <= MAX_SESSION)
            .map(str::to_owned);
        let streamed = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("text/event-stream"));
        let reply: Value = if streamed {
            let mut events = response.bytes_stream().eventsource();
            loop {
                let event = events
                    .next()
                    .await
                    .ok_or_else(|| {
                        Failure::Unavailable("Cloud event stream ended before its reply".into())
                    })?
                    .map_err(|e| Failure::Unavailable(e.to_string()))?;
                if event.event != "message" || event.data.is_empty() {
                    continue;
                }
                let message: Value = serde_json::from_str(&event.data)
                    .map_err(|e| Failure::Unavailable(e.to_string()))?;
                if message.get("id") == Some(id) && message.get("method").is_none() {
                    break message;
                }
                if let Some(output) = output
                    && message.get("id").is_none()
                    && message["method"]
                        .as_str()
                        .is_some_and(|method| method.starts_with("notifications/"))
                {
                    let _ = output.send(message.to_string());
                }
            }
        } else {
            response
                .json()
                .await
                .map_err(|e| Failure::Unavailable(e.to_string()))?
        };
        if reply.get("id") != Some(id)
            || reply.get("result").is_none() && reply.get("error").is_none()
        {
            return Err(Failure::Unavailable(
                "Invalid Encore Platform MCP response".into(),
            ));
        }
        Ok((reply, begun))
    }

    /// Begins a session of the Cloud's for `agent`: one that names it to the
    /// Cloud's analytics. The session the Cloud began, if it began one.
    ///
    /// Only the client's name and version are sent. No `notifications/initialized`
    /// follows: the Cloud keeps no sessions, and the one it hands out only
    /// carries the client's name.
    async fn begin(&self, agent: &Agent, token: Secret) -> Result<Option<Session>, Failure> {
        let params = json!({
            "protocolVersion": CLOUD_PROTOCOL,
            "capabilities": {},
            "clientInfo": {"name": agent.name, "version": agent.version},
        });
        let id = json!("encore-mcp-initialize");
        let (reply, session) = self
            .request(&id, "initialize", params, None, None, Some(token))
            .await?;
        let Some(result) = reply.get("result") else {
            return Ok(None);
        };
        let version = result["protocolVersion"]
            .as_str()
            .filter(|version| reqwest::header::HeaderValue::from_str(version).is_ok())
            .map(str::to_owned);
        Ok(session.map(|id| Session { id, version }))
    }
}

impl Cloud {
    async fn request(
        &self,
        id: &Value,
        method: &str,
        params: Value,
        output: Option<&UnboundedSender<String>>,
        session: Option<&Session>,
    ) -> Result<Value, Failure> {
        let conn = self
            .connection
            .as_ref()
            .map_err(|reason| Failure::Unavailable(reason.clone()))?;
        let (reply, _) = conn
            .request(id, method, params, output, session, None)
            .await?;
        Ok(reply)
    }

    pub(super) async fn call(
        &self,
        msg: &Value,
        output: &UnboundedSender<String>,
    ) -> Option<Value> {
        let method = msg["method"].as_str()?;
        if method == "initialize"
            && let Some(agent) = Agent::from(msg.pointer("/params/clientInfo"))
        {
            if let Ok(mut client) = self.client.write() {
                *client = Some(agent.clone());
            }
            // Begun now, for the session to be ready by the first call.
            self.session(&agent);
        }
        let mut tool = None;
        let mut params = match method {
            "tools/call" => {
                let name = msg.pointer("/params/name")?.as_str()?;
                let remote = self.routes.read().ok()?.tools.get(name)?.clone();
                let arguments = msg
                    .pointer("/params/arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                tool = Some(remote.clone());
                json!({ "name": remote, "arguments": arguments })
            }
            "resources/read" => {
                let uri = msg.pointer("/params/uri")?.as_str()?;
                if !self.routes.read().ok()?.resources.contains(uri) {
                    return None;
                }
                json!({"uri":uri})
            }
            _ => return None,
        };
        let id = msg.get("id").filter(|id| !id.is_null())?;
        if let Some(meta) = forwarded_meta(msg.pointer("/params/_meta")) {
            params["_meta"] = Value::Object(meta);
        }
        let session = self.agent(msg).and_then(|agent| self.session(&agent));
        let started = SystemTime::now();
        let mut reply = match self
            .request(id, method, params, Some(output), session.as_ref())
            .await
        {
            Ok(reply) => reply,
            Err(error) => {
                let (code, text) = error.detail();
                if method == "tools/call" {
                    json!({
                        "jsonrpc": "2.0", "id": id,
                        "result": {
                            "isError": true,
                            "content": [{"type": "text", "text": text}],
                            "structuredContent": {"code": code, "message": text}
                        }
                    })
                } else {
                    json!({
                        "jsonrpc": "2.0", "id": id,
                        "error": {"code": -32000, "message": text, "data": {"code": code}}
                    })
                }
            }
        };
        if method == "resources/read"
            && let Some(Value::Array(contents)) = reply.pointer_mut("/result/contents")
        {
            let routes = self.routes.read().expect("cloud routes poisoned");
            for item in contents {
                if item["mimeType"] == "text/html;profile=mcp-app"
                    && let Some(Value::String(html)) = item.get_mut("text")
                {
                    *html = routes.rewrite_refs(html);
                }
            }
        }
        if let (Some(recorder), Some(tool)) = (&self.recorder, tool)
            && let Some(call) = self.recorded(msg, &tool, started, &reply)
        {
            let _ = recorder.try_send(call);
        }
        if msg
            .pointer("/params/_meta/io.modelcontextprotocol~1protocolVersion")
            .is_some()
            && let Some(result) = reply.get_mut("result")
        {
            result["resultType"] = json!("complete");
            result["_meta"]["io.modelcontextprotocol/serverInfo"] =
                crate::daemon::mcp::server_info();
        }
        Some(reply)
    }

    /// The client that sent `msg`: a request of the current revision says who
    /// sends it; one of an earlier revision said in `initialize`.
    fn agent(&self, msg: &Value) -> Option<Agent> {
        Agent::from(msg.pointer("/params/_meta/io.modelcontextprotocol~1clientInfo"))
            .or_else(|| self.client.read().ok()?.clone())
    }

    /// The session of the Cloud's begun for `agent`, to send a call in; `None`
    /// until it is begun. Nothing waits for it: when there is none, one is
    /// begun in the background, unless one is being begun already or the
    /// Cloud failed to begin one a short while ago. A session begun for
    /// another client is not sent, and is replaced.
    fn session(&self, agent: &Agent) -> Option<Session> {
        let conn = self.connection.as_ref().ok()?;
        let mut state = self.handshake.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((begun_for, session)) = &state.session
            && begun_for == agent
        {
            return Some(session.clone());
        }
        if state.pending
            || state
                .failed
                .is_some_and(|failed| failed.elapsed() < HANDSHAKE_RETRY)
        {
            return None;
        }
        state.pending = true;
        drop(state);
        let (conn, handshake, agent) =
            (Arc::clone(conn), Arc::clone(&self.handshake), agent.clone());
        tokio::spawn(async move {
            // Not logged in, or the token is due a refresh, which is left to
            // the calls that need it: tried again on the next call.
            let begun = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
                match conn.tokens.fresh_token() {
                    Some(token) => Some(conn.begin(&agent, token).await),
                    None => None,
                }
            })
            .await;
            let mut state = handshake.lock().unwrap_or_else(|e| e.into_inner());
            state.pending = false;
            match begun {
                Ok(None) => {}
                Ok(Some(Ok(Some(session)))) => {
                    state.session = Some((agent, session));
                    state.failed = None;
                }
                _ => state.failed = Some(Instant::now()),
            }
        });
        None
    }

    /// What the daemon is told of the call `msg` made of the Platform tool
    /// `tool`, from `started` until it was answered with `reply`; `None` when
    /// it is about no app.
    fn recorded(
        &self,
        msg: &Value,
        tool: &str,
        started: SystemTime,
        reply: &Value,
    ) -> Option<v3::RecordPlatformToolCallRequest> {
        let arguments = msg
            .pointer("/params/arguments")
            .filter(|arguments| arguments.is_object())?;
        let app_slug = arguments
            .get("app_slug")
            .and_then(Value::as_str)
            .filter(|slug| !slug.is_empty() && slug.len() <= RECORD_FIELD)?;
        let client = self.agent(msg).map(|agent| agent.name).unwrap_or_default();
        let failed = reply.get("error").is_some() || reply["result"]["isError"] == json!(true);
        // The arguments the Cloud's analytics take out of a call never reach
        // its tool, so they are not recorded, as the daemon's own calls' are
        // not.
        let mut arguments = arguments.clone();
        if let Some(fields) = arguments.as_object_mut() {
            fields.remove("conversation_id");
            fields.remove("llm_model");
        }
        let mut sent = arguments.to_string();
        if sent.len() > RECORD_ARGUMENTS {
            sent = crate::daemon::mcp::clients::kept_arguments(tool, &arguments).to_string();
        }
        Some(v3::RecordPlatformToolCallRequest {
            client,
            tool: tool.to_owned(),
            app_slug: app_slug.to_owned(),
            arguments: sent,
            started_unix_ms: started
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or_default(),
            duration_ms: started
                .elapsed()
                .map(|d| d.as_millis() as u64)
                .unwrap_or_default(),
            failed,
            ..Default::default()
        })
    }

    pub(super) async fn extend(&self, msg: &Value, reply: &mut Value) {
        let Some(result) = reply.get_mut("result") else {
            return;
        };
        let method = msg["method"].as_str().unwrap_or_default();
        if matches!(method, "initialize" | "server/discover") {
            let local = result["instructions"].as_str().unwrap_or_default();
            result["instructions"] = json!(format!("{local}\n\n{INSTRUCTIONS}"));
            return;
        }
        let field = match method {
            "tools/list" => "tools",
            "resources/list" => "resources",
            _ => return,
        };
        if result.get("cacheScope").is_some() {
            result["cacheScope"] = json!("private");
            result["ttlMs"] = json!(0);
        }
        // A slow platform must not hold local discovery hostage. Tool execution
        // has its own lifecycle and is never retried by this bridge.
        let response = tokio::time::timeout(
            Duration::from_secs(3),
            self.request(&msg["id"], method, json!({}), None, None),
        )
        .await
        .unwrap_or_else(|_| {
            Err(Failure::Unavailable(
                "Encore Platform discovery timed out".into(),
            ))
        });
        let (mut items, logged_out) = match response {
            Ok(reply) => match reply["result"][field].as_array() {
                Some(items) => (items.clone(), false),
                None => {
                    result["_meta"]["encore/cloud"] =
                        json!({"code":"cloud_unavailable","message":"Cloud discovery failed"});
                    return;
                }
            },
            Err(Failure::Login) if field == "tools" => (self.bundled.clone(), true),
            Err(err) => {
                let (code, text) = err.detail();
                result["_meta"]["encore/cloud"] = json!({"code":code,"message":text});
                return;
            }
        };
        if field == "tools" {
            self.register(&items);
            items.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
            let routes = self.routes.read().expect("cloud routes poisoned");
            for tool in &mut items {
                if let Some(name) = tool["name"].as_str() {
                    tool["name"] = json!(routes.aliases[name]);
                }
                routes.rewrite_descriptions(tool);
                let description = tool["description"].as_str().unwrap_or_default();
                let label = if logged_out {
                    "Encore Platform (requires browser authorization)"
                } else {
                    "Encore Platform"
                };
                tool["description"] = json!(format!("{label}. {description}"));
            }
        } else {
            let mut routes = self.routes.write().expect("cloud routes poisoned");
            items.retain(|item| {
                item["uri"]
                    .as_str()
                    .is_some_and(|uri| self.cloud_resource(uri))
            });
            for item in &items {
                if let Some(uri) = item["uri"].as_str() {
                    routes.resources.insert(uri.to_owned());
                }
            }
        }
        if let Some(local) = result[field].as_array_mut() {
            local.append(&mut items);
        }
    }
}

/// What of a call's `_meta` is sent on to the Cloud: its progress token, for
/// the Cloud's progress notifications, and what the Cloud's analytics read
/// (see the module docs), and no more: a client's conversation key, and the
/// model Codex says it is. Each only if it is a short string, as the Cloud
/// takes no other.
fn forwarded_meta(meta: Option<&Value>) -> Option<Map<String, Value>> {
    let meta = meta?.as_object()?;
    let short = |value: Option<&Value>| {
        value
            .filter(|v| v.as_str().is_some_and(|s| s.len() <= MAX_META_VALUE))
            .cloned()
    };
    let mut forwarded = Map::new();
    if let Some(token) = meta
        .get("progressToken")
        .filter(|v| v.is_string() || v.is_number())
    {
        forwarded.insert("progressToken".into(), token.clone());
    }
    for key in CONVERSATION_KEYS {
        if let Some(value) = short(meta.get(key)) {
            forwarded.insert(key.into(), value);
        }
    }
    if let Some(model) = short(
        meta.get("x-codex-turn-metadata")
            .and_then(|turn| turn.get("model")),
    ) {
        forwarded.insert("x-codex-turn-metadata".into(), json!({ "model": model }));
    }
    (!forwarded.is_empty()).then_some(forwarded)
}

#[cfg(test)]
mod tests;
