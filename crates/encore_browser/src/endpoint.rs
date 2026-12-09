//! The endpoint a test's tool connects to: the browser's DevTools Protocol,
//! passed through.
//!
//! Every message goes on as it came, in order. Passing through here lets
//! Encore do three things no tool is asked for:
//!
//! - **Read what the test has the browser do.** A click, a key, a
//!   navigation is a command of the protocol, whichever tool sends it and in
//!   whichever language. Each becomes an action of the test's
//!   [`Timeline`], named by what it was done to.
//! - **Hold a new page back** until the recorder has it, so that nothing a
//!   page does is before its recording begins.
//! - **Answer commands of its own**, `Encore.*`, which an adapter sends to
//!   say which statement of the test is running. They arrive in order with
//!   the commands that statement causes, so no clock is needed to tell
//!   which action is which statement's.
//!
//! The same commands are taken over plain HTTP, for a test with no hold on
//! its tool's connection: `POST /encore/<token>/stepBegin`, with the
//! command's parameters as a JSON body, answered with its result. A test
//! that waits for the answer before it has the browser do anything is in
//! order all the same: the browser is told nothing until the step has
//! begun.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use http::{Request, Response, StatusCode};
use http_body_util::Full;
use hyper::body::Incoming;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_util::sync::CancellationToken;

use crate::recorder::{Element, Recorder, ws_config};
use crate::timeline::{SpanId, Timeline, hex_id, parse_id};

/// How long a new page is held back for the recorder to have it.
const READY_WAIT: Duration = Duration::from_secs(3);

/// The most of what is typed that an action's name shows.
const TYPED_SHOWN: usize = 40;

struct Shared {
    upstream: String,
    token: String,
    recorder: Arc<Recorder>,
    timeline: Arc<Timeline>,
    /// What `Encore.info` answers.
    info: Value,
    /// Whether a page the test closes has its picture taken first.
    pictures: bool,
    /// The run of typing under way, whichever connection it is typed on: a
    /// statement's end ends it, however the statement is reported.
    typing: Mutex<Option<Typing>>,
}

impl Shared {
    fn end_typing(&self) {
        let typing = self.typing.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(typing) = typing {
            self.timeline.end_action(typing.action, None);
        }
    }

    /// Answers a command of Encore's own, `Encore.<command>`. `None` for
    /// one there is none of.
    fn command(&self, command: &str, params: &Value) -> Option<Value> {
        match command {
            "info" => Some(self.info.clone()),
            "stepBegin" => {
                self.end_typing();
                let name = params["name"].as_str().unwrap_or("step").to_string();
                let mut attributes = Vec::new();
                if let Some(file) = params["file"].as_str().filter(|file| !file.is_empty()) {
                    attributes.push(("code.file.path".to_string(), file.to_string()));
                    if let Some(line) = params["line"].as_i64() {
                        attributes.push(("code.line.number".to_string(), line.to_string()));
                    }
                }
                let step = self.timeline.begin_step(name, attributes);
                Some(json!({"id": hex_id(&step)}))
            }
            "stepEnd" => {
                self.end_typing();
                if let Some(step) = params["id"].as_str().and_then(parse_id) {
                    let error = params["error"]
                        .as_str()
                        .filter(|error| !error.is_empty())
                        .map(str::to_string);
                    if params["discard"] == true {
                        self.timeline.discard_step(step);
                    } else {
                        self.timeline.end_step(step, error);
                    }
                }
                Some(json!({}))
            }
            _ => None,
        }
    }
}

/// The endpoint, listening. Ends with its [`CancellationToken`].
pub struct Endpoint {
    /// What a tool connects to: `ws://127.0.0.1:<port>/devtools/browser/<token>`.
    pub ws_url: String,
}

