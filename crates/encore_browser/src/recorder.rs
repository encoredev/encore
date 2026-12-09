//! The recorder: Encore's own connection to a test's browser, beside the
//! one the test's tool has.
//!
//! It attaches to every page as the page is made, and gives each document a
//! script that records it — rrweb, which serializes the DOM and then every
//! change to it — in a world of its own, so that the page's scripts see none
//! of it. The events come back over the protocol (a binding), not over the
//! network. It also hears what a page says went wrong: errors on its
//! console, exceptions nothing caught, requests that failed before they
//! were sent.
//!
//! Its sessions are its own: what it turns on in a page, the tool's session
//! on that page neither sees nor loses.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

use crate::timeline::Timeline;

/// The world the recording script runs in, in every document.
const WORLD: &str = "__encore";
/// The binding the script hands its events to.
const BINDING: &str = "__encoreEmit";

/// How long a command to the browser may take.
const CALL_TIMEOUT: Duration = Duration::from_secs(10);
/// How long saying what is at a point of a page may take: it holds up the
/// click it is asked for.
const DESCRIBE_TIMEOUT: Duration = Duration::from_millis(500);
/// How long a picture of a page may take.
const SHOT_TIMEOUT: Duration = Duration::from_secs(5);
/// The most a browser's recording may hold, in bytes of events: past it the
/// recording stops, and says so.
const MAX_BYTES: usize = 256 * 1024 * 1024;

fn script() -> String {
    format!(
        "{}\n;{}",
        include_str!("../vendor/rrweb-record.min.js"),
        include_str!("record.js")
    )
}

/// The limits of the WebSocket to a browser: none, since a message holds as
/// much as a page gives it, such as a picture of itself.
pub(crate) fn ws_config() -> tokio_tungstenite::tungstenite::protocol::WebSocketConfig {
    tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(None)
        .max_frame_size(None)
}

/// What a page recorded.
#[derive(Debug, Clone, Default)]
pub struct Page {
    /// The address it was last at.
    pub url: String,
    /// rrweb's events, each as the JSON the script wrote.
    pub events: Vec<String>,
}

/// An element of a page, as a person would name it.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(default)]
pub struct Element {
    pub tag: String,
    pub role: String,
    pub name: String,
    pub id: String,
    pub testid: String,
    /// Whether what is typed into it is a secret.
    pub secret: bool,
    /// Its id in the page's recording, or -1.
    pub node: i64,
}

impl Element {
    /// `button "Pay"`, `textbox "Email"`, `div#cart`.
    pub fn describe(&self) -> String {
        let what = if self.role.is_empty() {
            &self.tag
        } else {
            &self.role
        };
        if !self.name.is_empty() {
            format!("{what} {:?}", self.name)
        } else if !self.testid.is_empty() {
            format!("{what} [{}]", self.testid)
        } else if !self.id.is_empty() {
            format!("{what}#{}", self.id)
        } else {
            what.clone()
        }
    }
}

struct Target {
    /// The recorder's session on it.
    session: String,
    /// `page` or `iframe`.
    kind: String,
    /// Whether the session is set up: the tool may be told of the target.
    ready: bool,
    /// The recording world's context in the target's main frame.
    context: Option<i64>,
    /// Its place in [`State::pages`], for a page.
    page: Option<usize>,
    /// The browser context it is in, by the browser's id.
    context_id: String,
}

#[derive(Default)]
struct State {
    targets: HashMap<String, Target>,
    /// The recorder's sessions, each to its target.
    sessions: HashMap<String, String>,
    pages: Vec<Page>,
    bytes: usize,
    truncated: bool,
    /// The requests under way, by the browser's id: what each is.
    requests: HashMap<String, String>,
    /// A picture of each page the test has closed, taken as it was about
    /// to be: by its place in [`State::pages`], with its address.
    closed: std::collections::BTreeMap<usize, (String, Vec<u8>)>,
}

type Answer = Result<Value, String>;

/// See the module docs.
pub struct Recorder {
    out: mpsc::UnboundedSender<String>,
    next: AtomicU64,
    pending: Mutex<HashMap<u64, oneshot::Sender<Answer>>>,
    state: Mutex<State>,
    ready: Notify,
    timeline: Arc<Timeline>,
}

