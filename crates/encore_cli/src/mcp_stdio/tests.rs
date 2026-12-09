use super::*;
use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing,
};
use std::sync::Mutex;

/// What a [`FakeDaemon`] was sent: each message, with the session and the
/// protocol version it was sent with.
type Seen = Arc<Mutex<Vec<(Value, Option<String>, Option<String>)>>>;

/// A daemon's MCP endpoint that answers each `initialize` with a session of
/// its own and the version in `versions`, the first as JSON and the rest as
/// an event stream; a notification with a 202; and any other request with an
/// empty result.
struct FakeDaemon {
    seen: Seen,
    url: String,
    server: tokio::task::JoinHandle<()>,
}

impl FakeDaemon {
    async fn start(versions: &'static [&'static str]) -> Self {
        let seen: Seen = Arc::default();
        let kept = seen.clone();
        let initializes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let router = Router::new().route(
            "/mcp",
            routing::post(move |headers: HeaderMap, Json(msg): Json<Value>| {
                let (kept, initializes) = (kept.clone(), initializes.clone());
                async move {
                    let header =
                        |name: &str| headers.get(name).map(|v| v.to_str().unwrap().to_owned());
                    kept.lock().unwrap().push((
                        msg.clone(),
                        header(SESSION_HEADER),
                        header(VERSION_HEADER),
                    ));
                    let Some(id) = msg.get("id").cloned() else {
                        return StatusCode::ACCEPTED.into_response();
                    };
                    if msg["method"] != "initialize" {
                        let reply = json!({"jsonrpc":"2.0","id":id,"result":{}});
                        return Json(reply).into_response();
                    }
                    let n = initializes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let result = json!({"protocolVersion": versions[n], "capabilities": {}});
                    let reply = json!({"jsonrpc":"2.0","id":id,"result":result});
                    let session = [(SESSION_HEADER, format!("session-{n}"))];
                    if n == 0 {
                        return (session, Json(reply)).into_response();
                    }
                    let events = format!("event: message\ndata: {reply}\n\n");
                    (session, [("content-type", "text/event-stream")], events).into_response()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self { seen, url, server }
    }

    /// The session and version the last message was sent with.
    fn last(&self) -> (Option<String>, Option<String>) {
        let (_, session, version) = self.seen.lock().unwrap().last().cloned().unwrap();
        (session, version)
    }
}

impl Drop for FakeDaemon {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// A proxy that forwards to a [`FakeDaemon`], one message at a time.
struct Proxy {
    client: reqwest::Client,
    url: String,
    negotiated: Arc<RwLock<Negotiated>>,
    out: mpsc::UnboundedSender<String>,
    written: mpsc::UnboundedReceiver<String>,
}

impl Proxy {
    fn new(daemon: &FakeDaemon) -> Self {
        let (out, written) = mpsc::unbounded_channel();
        Self {
            client: reqwest::Client::new(),
            url: daemon.url.clone(),
            negotiated: Arc::default(),
            out,
            written,
        }
    }

    async fn send(&mut self, message: Value) -> Option<Value> {
        super::post(
            self.client.clone(),
            self.url.clone(),
            self.negotiated.clone(),
            None,
            message.to_string(),
            message.clone(),
            self.out.clone(),
        )
        .await;
        message.get("id")?;
        let written = self.written.try_recv().unwrap();
        Some(serde_json::from_str(&written).unwrap())
    }
}

fn initialize(id: u64, asked: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":"initialize","params":{
        "protocolVersion":asked,"capabilities":{},"clientInfo":{"name":"claude-code","version":"2.1.0"},
    }})
}

fn tool_call(id: u64) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"get_services","arguments":{}}})
}

// A client of an earlier revision says the version `initialize` took on each
// request after it, as the daemon reads it there for its analytics; a new
// `initialize` replaces it.
#[tokio::test]
async fn requests_after_initialize_say_the_version_it_took() {
    let daemon = FakeDaemon::start(&["2025-06-18", "2025-03-26"]).await;
    let mut proxy = Proxy::new(&daemon);

    // `initialize` asks for a version, and says none before it is taken.
    let reply = proxy.send(initialize(0, "2025-06-18")).await.unwrap();
    assert_eq!(reply["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(daemon.last(), (None, None));

    let session = Some("session-0".to_string());
    let version = Some("2025-06-18".to_string());
    proxy
        .send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
        .await;
    assert_eq!(daemon.last(), (session.clone(), version.clone()));
    proxy.send(tool_call(1)).await.unwrap();
    assert_eq!(daemon.last(), (session.clone(), version.clone()));

    // A request of the current revision says its own.
    let modern = json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{
        "_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28"},
    }});
    proxy.send(modern).await.unwrap();
    assert_eq!(daemon.last().1.as_deref(), Some("2026-07-28"));

    // A new `initialize` — answered in an event stream this time — replaces
    // the session and the version, with the version the daemon took, not the
    // one asked for.
    let reply = proxy.send(initialize(3, "2024-11-05")).await.unwrap();
    assert_eq!(reply["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(daemon.last().1, None);
    proxy.send(tool_call(4)).await.unwrap();
    assert_eq!(
        daemon.last(),
        (
            Some("session-1".to_string()),
            Some("2025-03-26".to_string())
        )
    );
}