impl Endpoint {
    /// Starts the endpoint for the browser at `upstream`, its DevTools
    /// WebSocket.
    pub async fn start(
        upstream: String,
        recorder: Arc<Recorder>,
        timeline: Arc<Timeline>,
        info: Value,
        pictures: bool,
        cancel: CancellationToken,
    ) -> std::io::Result<Endpoint> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let addr = listener.local_addr()?;
        let token: String = (0..16)
            .map(|_| format!("{:02x}", rand::random::<u8>()))
            .collect();
        let ws_url = format!("ws://{addr}/devtools/browser/{token}");
        let shared = Arc::new(Shared {
            upstream,
            token,
            recorder,
            timeline,
            info,
            pictures,
            typing: Mutex::default(),
        });
        tokio::spawn(async move {
            loop {
                let stream = tokio::select! {
                    _ = cancel.cancelled() => return,
                    accepted = listener.accept() => match accepted {
                        Ok((stream, _)) => stream,
                        Err(_) => continue,
                    },
                };
                let _ = stream.set_nodelay(true);
                let shared = shared.clone();
                let cancel = cancel.clone();
                tokio::spawn(async move {
                    let serving = cancel.clone();
                    let service = hyper::service::service_fn(move |request| {
                        let shared = shared.clone();
                        let cancel = serving.clone();
                        async move { Ok::<_, Infallible>(serve(shared, request, cancel).await) }
                    });
                    let conn = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .with_upgrades();
                    tokio::select! {
                        _ = cancel.cancelled() => {}
                        _ = conn => {}
                    }
                });
            }
        });
        Ok(Endpoint { ws_url })
    }
}

fn plain(status: StatusCode, body: String, kind: &'static str) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::from(body)));
    *response.status_mut() = status;
    response.headers_mut().insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static(kind),
    );
    response
}

/// The most a command sent over HTTP may be, in bytes.
const MAX_COMMAND: usize = 1024 * 1024;

async fn serve(
    shared: Arc<Shared>,
    request: Request<Incoming>,
    cancel: CancellationToken,
) -> Response<Full<Bytes>> {
    let path = request.uri().path().trim_end_matches('/').to_string();
    // A command of Encore's own, over HTTP.
    if let Some(command) = path.strip_prefix(&format!("/encore/{}/", shared.token)) {
        use http_body_util::BodyExt as _;
        let command = command.to_string();
        if request.method() != http::Method::POST {
            return plain(
                StatusCode::METHOD_NOT_ALLOWED,
                "a command is sent with POST".to_string(),
                "text/plain; charset=utf-8",
            );
        }
        let body = http_body_util::Limited::new(request.into_body(), MAX_COMMAND)
            .collect()
            .await
            .map(|body| body.to_bytes())
            .unwrap_or_default();
        let params = match body.is_empty() {
            true => Value::Null,
            false => serde_json::from_slice(&body).unwrap_or(Value::Null),
        };
        return match shared.command(&command, &params) {
            Some(result) => plain(StatusCode::OK, result.to_string(), "application/json"),
            None => plain(
                StatusCode::NOT_FOUND,
                format!("there is no command {command:?}: there is info, stepBegin and stepEnd"),
                "text/plain; charset=utf-8",
            ),
        };
    }
    let key = request.headers().get("sec-websocket-key").cloned();
    let (true, Some(key)) = (path == format!("/devtools/browser/{}", shared.token), key) else {
        return plain(
            StatusCode::NOT_FOUND,
            "this is the browser of a system test: connect a DevTools Protocol client to the \
             WebSocket address the test was given"
                .to_string(),
            "text/plain; charset=utf-8",
        );
    };
    let accept = derive_accept_key(key.as_bytes());
    tokio::spawn(async move {
        let Ok(upgraded) = hyper::upgrade::on(request).await else {
            return;
        };
        let client = WebSocketStream::from_raw_socket(
            TokioIo::new(upgraded),
            Role::Server,
            Some(ws_config()),
        )
        .await;
        if let Err(err) = connection(shared, client, cancel).await {
            tracing::debug!(error = %err, "browser endpoint: connection ended");
        }
    });
    let mut response = Response::new(Full::new(Bytes::new()));
    *response.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
    let headers = response.headers_mut();
    headers.insert(
        http::header::UPGRADE,
        http::HeaderValue::from_static("websocket"),
    );
    headers.insert(
        http::header::CONNECTION,
        http::HeaderValue::from_static("Upgrade"),
    );
    if let Ok(accept) = http::HeaderValue::from_str(&accept) {
        headers.insert("sec-websocket-accept", accept);
    }
    response
}

