//! A client of the Agent Client Protocol (ACP, version 1): what the runner
//! talks to a coding agent with, through the official SDK
//! (`agent-client-protocol`).
//!
//! An agent is a child process speaking JSON-RPC 2.0 on its stdin and
//! stdout. The client sends it requests (`initialize`, `session/new`,
//! `session/prompt`, …) and the notification `session/cancel`; the agent
//! sends back `session/update` notifications as it works, and asks the client
//! `session/request_permission` before acting. The client offers the agent
//! no file system or terminal of its own (`fs`, `terminal`): the agent works
//! in the checkout as it would on its own, and the SDK refuses the methods
//! for those.
//!
//! The daemon starts the process itself — in the migration's environment, in
//! a process group of its own — and hands the SDK its pipes. What the agent
//! sends is passed on to the runner as JSON (its updates are stored and shown
//! as the protocol has them), behind the small surface the runner uses.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::schema::v1::{
    CancelNotification, ClientCapabilities, ContentBlock, Implementation, InitializeRequest,
    LoadSessionRequest, McpServer, NewSessionRequest, PromptRequest, RequestPermissionOutcome,
    RequestPermissionRequest, RequestPermissionResponse, ResumeSessionRequest,
    SelectedPermissionOutcome, SessionConfigOption, SessionConfigValueId, SessionId,
    SessionNotification, SetSessionConfigOptionRequest, TextContent,
};
use agent_client_protocol::{Agent, ByteStreams, Client, ConnectionTo, ErrorCode, Responder};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, BufReader};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::compat::{TokioAsyncReadCompatExt as _, TokioAsyncWriteCompatExt as _};

use super::agents::Launch;

/// How long an agent has to answer a request other than a prompt.
const SETUP_TIMEOUT: Duration = Duration::from_secs(120);

/// The JSON-RPC error an agent answers with when it needs signing in.
pub const AUTH_REQUIRED: i64 = -32000;

/// An error from the agent, or from talking to it.
#[derive(Clone, Debug, PartialEq)]
pub enum AcpError {
    /// The agent answered with an error.
    Rpc { code: i64, message: String },
    /// The agent is gone: it exited, or closed its output.
    Gone(String),
    /// It did not answer in time.
    Timeout(&'static str),
}

impl std::fmt::Display for AcpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AcpError::Rpc { code, message } => {
                write!(f, "agent returned error: {message} ({code})")
            }
            AcpError::Gone(why) => write!(f, "agent stopped unexpectedly: {why}"),
            AcpError::Timeout(what) => write!(f, "timed out waiting for agent response to {what}"),
        }
    }
}

/// What the agent sends unasked.
#[derive(Debug)]
pub enum Incoming {
    /// A `session/update`: its text, its tool calls, its plan — as the
    /// protocol has it, in JSON.
    Update { session: String, update: Value },
    /// A `session/request_permission` (in JSON), to be answered through
    /// `answer`.
    Permission {
        session: String,
        request: Value,
        answer: PermissionAnswer,
    },
    /// The agent is gone.
    Gone(String),
}

/// The answer to a permission request: an option the agent offered, or
/// none, when the turn was cancelled.
pub struct PermissionAnswer {
    responder: Responder<RequestPermissionResponse>,
}

impl std::fmt::Debug for PermissionAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PermissionAnswer({:?})", self.responder.id())
    }
}

impl PermissionAnswer {
    pub fn select(self, option: &str) {
        let outcome =
            RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(option.to_string()));
        let _ = self
            .responder
            .respond(RequestPermissionResponse::new(outcome));
    }

    pub fn cancelled(self) {
        let outcome = RequestPermissionOutcome::Cancelled;
        let _ = self
            .responder
            .respond(RequestPermissionResponse::new(outcome));
    }
}