impl Recorder {
    /// Connects to the browser at `ws_url` and begins recording every page
    /// it has and makes, until `cancel`.
    pub async fn connect(
        ws_url: &str,
        timeline: Arc<Timeline>,
        cancel: CancellationToken,
    ) -> Result<Arc<Recorder>, String> {
        let (ws, _) = tokio_tungstenite::connect_async_with_config(ws_url, Some(ws_config()), true)
            .await
            .map_err(|err| format!("could not connect to the browser: {err}"))?;
        let (mut sink, mut stream) = ws.split();
        let (out, mut outgoing) = mpsc::unbounded_channel::<String>();
        let recorder = Arc::new(Recorder {
            out,
            next: AtomicU64::new(1),
            pending: Mutex::default(),
            state: Mutex::default(),
            ready: Notify::new(),
            timeline,
        });

        let writing = cancel.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = writing.cancelled() => break,
                    message = outgoing.recv() => match message {
                        Some(text) => {
                            if sink.send(Message::text(text)).await.is_err() {
                                break;
                            }
                        }
                        None => break,
                    },
                }
            }
            let _ = sink.close().await;
        });

        let reading = recorder.clone();
        tokio::spawn(async move {
            loop {
                let message = tokio::select! {
                    _ = cancel.cancelled() => break,
                    message = stream.next() => message,
                };
                let Some(Ok(message)) = message else { break };
                let Message::Text(text) = message else {
                    continue;
                };
                let Ok(value) = serde_json::from_str::<Value>(text.as_str()) else {
                    continue;
                };
                reading.clone().received(value);
            }
            // Whoever waits for an answer hears there is none coming.
            reading.lock_pending().clear();
        });

        recorder
            .call(
                "Target.setAutoAttach",
                json!({"autoAttach": true, "waitForDebuggerOnStart": false, "flatten": true}),
                None,
            )
            .await?;
        Ok(recorder)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_pending(&self) -> std::sync::MutexGuard<'_, HashMap<u64, oneshot::Sender<Answer>>> {
        self.pending.lock().unwrap_or_else(|e| e.into_inner())
    }

    async fn call(&self, method: &str, params: Value, session: Option<&str>) -> Answer {
        self.call_within(method, params, session, CALL_TIMEOUT)
            .await
    }

    async fn call_within(
        &self,
        method: &str,
        params: Value,
        session: Option<&str>,
        timeout: Duration,
    ) -> Answer {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let mut message = json!({"id": id, "method": method, "params": params});
        if let Some(session) = session {
            message["sessionId"] = json!(session);
        }
        let (tx, rx) = oneshot::channel();
        self.lock_pending().insert(id, tx);
        if self.out.send(message.to_string()).is_err() {
            self.lock_pending().remove(&id);
            return Err(format!("{method}: the browser has gone"));
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(answer)) => answer.map_err(|err| format!("{method}: {err}")),
            Ok(Err(_)) => Err(format!("{method}: the browser has gone")),
            Err(_) => {
                self.lock_pending().remove(&id);
                Err(format!("{method}: the browser did not answer"))
            }
        }
    }

    fn received(self: Arc<Self>, message: Value) {
        if let Some(id) = message.get("id").and_then(Value::as_u64) {
            let Some(waiting) = self.lock_pending().remove(&id) else {
                return;
            };
            let answer = match message.get("error") {
                Some(error) => Err(error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("failed")
                    .to_string()),
                None => Ok(message.get("result").cloned().unwrap_or(Value::Null)),
            };
            let _ = waiting.send(answer);
            return;
        }
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            return;
        };
        let session = message.get("sessionId").and_then(Value::as_str);
        let params = &message["params"];
        match method {
            "Target.attachedToTarget" => {
                let info = &params["targetInfo"];
                let (Some(session), Some(target), Some(kind)) = (
                    params["sessionId"].as_str(),
                    info["targetId"].as_str(),
                    info["type"].as_str(),
                ) else {
                    return;
                };
                if kind != "page" && kind != "iframe" {
                    return;
                }
                let (session, target) = (session.to_string(), target.to_string());
                {
                    let mut state = self.lock();
                    let page = (kind == "page").then(|| {
                        state.pages.push(Page {
                            url: crate::proxy::recorded_url(
                                info["url"].as_str().unwrap_or_default(),
                            ),
                            events: Vec::new(),
                        });
                        state.pages.len() - 1
                    });
                    state.sessions.insert(session.clone(), target.clone());
                    state.targets.insert(
                        target.clone(),
                        Target {
                            session: session.clone(),
                            kind: kind.to_string(),
                            ready: false,
                            context: None,
                            page,
                            context_id: info["browserContextId"]
                                .as_str()
                                .unwrap_or_default()
                                .to_string(),
                        },
                    );
                }
                tokio::spawn(async move {
                    if let Err(err) = self.set_up(&session).await {
                        tracing::debug!(error = %err, "browser recorder: page not set up");
                    }
                    if let Some(target) = self.lock().targets.get_mut(&target) {
                        target.ready = true;
                    }
                    self.ready.notify_waiters();
                });
            }
            "Target.detachedFromTarget" => {
                let Some(session) = params["sessionId"].as_str() else {
                    return;
                };
                let mut state = self.lock();
                if let Some(target) = state.sessions.remove(session) {
                    // Its page's events stay: the page is in the recording.
                    if state
                        .targets
                        .get(&target)
                        .is_some_and(|t| t.session == session)
                    {
                        state.targets.remove(&target);
                    }
                }
                drop(state);
                self.ready.notify_waiters();
            }
            "Runtime.bindingCalled" if params["name"] == BINDING => {
                let (Some(session), Some(payload)) = (session, params["payload"].as_str()) else {
                    return;
                };
                let mut state = self.lock();
                let page = state
                    .sessions
                    .get(session)
                    .and_then(|target| state.targets.get(target))
                    .and_then(|target| target.page);
                let Some(page) = page else { return };
                if state.truncated {
                    return;
                }
                if state.bytes + payload.len() > MAX_BYTES {
                    state.truncated = true;
                    return;
                }
                state.bytes += payload.len();
                state.pages[page].events.push(payload.to_string());
            }
            "Runtime.executionContextCreated" => {
                let context = &params["context"];
                if context["name"] != WORLD {
                    return;
                }
                let (Some(session), Some(id)) = (session, context["id"].as_i64()) else {
                    return;
                };
                let frame = context["auxData"]["frameId"].as_str();
                let mut state = self.lock();
                let Some(target) = state.sessions.get(session).cloned() else {
                    return;
                };
                // A target's main frame has the target's id.
                if frame == Some(target.as_str())
                    && let Some(target) = state.targets.get_mut(&target)
                {
                    target.context = Some(id);
                }
            }
            "Runtime.executionContextDestroyed" | "Runtime.executionContextsCleared" => {
                let Some(session) = session else { return };
                let gone = params["executionContextId"].as_i64();
                let mut state = self.lock();
                let Some(target) = state.sessions.get(session).cloned() else {
                    return;
                };
                if let Some(target) = state.targets.get_mut(&target)
                    && (gone.is_none() || target.context == gone)
                {
                    target.context = None;
                }
            }
            "Page.frameNavigated" => {
                let frame = &params["frame"];
                if !frame["parentId"].is_null() {
                    return;
                }
                let (Some(session), Some(url)) = (session, frame["url"].as_str()) else {
                    return;
                };
                let mut state = self.lock();
                let page = state
                    .sessions
                    .get(session)
                    .and_then(|target| state.targets.get(target))
                    .and_then(|target| target.page);
                if let Some(page) = page {
                    // What a recording calls the page by, in its viewer and
                    // beside its picture: as a request's URL is recorded.
                    state.pages[page].url = crate::proxy::recorded_url(url);
                }
            }
            "Runtime.consoleAPICalled" => {
                let kind = params["type"].as_str().unwrap_or_default();
                if kind != "error" && kind != "assert" {
                    return;
                }
                let said: Vec<String> = params["args"]
                    .as_array()
                    .map(|args| args.iter().map(remote_text).collect())
                    .unwrap_or_default();
                let said = said.join(" ");
                if said.is_empty() {
                    return;
                }
                self.timeline
                    .problem("console error".to_string(), said, vec![]);
            }
            "Runtime.exceptionThrown" => {
                let details = &params["exceptionDetails"];
                let said = details["exception"]["description"]
                    .as_str()
                    .or_else(|| details["text"].as_str())
                    .unwrap_or("an exception")
                    .to_string();
                let mut attributes = Vec::new();
                if let Some(url) = details["url"].as_str().filter(|url| !url.is_empty()) {
                    let line = details["lineNumber"].as_i64().unwrap_or(0) + 1;
                    attributes.push(("code.location".to_string(), format!("{url}:{line}")));
                }
                self.timeline
                    .problem("uncaught exception".to_string(), said, attributes);
            }
            "Network.requestWillBeSent" => {
                let request = &params["request"];
                let (Some(id), Some(method), Some(url)) = (
                    params["requestId"].as_str(),
                    request["method"].as_str(),
                    request["url"].as_str(),
                ) else {
                    return;
                };
                let mut state = self.lock();
                if state.requests.len() > 4096 {
                    state.requests.clear();
                }
                // Said in a problem's text if the request fails: as a
                // request's URL is recorded.
                let url = crate::proxy::recorded_url(url);
                state
                    .requests
                    .insert(id.to_string(), format!("{method} {url}"));
            }
            "Network.loadingFinished" => {
                if let Some(id) = params["requestId"].as_str() {
                    self.lock().requests.remove(id);
                }
            }
            "Network.loadingFailed" => {
                let Some(id) = params["requestId"].as_str() else {
                    return;
                };
                let what = self.lock().requests.remove(id);
                // A request the page gave up, as on leaving, did not fail.
                if params["canceled"] == true {
                    return;
                }
                let Some(what) = what else { return };
                let mut why = params["errorText"].as_str().unwrap_or("failed").to_string();
                if let Some(cors) = params["corsErrorStatus"]["corsError"].as_str() {
                    why = format!("blocked by CORS ({cors})");
                } else if let Some(blocked) = params["blockedReason"].as_str() {
                    why = format!("blocked ({blocked})");
                }
                self.timeline.problem(
                    "request failed".to_string(),
                    format!("{what}: {why}"),
                    vec![],
                );
            }
            _ => {}
        }
    }

    /// Has the page of `session` recorded, and its problems heard.
    async fn set_up(&self, session: &str) -> Result<(), String> {
        let session = Some(session);
        self.call("Page.enable", json!({}), session).await?;
        self.call("Runtime.enable", json!({}), session).await?;
        self.call(
            "Runtime.addBinding",
            json!({"name": BINDING, "executionContextName": WORLD}),
            session,
        )
        .await?;
        self.call(
            "Page.addScriptToEvaluateOnNewDocument",
            json!({"source": script(), "worldName": WORLD, "runImmediately": true}),
            session,
        )
        .await?;
        self.call("Network.enable", json!({}), session).await?;
        // The frames of other sites in it are targets of their own.
        self.call(
            "Target.setAutoAttach",
            json!({"autoAttach": true, "waitForDebuggerOnStart": false, "flatten": true}),
            session,
        )
        .await?;
        Ok(())
    }

    /// Waits until the recorder has the target `target` set up, so that
    /// nothing the test's tool has it do goes unrecorded: for `timeout` at
    /// most, since a target the recorder is not told of never is.
    pub async fn wait_ready(&self, target: &str, timeout: Duration) {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.ready.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.lock().targets.get(target).is_some_and(|t| t.ready) {
                return;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return;
            }
        }
    }

    async fn evaluate(&self, target: &str, expression: String) -> Option<Element> {
        let (session, context) = {
            let state = self.lock();
            let target = state.targets.get(target)?;
            (target.session.clone(), target.context?)
        };
        let answer = self
            .call_within(
                "Runtime.evaluate",
                json!({"expression": expression, "contextId": context, "returnByValue": true}),
                Some(&session),
                DESCRIBE_TIMEOUT,
            )
            .await
            .ok()?;
        serde_json::from_str(answer["result"]["value"].as_str()?).ok()?
    }

    /// The element at the point (`x`, `y`) of the target `target`.
    pub async fn element_at(&self, target: &str, x: f64, y: f64) -> Option<Element> {
        self.evaluate(target, format!("__encoreAt({x}, {y})")).await
    }

    /// The element of the target `target` that has the focus.
    pub async fn focused(&self, target: &str) -> Option<Element> {
        self.evaluate(target, "__encoreFocused()".to_string()).await
    }

    /// A picture of the page of `session`, as a PNG.
    async fn picture(&self, session: &str) -> Option<Vec<u8>> {
        use base64::Engine as _;
        let answer = self
            .call_within(
                "Page.captureScreenshot",
                json!({"format": "png"}),
                Some(session),
                SHOT_TIMEOUT,
            )
            .await
            .ok()?;
        base64::engine::general_purpose::STANDARD
            .decode(answer["data"].as_str()?)
            .ok()
    }

    /// Takes a picture of each of the pages `closing` picks, by target id
    /// and browser context, which the test is about to close: how the test
    /// left it is otherwise gone by the time the test has ended. Kept for
    /// [`screenshots`](Self::screenshots).
    pub async fn about_to_close(&self, closing: impl Fn(&str, &str) -> bool) {
        let pages: Vec<(String, usize, String)> = {
            let state = self.lock();
            state
                .targets
                .iter()
                .filter(|(id, target)| target.kind == "page" && closing(id, &target.context_id))
                .filter_map(|(_, target)| {
                    let page = target.page?;
                    Some((
                        target.session.clone(),
                        page,
                        state.pages.get(page)?.url.clone(),
                    ))
                })
                .collect()
        };
        for (session, page, url) in pages {
            if url.is_empty() || url == "about:blank" {
                continue;
            }
            if let Some(png) = self.picture(&session).await {
                self.lock().closed.insert(page, (url, png));
            }
        }
    }

    /// A picture of each page as the test left it, as a PNG, with its
    /// address: those open, and those it closed, in the order the pages
    /// were opened.
    pub async fn screenshots(&self) -> Vec<(String, Vec<u8>)> {
        let open: Vec<(String, usize, String)> = {
            let state = self.lock();
            state
                .targets
                .values()
                .filter(|target| target.kind == "page")
                .filter_map(|target| {
                    let page = target.page?;
                    Some((
                        target.session.clone(),
                        page,
                        state.pages.get(page)?.url.clone(),
                    ))
                })
                .collect()
        };
        let mut shots = self.lock().closed.clone();
        for (session, page, url) in open {
            if url.is_empty() || url == "about:blank" {
                continue;
            }
            if let Some(png) = self.picture(&session).await {
                shots.insert(page, (url, png));
            }
        }
        shots.into_values().collect()
    }

    /// What every page recorded so far, and whether the recording was cut
    /// short for its size.
    pub fn pages(&self) -> (Vec<Page>, bool) {
        let state = self.lock();
        (state.pages.clone(), state.truncated)
    }

    /// Asks the browser to exit.
    pub async fn close_browser(&self) {
        let _ = self
            .call_within("Browser.close", json!({}), None, Duration::from_secs(2))
            .await;
    }
}

/// What a value of a page says, as its console would print it.
fn remote_text(value: &Value) -> String {
    match &value["value"] {
        Value::String(text) => text.clone(),
        Value::Null => value["description"]
            .as_str()
            .or_else(|| value["unserializableValue"].as_str())
            .or_else(|| value["subtype"].as_str())
            .unwrap_or("undefined")
            .to_string(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_element_is_named_as_a_person_would() {
        let element = |role: &str, name: &str, id: &str| Element {
            tag: "div".into(),
            role: role.into(),
            name: name.into(),
            id: id.into(),
            ..Default::default()
        };
        assert_eq!(element("button", "Pay", "").describe(), "button \"Pay\"");
        assert_eq!(element("", "", "cart").describe(), "div#cart");
        assert_eq!(element("", "", "").describe(), "div");
    }

    #[test]
    fn a_console_argument_reads_as_printed() {
        assert_eq!(
            remote_text(&json!({"type": "string", "value": "boom"})),
            "boom"
        );
        assert_eq!(remote_text(&json!({"type": "number", "value": 3})), "3");
        assert_eq!(
            remote_text(&json!({"type": "object", "description": "Error: no"})),
            "Error: no"
        );
    }
}