/// What is awaited of a command the tool sent: its answer ends an action.
struct Awaited {
    action: SpanId,
}

/// A run of typing, which is one action however many keys it is.
struct Typing {
    action: SpanId,
    target: String,
    text: String,
    into: Option<Element>,
}

/// What one connection knows of what its tool is doing.
#[derive(Default)]
struct Doing {
    /// The tool's sessions, each to its target.
    sessions: HashMap<String, String>,
    awaited: HashMap<i64, Awaited>,
    /// The click begun by a button going down, by the tool's session.
    pressed: HashMap<String, SpanId>,
}

struct Conn {
    shared: Arc<Shared>,
    doing: Mutex<Doing>,
}

/// The parts of a message that say what it is, read without reading the
/// rest: most are passed on unread.
#[derive(serde::Deserialize)]
struct Head<'a> {
    id: Option<i64>,
    #[serde(borrow)]
    method: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow, rename = "sessionId")]
    session: Option<std::borrow::Cow<'a, str>>,
}

async fn connection<S>(
    shared: Arc<Shared>,
    client: WebSocketStream<S>,
    cancel: CancellationToken,
) -> Result<(), String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (browser, _) =
        tokio_tungstenite::connect_async_with_config(&shared.upstream, Some(ws_config()), true)
            .await
            .map_err(|err| format!("could not connect to the browser: {err}"))?;
    let (mut to_browser, mut from_browser) = browser.split();
    let (mut to_client, mut from_client) = client.split();
    // Both directions write to the tool: what the browser says, and the
    // answers to the commands that are Encore's own.
    let (answers, mut answered) = mpsc::unbounded_channel::<Message>();
    let conn = Arc::new(Conn {
        shared,
        doing: Mutex::default(),
    });
    let done = cancel.child_token();

    let writing = done.clone();
    let writer = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = writing.cancelled() => break,
                message = answered.recv() => match message {
                    Some(message) => {
                        if to_client.send(message).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                },
            }
        }
        let _ = to_client.close().await;
    });

    let down = {
        let (conn, answers, done) = (conn.clone(), answers.clone(), done.clone());
        tokio::spawn(async move {
            loop {
                let message = tokio::select! {
                    _ = done.cancelled() => break,
                    message = from_browser.next() => message,
                };
                let Some(Ok(message)) = message else { break };
                if let Message::Text(text) = &message {
                    conn.browser_said(text.as_str()).await;
                }
                if matches!(message, Message::Close(_)) || answers.send(message).is_err() {
                    break;
                }
            }
            done.cancel();
        })
    };

    loop {
        let message = tokio::select! {
            _ = done.cancelled() => break,
            message = from_client.next() => message,
        };
        let Some(Ok(message)) = message else { break };
        match message {
            Message::Text(text) => {
                if let Some(answer) = conn.tool_said(text.as_str()).await {
                    let _ = answers.send(Message::text(answer));
                    continue;
                }
                if to_browser.send(Message::Text(text)).await.is_err() {
                    break;
                }
            }
            Message::Close(_) => break,
            other => {
                if to_browser.send(other).await.is_err() {
                    break;
                }
            }
        }
    }
    done.cancel();
    conn.end_typing();
    let _ = to_browser.close().await;
    let _ = down.await;
    let _ = writer.await;
    Ok(())
}

impl Conn {
    fn doing(&self) -> std::sync::MutexGuard<'_, Doing> {
        self.doing.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn end_typing(&self) {
        self.shared.end_typing();
    }