/// A connection to an agent.
pub struct Connection {
    /// The SDK's connection, once it has set it up.
    cx: tokio::sync::OnceCell<Option<ConnectionTo<Agent>>>,
    /// Where the connection comes from, until it is taken.
    cx_rx: Mutex<Option<oneshot::Receiver<ConnectionTo<Agent>>>>,
    /// Why the agent is gone, once it is.
    gone: watch::Receiver<Option<String>>,
    /// Ends the connection when dropped.
    _close: oneshot::Sender<()>,
    /// The process, when the agent is one: killed with the connection.
    child: Option<tokio::process::Child>,
    /// Its process group's record, for the daemon's guard to stop it should
    /// the daemon be killed.
    #[cfg(unix)]
    _record: Option<encore_os::process::guard::GroupRecord>,
    /// The last lines the agent wrote to stderr, for saying why it failed.
    stderr: Arc<Mutex<Vec<String>>>,
}

/// What the agent said it can do, in `initialize`.
#[derive(Clone, Debug, Default)]
pub struct Capabilities {
    pub load_session: bool,
    pub resume_session: bool,
    pub mcp_http: bool,
    /// The ways it can be signed in, if it can be (ACP's `authMethods`).
    pub auth_methods: Vec<Value>,
    /// What it calls itself.
    pub name: String,
}

impl Connection {
    /// Starts an agent in `cwd`, with `env` as its environment (and what the
    /// launch adds to it).
    pub fn spawn(
        launch: &Launch,
        cwd: &Path,
        env: &[(String, String)],
    ) -> Result<(Connection, mpsc::UnboundedReceiver<Incoming>), String> {
        let mut command = tokio::process::Command::new(&launch.program);
        command
            .args(&launch.args)
            .current_dir(cwd)
            .env_clear()
            .envs(env.iter().map(|(k, v)| (k, v)))
            .envs(&launch.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command
            .spawn()
            .map_err(|e| format!("start {}: {e}", launch.program.display()))?;
        let stdin = child.stdin.take().ok_or("the agent has no stdin")?;
        let stdout = child.stdout.take().ok_or("the agent has no stdout")?;
        let stderr = child.stderr.take();
        let (mut connection, incoming) = Connection::over(stdout, stdin);
        if let Some(stderr) = stderr {
            let kept = connection.stderr.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    tracing::debug!(target: "encore::migrate::agent", "{line}");
                    let mut kept = kept.lock().expect("stderr poisoned");
                    kept.push(line);
                    let len = kept.len();
                    if len > 20 {
                        kept.drain(..len - 20);
                    }
                }
            });
        }
        #[cfg(unix)]
        {
            connection._record = child.id().and_then(encore_os::process::guard::record);
        }
        connection.child = Some(child);
        Ok((connection, incoming))
    }

    /// A connection over a reader and a writer: the agent's stdout and
    /// stdin.
    pub fn over(
        reader: impl AsyncRead + Unpin + Send + 'static,
        writer: impl AsyncWrite + Unpin + Send + 'static,
    ) -> (Connection, mpsc::UnboundedReceiver<Incoming>) {
        let (incoming_tx, incoming) = mpsc::unbounded_channel();
        let (cx_tx, cx_rx) = oneshot::channel();
        let (close, closed) = oneshot::channel::<()>();
        let (gone_tx, gone) = watch::channel(None);

        let updates = incoming_tx.clone();
        let permissions = incoming_tx.clone();
        let transport = ByteStreams::new(writer.compat_write(), reader.compat());
        let connecting = Client
            .builder()
            .name("encore")
            .on_receive_notification(
                async move |notification: SessionNotification, _cx| {
                    let update = serde_json::to_value(&notification.update).unwrap_or(Value::Null);
                    let _ = updates.send(Incoming::Update {
                        session: notification.session_id.0.to_string(),
                        update,
                    });
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .on_receive_request(
                async move |request: RequestPermissionRequest, responder, _cx| {
                    let session = request.session_id.0.to_string();
                    let request = serde_json::to_value(&request).unwrap_or(Value::Null);
                    let _ = permissions.send(Incoming::Permission {
                        session,
                        request,
                        answer: PermissionAnswer { responder },
                    });
                    Ok(())
                },
                agent_client_protocol::on_receive_request!(),
            )
            .connect_with(transport, async move |cx: ConnectionTo<Agent>| {
                let watching = cx.clone();
                let _ = cx_tx.send(cx);
                // Kept open until the connection is dropped, or the agent
                // closes its output.
                tokio::select! {
                    _ = closed => {}
                    _ = watching.incoming_closed() => {}
                }
                Ok(())
            });
        tokio::spawn(async move {
            let why = match connecting.await {
                Ok(()) => "it closed its output".to_string(),
                Err(err) => err.message,
            };
            let _ = gone_tx.send(Some(why.clone()));
            let _ = incoming_tx.send(Incoming::Gone(why));
        });

        (
            Connection {
                cx: tokio::sync::OnceCell::new(),
                cx_rx: Mutex::new(Some(cx_rx)),
                gone,
                _close: close,
                child: None,
                #[cfg(unix)]
                _record: None,
                stderr: Arc::default(),
            },
            incoming,
        )
    }

    /// What the agent last wrote to stderr.
    pub fn stderr_tail(&self) -> String {
        self.stderr.lock().expect("stderr poisoned").join("\n")
    }

    /// The SDK's connection, or why there is none.
    async fn cx(&self) -> Result<&ConnectionTo<Agent>, AcpError> {
        let cx = self
            .cx
            .get_or_init(|| async {
                let rx = self.cx_rx.lock().expect("connection poisoned").take()?;
                rx.await.ok()
            })
            .await;
        match cx {
            Some(cx) => Ok(cx),
            None => Err(AcpError::Gone(self.why_gone().await)),
        }
    }

    /// Why the agent is gone, waiting a moment for the connection to say.
    async fn why_gone(&self) -> String {
        let mut gone = self.gone.clone();
        let _ =
            tokio::time::timeout(Duration::from_millis(500), gone.wait_for(Option::is_some)).await;
        let why = gone.borrow().clone();
        why.unwrap_or_else(|| "the connection ended".to_string())
    }

    /// An error from the SDK, as the runner tells errors apart: the agent's
    /// own, or the agent gone.
    async fn error(&self, err: agent_client_protocol::Error) -> AcpError {
        if self.gone.borrow().is_some() || err.code == ErrorCode::InternalError {
            // The SDK fails what is waiting when the connection ends; whether
            // it has, the connection says, in a moment.
            let mut gone = self.gone.clone();
            let ended =
                tokio::time::timeout(Duration::from_millis(500), gone.wait_for(Option::is_some))
                    .await
                    .is_ok();
            if ended {
                return AcpError::Gone(self.why_gone().await);
            }
        }
        AcpError::Rpc {
            code: i32::from(err.code) as i64,
            message: err.message,
        }
    }

    /// Opens the conversation: says who the client is and what it offers,
    /// and learns what the agent can do.
    pub async fn initialize(&self) -> Result<Capabilities, AcpError> {
        let cx = self.cx().await?;
        let request = InitializeRequest::new(ProtocolVersion::V1)
            .client_capabilities(ClientCapabilities::new())
            .client_info(Implementation::new(
                "encore",
                crate::version::VERSION.as_str(),
            ));
        let answer = match tokio::time::timeout(
            SETUP_TIMEOUT,
            cx.send_request(request).block_task(),
        )
        .await
        {
            Err(_) => return Err(AcpError::Timeout("initialize")),
            Ok(Err(err)) => return Err(self.error(err).await),
            Ok(Ok(answer)) => answer,
        };
        let caps = &answer.agent_capabilities;
        Ok(Capabilities {
            load_session: caps.load_session,
            resume_session: caps.session_capabilities.resume.is_some(),
            mcp_http: caps.mcp_capabilities.http,
            auth_methods: answer
                .auth_methods
                .iter()
                .filter_map(|m| serde_json::to_value(m).ok())
                .collect(),
            name: answer
                .agent_info
                .as_ref()
                .map(|info| info.title.clone().unwrap_or_else(|| info.name.clone()))
                .unwrap_or_default(),
        })
    }

    /// Starts a session in `cwd` with `mcp_servers` (ACP's `McpServer`, in
    /// JSON), and returns its id and the options it offers (see
    /// [`Connection::set_option`]).
    pub async fn new_session(
        &self,
        cwd: &Path,
        mcp_servers: &[Value],
    ) -> Result<(String, Option<Vec<Value>>), AcpError> {
        let cx = self.cx().await?;
        let request = NewSessionRequest::new(cwd.to_path_buf()).mcp_servers(servers(mcp_servers)?);
        match tokio::time::timeout(SETUP_TIMEOUT, cx.send_request(request).block_task()).await {
            Err(_) => Err(AcpError::Timeout("session/new")),
            Ok(Err(err)) => Err(self.error(err).await),
            Ok(Ok(answer)) => Ok((
                answer.session_id.0.to_string(),
                answer.config_options.as_deref().map(options_json),
            )),
        }
    }

    /// Sets one of the options a session offers (ACP's `configOptions`: its
    /// model, reasoning effort, …) to `value`, a value id or a boolean; returns
    /// the options as they are now.
    pub async fn set_option(
        &self,
        session: &str,
        option: &str,
        value: &Value,
    ) -> Result<Vec<Value>, AcpError> {
        let cx = self.cx().await?;
        let request = match value {
            Value::Bool(on) => SetSessionConfigOptionRequest::new(
                SessionId::new(session.to_string()),
                option.to_string(),
                *on,
            ),
            Value::String(id) => SetSessionConfigOptionRequest::new(
                SessionId::new(session.to_string()),
                option.to_string(),
                SessionConfigValueId::new(id.clone()),
            ),
            other => {
                return Err(AcpError::Rpc {
                    code: i32::from(ErrorCode::InvalidParams) as i64,
                    message: format!("an option's value is a string or a boolean, not {other}"),
                });
            }
        };
        match tokio::time::timeout(SETUP_TIMEOUT, cx.send_request(request).block_task()).await {
            Err(_) => Err(AcpError::Timeout("session/set_config_option")),
            Ok(Err(err)) => Err(self.error(err).await),
            Ok(Ok(answer)) => Ok(options_json(&answer.config_options)),
        }
    }

    /// Picks up a session the agent had: by resuming it when it can, else by
    /// loading it (which replays it, as updates). Returns the options it
    /// offers, when it says.
    pub async fn reopen_session(
        &self,
        caps: &Capabilities,
        id: &str,
        cwd: &Path,
        mcp_servers: &[Value],
    ) -> Result<Option<Vec<Value>>, AcpError> {
        let cx = self.cx().await?;
        let servers = servers(mcp_servers)?;
        let cwd: PathBuf = cwd.to_path_buf();
        let answered = if caps.resume_session {
            let request = ResumeSessionRequest::new(SessionId::new(id), cwd).mcp_servers(servers);
            tokio::time::timeout(SETUP_TIMEOUT, cx.send_request(request).block_task())
                .await
                .map(|r| r.map(|a| a.config_options.as_deref().map(options_json)))
        } else if caps.load_session {
            let request = LoadSessionRequest::new(SessionId::new(id), cwd).mcp_servers(servers);
            tokio::time::timeout(SETUP_TIMEOUT, cx.send_request(request).block_task())
                .await
                .map(|r| r.map(|a| a.config_options.as_deref().map(options_json)))
        } else {
            return Err(AcpError::Rpc {
                code: i32::from(ErrorCode::MethodNotFound) as i64,
                message: "the agent can't pick a session up again".to_string(),
            });
        };
        match answered {
            Err(_) => Err(AcpError::Timeout("picking a session up")),
            Ok(Err(err)) => Err(self.error(err).await),
            Ok(Ok(options)) => Ok(options),
        }
    }

    /// Sends a prompt and waits for the turn to end; returns why it ended
    /// ("end_turn", "cancelled", …).
    pub async fn prompt(&self, session: &str, text: &str) -> Result<String, AcpError> {
        let cx = self.cx().await?;
        let request = PromptRequest::new(
            SessionId::new(session),
            vec![ContentBlock::Text(TextContent::new(text))],
        );
        match cx.send_request(request).block_task().await {
            Ok(answer) => Ok(serde_json::to_value(answer.stop_reason)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_else(|| "end_turn".to_string())),
            Err(err) => Err(self.error(err).await),
        }
    }

    /// Asks the agent to stop the turn in `session`; the prompt then ends,
    /// "cancelled".
    pub fn cancel(&self, session: &str) {
        if let Some(Some(cx)) = self.cx.get() {
            let _ = cx.send_notification(CancelNotification::new(SessionId::new(session)));
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.child.as_ref().and_then(|c| c.id()) {
            // SAFETY: signals the process group `spawn` created, whose
            // leader this connection still owns.
            unsafe { libc::killpg(pid as libc::pid_t, libc::SIGTERM) };
        }
    }
}

/// MCP servers given as JSON, as the protocol's.
fn servers(servers: &[Value]) -> Result<Vec<McpServer>, AcpError> {
    servers
        .iter()
        .map(|server| {
            serde_json::from_value(server.clone()).map_err(|e| AcpError::Rpc {
                code: i32::from(ErrorCode::InvalidParams) as i64,
                message: format!("an MCP server the agent was to be given is not one: {e}"),
            })
        })
        .collect()
}

/// The text of an update that carries some: a chunk of the agent's message.
pub fn message_text(update: &Value) -> Option<&str> {
    match update["sessionUpdate"].as_str()? {
        "agent_message_chunk" => update.pointer("/content/text")?.as_str(),
        _ => None,
    }
}

/// A session's options, as JSON: what clients are shown, as the protocol has
/// them.
fn options_json(options: &[SessionConfigOption]) -> Vec<Value> {
    options
        .iter()
        .filter_map(|o| serde_json::to_value(o).ok())
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, duplex, split};

    /// The agent's end of a connection: reads what the client sends, line by
    /// line, and writes back.
    pub(crate) struct FakeAgent {
        lines: tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
        writer: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    }

    impl FakeAgent {
        pub(crate) async fn next(&mut self) -> Value {
            let line = self.lines.next_line().await.unwrap().unwrap();
            serde_json::from_str(&line).unwrap()
        }

        pub(crate) async fn send(&mut self, message: Value) {
            let mut line = message.to_string();
            line.push('\n');
            self.writer.write_all(line.as_bytes()).await.unwrap();
        }

        pub(crate) async fn answer(&mut self, request: &Value, result: Value) {
            self.send(json!({ "jsonrpc": "2.0", "id": request["id"], "result": result }))
                .await;
        }
    }

    pub(crate) fn pair() -> (Connection, mpsc::UnboundedReceiver<Incoming>, FakeAgent) {
        let (client, agent) = duplex(64 * 1024);
        let (client_read, client_write) = split(client);
        let (agent_read, agent_write) = split(agent);
        let (connection, incoming) = Connection::over(client_read, client_write);
        let fake = FakeAgent {
            lines: BufReader::new(agent_read).lines(),
            writer: agent_write,
        };
        (connection, incoming, fake)
    }

    #[tokio::test]
    async fn a_session_is_set_up_and_a_turn_runs_to_its_end() {
        let (client, mut incoming, mut agent) = pair();
        let caps = tokio::spawn(async move {
            let caps = client.initialize().await.unwrap();
            let (session, _) = client
                .new_session(
                    Path::new("/app"),
                    &[json!({ "type": "http", "name": "encore", "url": "http://127.0.0.1:9400/mcp", "headers": [] })],
                )
                .await
                .unwrap();
            let stop = client.prompt(&session, "discover").await.unwrap();
            (caps, session, stop)
        });

        let init = agent.next().await;
        assert_eq!(init["method"], "initialize");
        assert_eq!(init["params"]["protocolVersion"], 1);
        assert_eq!(init["params"]["clientCapabilities"]["terminal"], false);
        agent
            .answer(
                &init,
                json!({
                    "protocolVersion": 1,
                    "agentCapabilities": {
                        "loadSession": true,
                        "mcpCapabilities": { "http": true },
                        "sessionCapabilities": { "resume": {} }
                    },
                    "agentInfo": { "name": "fake", "title": "Fake Agent", "version": "1.0.0" }
                }),
            )
            .await;

        let new = agent.next().await;
        assert_eq!(new["method"], "session/new");
        assert_eq!(new["params"]["cwd"], "/app");
        agent.answer(&new, json!({ "sessionId": "s-1" })).await;

        let prompt = agent.next().await;
        assert_eq!(prompt["method"], "session/prompt");
        assert_eq!(prompt["params"]["prompt"][0]["text"], "discover");
        agent
            .send(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "s-1",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "Reading the repository." }
                    }
                }
            }))
            .await;
        // The agent asks before acting, and is answered.
        agent
            .send(json!({
                "jsonrpc": "2.0",
                "id": 99,
                "method": "session/request_permission",
                "params": {
                    "sessionId": "s-1",
                    "toolCall": { "toolCallId": "t1", "kind": "execute" },
                    "options": [{ "optionId": "yes", "name": "Allow", "kind": "allow_once" }]
                }
            }))
            .await;
        // And asks for something the client does not offer.
        agent
            .send(
                json!({ "jsonrpc": "2.0", "id": 100, "method": "fs/read_text_file", "params": {} }),
            )
            .await;

        match incoming.recv().await.unwrap() {
            Incoming::Update { session, update } => {
                assert_eq!(session, "s-1");
                assert_eq!(message_text(&update), Some("Reading the repository."));
            }
            other => panic!("{other:?}"),
        }
        match incoming.recv().await.unwrap() {
            Incoming::Permission { answer, .. } => answer.select("yes"),
            other => panic!("{other:?}"),
        }
        // The refusal is sent at once; the permission's answer when given.
        let (first, second) = (agent.next().await, agent.next().await);
        let (allowed, refused) = match first["id"] == 99 {
            true => (first, second),
            false => (second, first),
        };
        assert_eq!(allowed["result"]["outcome"]["optionId"], "yes");
        assert_eq!(refused["id"], 100);
        assert_eq!(refused["error"]["code"], -32601);

        agent
            .answer(&prompt, json!({ "stopReason": "end_turn" }))
            .await;
        let (caps, session, stop) = caps.await.unwrap();
        assert!(caps.load_session && caps.resume_session && caps.mcp_http);
        assert_eq!(caps.name, "Fake Agent");
        assert_eq!(session, "s-1");
        assert_eq!(stop, "end_turn");
    }

    #[tokio::test]
    async fn an_agent_that_goes_away_fails_what_waits_on_it() {
        let (client, mut incoming, agent) = pair();
        let waiting = tokio::spawn(async move { client.prompt("s-1", "hello").await });
        drop(agent);
        let err = waiting.await.unwrap().unwrap_err();
        assert!(matches!(err, AcpError::Gone(_)), "{err:?}");
        assert!(matches!(incoming.recv().await, Some(Incoming::Gone(_))));
    }

    #[tokio::test]
    async fn an_error_answer_is_the_agents_error() {
        let (client, _incoming, mut agent) = pair();
        let waiting = tokio::spawn(async move { client.new_session(Path::new("/app"), &[]).await });
        let new = agent.next().await;
        agent
            .send(json!({
                "jsonrpc": "2.0",
                "id": new["id"],
                "error": { "code": AUTH_REQUIRED, "message": "sign in first" }
            }))
            .await;
        assert_eq!(
            waiting.await.unwrap().unwrap_err(),
            AcpError::Rpc {
                code: AUTH_REQUIRED,
                message: "sign in first".into()
            }
        );
    }
}