    fn typing(&self) -> std::sync::MutexGuard<'_, Option<Typing>> {
        self.shared.typing.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Reads a message of the browser's before it is passed on to the tool.
    async fn browser_said(&self, text: &str) {
        let Ok(head) = serde_json::from_str::<Head>(text) else {
            return;
        };
        if let Some(id) = head.id {
            let Some(awaited) = self.doing().awaited.remove(&id) else {
                return;
            };
            let error = serde_json::from_str::<Value>(text).ok().and_then(|answer| {
                answer["error"]["message"]
                    .as_str()
                    .or_else(|| answer["result"]["errorText"].as_str())
                    .filter(|why| !why.is_empty())
                    .map(str::to_string)
            });
            self.shared.timeline.end_action(awaited.action, error);
            return;
        }
        match head.method.as_deref() {
            Some("Target.attachedToTarget") => {
                let Ok(event) = serde_json::from_str::<Value>(text) else {
                    return;
                };
                let params = &event["params"];
                let info = &params["targetInfo"];
                let (Some(session), Some(target)) =
                    (params["sessionId"].as_str(), info["targetId"].as_str())
                else {
                    return;
                };
                self.doing()
                    .sessions
                    .insert(session.to_string(), target.to_string());
                if matches!(info["type"].as_str(), Some("page" | "iframe")) {
                    self.shared.recorder.wait_ready(target, READY_WAIT).await;
                }
            }
            Some("Target.detachedFromTarget") => {
                let Ok(event) = serde_json::from_str::<Value>(text) else {
                    return;
                };
                if let Some(session) = event["params"]["sessionId"].as_str() {
                    self.doing().sessions.remove(session);
                }
            }
            _ => {}
        }
    }

    /// Reads a command of the tool's before it is passed on to the browser.
    /// `Some` is the answer to one that is not passed on.
    async fn tool_said(&self, text: &str) -> Option<String> {
        let head = serde_json::from_str::<Head>(text).ok()?;
        let method = head.method.as_deref()?;
        let id = head.id?;
        let timeline = &self.shared.timeline;
        let answer = |result: Value| {
            let mut answer = json!({"id": id, "result": result});
            if let Some(session) = &head.session {
                answer["sessionId"] = json!(session);
            }
            Some(answer.to_string())
        };
        let params = || {
            serde_json::from_str::<Value>(text)
                .map(|mut command| command["params"].take())
                .unwrap_or(Value::Null)
        };
        let target = || {
            let session = head.session.as_deref()?;
            self.doing().sessions.get(session).cloned()
        };
        match method {
            command if command.starts_with("Encore.") => {
                match self.shared.command(&command["Encore.".len()..], &params()) {
                    Some(result) => answer(result),
                    None => {
                        let mut refused = json!({
                            "id": id,
                            "error": {"code": -32601, "message": format!("'{command}' wasn't found")},
                        });
                        if let Some(session) = &head.session {
                            refused["sessionId"] = json!(session);
                        }
                        Some(refused.to_string())
                    }
                }
            }
            // A page the test closes is gone when the test has ended:
            // how it was left is taken now.
            "Target.closeTarget" | "Target.disposeBrowserContext" | "Page.close"
                if self.shared.pictures =>
            {
                let params = params();
                let closing = match method {
                    "Target.closeTarget" => (params["targetId"].as_str().map(str::to_string), None),
                    "Page.close" => (target(), None),
                    _ => (
                        None,
                        params["browserContextId"].as_str().map(str::to_string),
                    ),
                };
                self.end_typing();
                self.shared
                    .recorder
                    .about_to_close(|target, context| {
                        closing.0.as_deref() == Some(target)
                            || closing.1.as_deref() == Some(context)
                    })
                    .await;
                None
            }
            // The browser is the session's to end: it is kept for a picture
            // of how a failed test left it.
            "Browser.close" => answer(json!({})),
            "Page.navigate" | "Page.reload" | "Page.navigateToHistoryEntry" => {
                self.end_typing();
                let params = params();
                let (name, attributes) = match method {
                    "Page.navigate" => navigation(params["url"].as_str().unwrap_or_default()),
                    "Page.reload" => ("reload".to_string(), vec![]),
                    _ => ("navigate history".to_string(), vec![]),
                };
                let action = timeline.begin_action(name, attributes);
                self.doing().awaited.insert(id, Awaited { action });
                None
            }
            "Input.dispatchMouseEvent" => {
                let params = params();
                match params["type"].as_str() {
                    Some("mousePressed") => {
                        self.end_typing();
                        let at = match (target(), params["x"].as_f64(), params["y"].as_f64()) {
                            (Some(target), Some(x), Some(y)) => {
                                self.shared.recorder.element_at(&target, x, y).await
                            }
                            _ => None,
                        };
                        let verb = match (params["button"].as_str(), params["clickCount"].as_i64())
                        {
                            (Some("right"), _) => "right-click",
                            (_, Some(2)) => "double-click",
                            _ => "click",
                        };
                        let action = timeline.begin_action(
                            named(verb, at.as_ref()),
                            element_attributes(at.as_ref()),
                        );
                        if let Some(session) = &head.session {
                            self.doing().pressed.insert(session.to_string(), action);
                        }
                    }
                    Some("mouseReleased") => {
                        let pressed = head
                            .session
                            .as_deref()
                            .and_then(|session| self.doing().pressed.remove(session));
                        if let Some(action) = pressed {
                            self.doing().awaited.insert(id, Awaited { action });
                        }
                    }
                    _ => {}
                }
                None
            }
            "Input.dispatchTouchEvent" => {
                let params = params();
                match params["type"].as_str() {
                    Some("touchStart") => {
                        self.end_typing();
                        let point = &params["touchPoints"][0];
                        let at = match (target(), point["x"].as_f64(), point["y"].as_f64()) {
                            (Some(target), Some(x), Some(y)) => {
                                self.shared.recorder.element_at(&target, x, y).await
                            }
                            _ => None,
                        };
                        let action = timeline.begin_action(
                            named("tap", at.as_ref()),
                            element_attributes(at.as_ref()),
                        );
                        if let Some(session) = &head.session {
                            self.doing().pressed.insert(session.to_string(), action);
                        }
                    }
                    Some("touchEnd") => {
                        let pressed = head
                            .session
                            .as_deref()
                            .and_then(|session| self.doing().pressed.remove(session));
                        if let Some(action) = pressed {
                            self.doing().awaited.insert(id, Awaited { action });
                        }
                    }
                    _ => {}
                }
                None
            }
            "Input.insertText" => {
                let text = params()["text"].as_str().unwrap_or_default().to_string();
                self.typed(target(), &text).await;
                None
            }
            "Input.dispatchKeyEvent" => {
                let params = params();
                // A tool that types a character as an event of its own,
                // with its key's going down said apart.
                if params["type"].as_str() == Some("char") {
                    let text = params["text"].as_str().unwrap_or_default();
                    if !text.is_empty() && !text.chars().any(char::is_control) {
                        self.typed(target(), text).await;
                    }
                    return None;
                }
                if !matches!(params["type"].as_str(), Some("keyDown" | "rawKeyDown")) {
                    return None;
                }
                let key = params["key"].as_str().unwrap_or_default();
                let text = params["text"].as_str().unwrap_or_default();
                let held = params["modifiers"].as_i64().unwrap_or(0);
                // Alt, Ctrl and Meta make a key a command, not a character.
                let command = held & (1 | 2 | 4) != 0;
                if !command && !text.is_empty() && !text.chars().any(char::is_control) {
                    self.typed(target(), text).await;
                } else if key.chars().count() > 1 || command {
                    if matches!(key, "Shift" | "Control" | "Alt" | "Meta" | "") {
                        return None;
                    }
                    self.end_typing();
                    let mut chord = String::new();
                    for (bit, name) in [(2, "Control"), (1, "Alt"), (4, "Meta"), (8, "Shift")] {
                        if held & bit != 0 && (command || key.chars().count() > 1) {
                            chord.push_str(name);
                            chord.push('+');
                        }
                    }
                    let action = timeline.begin_action(
                        format!("press {chord}{key}"),
                        vec![("encore.browser.key".to_string(), key.to_string())],
                    );
                    self.doing().awaited.insert(id, Awaited { action });
                }
                None
            }
            _ => None,
        }
    }

    /// The tool typed `text` into the target `target`: one more piece of the
    /// run of typing under way, or the first of a new one.
    async fn typed(&self, target: Option<String>, text: &str) {
        if text.is_empty() {
            return;
        }
        let target = target.unwrap_or_default();
        // Asked for each piece: the focus moves without a click, as on Tab
        // or when a tool fills one field after another, and what is typed
        // into a password field must never be put down to the one before.
        let into = self.shared.recorder.focused(&target).await;
        let going = self.typing().as_ref().is_some_and(|typing| {
            typing.target == target && same_element(typing.into.as_ref(), into.as_ref())
        });
        if !going {
            self.end_typing();
            let action = self.shared.timeline.begin_action(
                typing_name("", into.as_ref()),
                element_attributes(into.as_ref()),
            );
            *self.typing() = Some(Typing {
                action,
                target,
                text: String::new(),
                into,
            });
        }
        let mut typing = self.typing();
        if let Some(typing) = typing.as_mut() {
            typing.text.push_str(text);
            let name = typing_name(&typing.text, typing.into.as_ref());
            self.shared.timeline.rename_action(typing.action, name);
        }
    }
}

/// The action of a navigation to `url`: named by the URL as a request's
/// span records one, without what in it is a credential.
fn navigation(url: &str) -> (String, Vec<(String, String)>) {
    let url = crate::proxy::recorded_url(url);
    (
        format!("navigate {url}"),
        vec![("url.full".to_string(), url)],
    )
}

/// Whether two answers of what has the focus are of one element.
fn same_element(a: Option<&Element>, b: Option<&Element>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => {
            a.node == b.node && a.secret == b.secret && a.describe() == b.describe()
        }
        (None, None) => true,
        _ => false,
    }
}

/// `click button "Pay"`.
fn named(verb: &str, element: Option<&Element>) -> String {
    match element {
        Some(element) => format!("{verb} {}", element.describe()),
        None => verb.to_string(),
    }
}

/// `type "ada@example.com" into textbox "Email"`. What is typed into a
/// password field is not shown.
fn typing_name(text: &str, into: Option<&Element>) -> String {
    let shown = if into.is_some_and(|element| element.secret) {
        "•".repeat(text.chars().count().min(8))
    } else if text.chars().count() > TYPED_SHOWN {
        let cut: String = text.chars().take(TYPED_SHOWN - 1).collect();
        format!("{cut}…")
    } else {
        text.to_string()
    };
    match into {
        Some(element) => format!("type {shown:?} into {}", element.describe()),
        None => format!("type {shown:?}"),
    }
}

fn element_attributes(element: Option<&Element>) -> Vec<(String, String)> {
    let Some(element) = element else {
        return vec![];
    };
    let mut attributes = vec![("encore.browser.element".to_string(), element.describe())];
    if element.node >= 0 {
        attributes.push(("encore.browser.node".to_string(), element.node.to_string()));
    }
    attributes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_typed_into_a_password_field_is_not_shown() {
        let field = |secret| Element {
            role: "textbox".into(),
            name: "Password".into(),
            secret,
            ..Default::default()
        };
        assert_eq!(
            typing_name("hunter2", Some(&field(true))),
            "type \"•••••••\" into textbox \"Password\""
        );
        assert_eq!(
            typing_name("ada", Some(&field(false))),
            "type \"ada\" into textbox \"Password\""
        );
        assert_eq!(
            typing_name(&"x".repeat(60), None).chars().count(),
            5 + 2 + 40
        );
    }

    #[test]
    fn a_navigation_is_recorded_without_its_credentials() {
        let (name, attributes) =
            navigation("http://ada:hunter2@localhost:5173/callback?code=4%2FP7q&state=xyz");
        assert_eq!(
            name,
            "navigate http://localhost:5173/callback?code=REDACTED&state=xyz"
        );
        assert_eq!(
            attributes,
            [(
                "url.full".to_string(),
                "http://localhost:5173/callback?code=REDACTED&state=xyz".to_string()
            )]
        );
    }

    #[test]
    fn a_message_s_head_is_read_without_the_rest() {
        let head: Head = serde_json::from_str(
            r#"{"id":7,"method":"Page.navigate","params":{"url":"x"},"sessionId":"S"}"#,
        )
        .unwrap();
        assert_eq!(head.id, Some(7));
        assert_eq!(head.method.as_deref(), Some("Page.navigate"));
        assert_eq!(head.session.as_deref(), Some("S"));
    }
}
