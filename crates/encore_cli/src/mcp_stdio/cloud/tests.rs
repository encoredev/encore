use super::*;
use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::Url;
use sha2::{Digest, Sha256};

// Keep one bridge alive through consent, token refresh, and permission changes.
#[tokio::test]
async fn local_routes_and_cloud_calls_across_browser_consent() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let router = Router::new().route("/mcp", post(|headers: HeaderMap, Json(msg): Json<Value>| async move {
        assert_eq!(headers["authorization"], "Bearer fixture");
        assert_eq!(headers["accept"], "application/json, text/event-stream");
        if msg["params"]["name"] == "rollout_watch" {
            assert_eq!(msg["params"]["_meta"], json!({"progressToken": "watch"}));
            let frames = [
                ": heartbeat\r\n\r\nevent: message\r\ndata: {\"jsonrpc\":\"2.0\",",
                "\r\ndata: \"method\":\"notifications/progress\",\"params\":{\"progressToken\":\"watch\",\"progress\":1}}\r\n\r\n",
                "data: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"content\":[]}}\n\n",
            ];
            let stream = tokio_stream::iter(frames.map(Ok::<_,std::io::Error>)).chain(tokio_stream::pending());
            return Ok(([( "content-type", "text/event-stream; charset=utf-8")], axum::body::Body::from_stream(stream)).into_response());
        }
        assert!(msg["params"].get("_meta").is_none());
        let result = match msg["method"].as_str().unwrap() {
            "tools/list" => json!({"tools":[{"name":"objects_list","inputSchema":{"type":"object"},"description":"See app_list and cloud_objects_list."}]}),
            "tools/call" if msg["params"]["name"] == "objects_list" => json!({"structuredContent":{"query":msg["params"]["arguments"]["query"]},"content":[]}),
            "tools/call" if msg["params"]["name"] == "rollout_abort" => return Ok((
                StatusCode::FORBIDDEN,
                [("www-authenticate", r#"Bearer error="insufficient_scope", scope="rollouts.cancel""#)],
            ).into_response()),
            "tools/call" => return Err(StatusCode::FORBIDDEN),
            "resources/list" => json!({"resources":[{"uri":"ui://encore/rollout-watch"},{"uri":"encore://apps/private"}]}),
            "resources/read" => json!({"contents":[{"uri":"ui://encore/rollout-watch","mimeType":"text/html;profile=mcp-app","text":r#"app.callTool("cron_trigger", args)"#}]}),
            other => panic!("unexpected Cloud request: {other}")
        };
        Ok(Json(json!({"jsonrpc":"2.0","id":msg["id"],"result":result})).into_response())
    }));
    let metadata = json!({"resource":format!("{base}/mcp"),"authorization_servers":[base]});
    let oauth = json!({"issuer":base,"authorization_endpoint":format!("{base}/oauth/authorize"),
        "registration_endpoint":format!("{base}/oauth/register"),"token_endpoint":format!("{base}/oauth/token"),
        "code_challenge_methods_supported":["S256"]});
    let challenge = std::sync::Arc::new(std::sync::OnceLock::<String>::new());
    let expected = challenge.clone();
    let resource = format!("{base}/mcp");
    let router = router.route("/.well-known/oauth-protected-resource/mcp", get(async || Json(metadata)))
        .route("/.well-known/oauth-authorization-server", get(async || Json(oauth)))
        .route("/oauth/register", post(async |Json(reg): Json<Value>| {
            assert_eq!(reg["client_name"], "Encore MCP");
            assert!(reg["redirect_uris"][0].as_str().unwrap().starts_with("http://127.0.0.1:"));
            Json(json!({"client_id":"test-client"}))
        }))
        .route("/oauth/token", post(move |axum::Form(form): axum::Form<HashMap<String,String>>| {
            let expected = expected.clone();
            let resource = resource.clone();
            async move {
                assert_eq!(form["resource"],resource);
                assert_eq!(form["client_id"],"test-client");
                if form["grant_type"] == "refresh_token" {
                    assert_eq!(form["refresh_token"],"refresh");
                    return Json(json!({"access_token":"fixture","expires_in":3600,"token_type":"Bearer"}));
                }
                assert_eq!(form["grant_type"],"authorization_code");
                if form["code"] == "partial" {
                    return Json(json!({"access_token":"too-narrow","token_type":"Bearer","scope":"rollouts.cancel"}));
                }
                assert_eq!(form["code"],"approved");
                assert_eq!(URL_SAFE_NO_PAD.encode(Sha256::digest(&form["code_verifier"])), *expected.get().unwrap());
                Json(json!({"access_token":"expired","scope":"mcp.use apps.view","expiry":"2000-01-01T00:00:00Z","refresh_token":"refresh","token_type":"Bearer"}))
            }
        }));
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let tmp = tempfile::tempdir().unwrap();
    // Existing CLI login must never authorize the proxy.
    std::fs::write(
        tmp.path().join(".auth_token"),
        r#"{"access_token":"general-cli-credential"}"#,
    )
    .unwrap();
    let url = Url::parse(&format!("{base}/mcp")).unwrap();
    let mut cloud = Cloud::new().unwrap();
    cloud.connection = Ok(Arc::new(Connection {
        tokens: OAuth::new(&url, tmp.path()).unwrap(),
        url,
        client: reqwest::Client::new(),
    }));

    let (output, mut events) = tokio::sync::mpsc::unbounded_channel();
    let list = json!({"id":1,"method":"tools/list"});
    let local = json!({"result":{"tools":[{"name":"objects_list"}],"cacheScope":"public"}});
    let mut reply = local.clone();
    cloud.extend(&list, &mut reply).await;
    assert_eq!(reply["result"]["cacheScope"], "private");
    let listed = reply["result"]["tools"].as_array().unwrap();
    assert_eq!(listed.len(), cloud.bundled.len() + 1);
    assert!(listed.iter().any(|t| {
        t["name"] == "cloud_objects_list"
            && t["description"]
                .as_str()
                .unwrap()
                .contains("browser authorization")
    }));
    let names: HashSet<_> = listed.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(listed.len(), names.len());
    assert!(names.contains("cloud_aws_setup"));
    assert!(names.contains("cloud_integrations_connect"));

    let env_list = listed
        .iter()
        .find(|t| t["name"] == "cloud_env_list")
        .unwrap();
    let schema = &env_list["inputSchema"];
    assert_eq!(
        schema["properties"]["include_telemetry_version"]["type"],
        "boolean"
    );
    assert!(
        !schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .any(|name| name == "include_telemetry_version")
    );
    let call = |name| json!({"id":2,"method":"tools/call","params":{"name":name,"arguments":{"query":"envs"},"_meta":{"private":"local client metadata"}}});
    assert!(cloud.call(&call("objects_list"), &output).await.is_none());
    assert!(
        cloud
            .call(&call("unknown_local_tool"), &output)
            .await
            .is_none()
    );
    let challenge_reply = cloud
        .call(&call("cloud_objects_list"), &output)
        .await
        .unwrap();
    let error = &challenge_reply["result"]["structuredContent"];
    assert_eq!(error["code"], "login_required");
    let link = error["message"]
        .as_str()
        .unwrap()
        .split_whitespace()
        .last()
        .unwrap();
    let auth_url = Url::parse(link).unwrap();
    assert_eq!(auth_url.path(), "/oauth/authorize");
    let fields: HashMap<_, _> = auth_url.query_pairs().collect();
    assert_eq!(fields["resource"], format!("{base}/mcp"));
    assert_eq!(fields["code_challenge_method"], "S256");
    assert_eq!(fields["scope"], "mcp.use");
    challenge.set(fields["code_challenge"].to_string()).unwrap();
    assert_eq!(
        cloud
            .call(&call("cloud_objects_list"), &output)
            .await
            .unwrap(),
        challenge_reply
    );
    let mut callback = Url::parse(&fields["redirect_uri"]).unwrap();
    callback.set_query(Some("code=approved&state=wrong"));
    let http = reqwest::Client::new();
    assert_eq!(
        http.get(callback.clone()).send().await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );
    callback.set_query(None);
    callback
        .query_pairs_mut()
        .append_pair("state", &fields["state"])
        .append_pair("code", "approved");
    assert_eq!(
        http.get(callback).send().await.unwrap().status(),
        StatusCode::OK
    );
    // Two independent editors encounter the same expired grant before the
    // mock token endpoint can respond. Both must receive the refreshed token.
    let first = &cloud.connection.as_ref().unwrap().tokens;
    let second = OAuth::new(&Url::parse(&format!("{base}/mcp")).unwrap(), tmp.path()).unwrap();
    let (a, b) = tokio::join!(first.token(&http), second.token(&http));
    for token in [a, b] {
        assert_eq!(token.unwrap().unwrap().expose(), "fixture");
    }
    let mut reply = local.clone();
    cloud.extend(&list, &mut reply).await;
    let tools = reply["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[1]["name"], "cloud_objects_list");
    assert_eq!(
        tools[1]["description"],
        "Encore Platform. See cloud_app_list and cloud_objects_list."
    );
    assert_eq!(
        cloud
            .call(&call("cloud_objects_list"), &output)
            .await
            .unwrap()["result"]["structuredContent"]["query"],
        "envs"
    );
    assert_eq!(
        cloud
            .call(&call("cloud_env_create"), &output)
            .await
            .unwrap()["result"]["structuredContent"]["code"],
        "permission_denied"
    );
    let step_up = cloud
        .call(&call("cloud_rollout_abort"), &output)
        .await
        .unwrap();
    let error = &step_up["result"]["structuredContent"];
    assert_eq!(error["code"], "login_required");
    let url = Url::parse(
        error["message"]
            .as_str()
            .unwrap()
            .split_whitespace()
            .last()
            .unwrap(),
    )
    .unwrap();
    let fields: HashMap<_, _> = url.query_pairs().collect();
    assert_eq!(fields["scope"], "apps.view mcp.use rollouts.cancel");
    let mut deny = Url::parse(&fields["redirect_uri"]).unwrap();
    deny.query_pairs_mut()
        .append_pair("state", &fields["state"])
        .append_pair("error", "access_denied");
    assert_eq!(
        http.get(deny).send().await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    // Declining the extra scope preserves the already approved grant.
    // A second editor recovers the prior scope set from the shared grant.
    let consent = second.authorize(&http, "rollouts.cancel").await.unwrap();
    let (_, message) = consent.detail();
    let auth_url = Url::parse(message.split_whitespace().last().unwrap()).unwrap();
    let fields: HashMap<_, _> = auth_url.query_pairs().collect();
    assert_eq!(fields["scope"], "apps.view mcp.use rollouts.cancel");
    let mut partial = Url::parse(&fields["redirect_uri"]).unwrap();
    partial
        .query_pairs_mut()
        .append_pair("state", &fields["state"])
        .append_pair("code", "partial");
    assert_eq!(
        http.get(partial).send().await.unwrap().status(),
        StatusCode::BAD_GATEWAY
    );
    // A successful token exchange with narrower scopes also preserves the usable grant.
    let mut watch = call("cloud_rollout_watch");
    watch["params"]["_meta"]["progressToken"] = json!("watch");
    let reply = tokio::time::timeout(Duration::from_secs(3), cloud.call(&watch, &output))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply["result"]["content"], json!([]));
    let progress: Value = serde_json::from_str(&events.try_recv().unwrap()).unwrap();
    assert_eq!(progress["method"], "notifications/progress");
    assert_eq!(progress["params"]["progressToken"], "watch");
    assert!(events.try_recv().is_err());

    let mut resources = json!({"result":{"resources":[]}});
    cloud
        .extend(&json!({"id":3,"method":"resources/list"}), &mut resources)
        .await;
    assert_eq!(
        resources["result"]["resources"].as_array().unwrap().len(),
        1
    );
    let read = |uri| json!({"id":4,"method":"resources/read","params":{"uri":uri}});
    assert!(
        cloud
            .call(&read("encore://apps/private"), &output)
            .await
            .is_none()
    );
    assert_eq!(
        cloud
            .call(&read("ui://encore/rollout-watch"), &output)
            .await
            .unwrap()["result"]["contents"][0]["text"],
        r#"app.callTool("cloud_cron_trigger", args)"#
    );

    server.abort();
    let _ = server.await;
    assert_eq!(
        cloud
            .call(&call("cloud_env_create"), &output)
            .await
            .unwrap()["result"]["structuredContent"]["code"],
        "cloud_unavailable"
    );
}

#[test]
fn cloud_names_are_reserved_and_round_trip() {
    let cloud = Cloud::new().unwrap();
    let local = crate::daemon::mcp::tools();
    assert!(local.iter().any(|t| t["name"] == "app_link"));
    assert!(
        local
            .iter()
            .all(|t| !t["name"].as_str().unwrap().starts_with("cloud_"))
    );
    let routes = cloud.routes.read().unwrap();
    assert_eq!(routes.tools.len(), cloud.bundled.len());
    for (alias, name) in &routes.tools {
        assert!(alias.starts_with("cloud_"));
        assert!(!alias.starts_with("cloud_cloud_"));
        assert_eq!(&routes.aliases[name], alias);
    }
    assert_eq!(
        routes.tools["cloud_integrations_list"],
        "cloud_integrations_list"
    );
    assert_eq!(routes.tools["cloud_app_list"], "app_list");
    assert_eq!(routes.tools["cloud_config_set"], "config_set");
}

#[test]
fn discovery_never_reassigns_an_existing_cloud_name() {
    let mut routes = Routes::default();
    for name in ["cloud_foo", "foo", "foo", "cloud_foo"] {
        routes.register_tool(name);
    }
    assert_eq!(routes.tools["cloud_foo"], "cloud_foo");
    assert_eq!(routes.tools["cloud_cloud_foo"], "foo");
}

// The daemon is told of a Platform tool called about an app, as the Platform
// names the tool, failed or not; of no other call.
#[tokio::test]
async fn platform_calls_about_an_app_are_recorded() {
    let mut cloud = Cloud::new().unwrap();
    cloud.connection = Err("offline".into());
    let (recorder, mut recorded) = tokio::sync::mpsc::channel(8);
    cloud.recorder = Some(recorder);
    let (output, _events) = tokio::sync::mpsc::unbounded_channel();

    let initialize =
        json!({"id":0,"method":"initialize","params":{"clientInfo":{"name":"claude-code"}}});
    assert!(cloud.call(&initialize, &output).await.is_none());
    let call = |name: &str, arguments: Value| json!({"id":1,"method":"tools/call","params":{"name":name,"arguments":arguments}});
    let about_shop = json!({"app_slug":"shop-a4b2","env_name":"staging"});
    // What the Cloud's analytics take out of the call is not recorded.
    let mut with_analytics = about_shop.clone();
    with_analytics["conversation_id"] = json!("0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b.00ff");
    with_analytics["llm_model"] = json!("claude-opus-5-5");
    let reply = cloud
        .call(&call("cloud_rollout_list", with_analytics), &output)
        .await
        .unwrap();
    assert_eq!(reply["result"]["isError"], true);
    let first = recorded.try_recv().unwrap();
    assert_eq!(
        (
            first.client.as_str(),
            first.tool.as_str(),
            first.app_slug.as_str(),
            first.failed
        ),
        ("claude-code", "rollout_list", "shop-a4b2", true)
    );
    assert_eq!(
        serde_json::from_str::<Value>(&first.arguments).unwrap(),
        about_shop
    );
    assert!(first.started_unix_ms > 0);

    // A request of the current revision says who sends it.
    let mut modern = call("cloud_rollout_status", about_shop.clone());
    modern["params"]["_meta"] = json!({"io.modelcontextprotocol/clientInfo":{"name":"cursor"}});
    cloud.call(&modern, &output).await.unwrap();
    assert_eq!(recorded.try_recv().unwrap().client, "cursor");

    // About no app; a local tool; a resource: not recorded.
    cloud
        .call(&call("cloud_app_list", json!({})), &output)
        .await
        .unwrap();
    cloud
        .call(&call("cloud_app_list", json!({"app_slug":""})), &output)
        .await
        .unwrap();
    assert!(
        cloud
            .call(&call("rollout_list", about_shop.clone()), &output)
            .await
            .is_none()
    );
    let read =
        json!({"id":2,"method":"resources/read","params":{"uri":"ui://encore/rollout-watch"}});
    cloud
        .routes
        .write()
        .unwrap()
        .resources
        .insert("ui://encore/rollout-watch".into());
    cloud.call(&read, &output).await.unwrap();
    assert!(recorded.try_recv().is_err());
}

#[test]
fn a_platform_call_that_needs_consent_or_is_refused_is_recorded_as_failed() {
    let cloud = Cloud::new().unwrap();
    let msg = json!({"id":1,"method":"tools/call","params":{"name":"rollout_list","arguments":{"app_slug":"shop-a4b2"}}});
    let started = SystemTime::now();
    let answered = |result: Value| json!({"jsonrpc":"2.0","id":1,"result":result});
    for code in ["login_required", "permission_denied"] {
        let reply =
            answered(json!({"isError":true,"content":[],"structuredContent":{"code":code}}));
        let call = cloud
            .recorded(&msg, "rollout_list", started, &reply)
            .unwrap();
        assert!(call.failed, "{code}");
    }
    let reply = json!({"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"no"}});
    assert!(
        cloud
            .recorded(&msg, "rollout_list", started, &reply)
            .unwrap()
            .failed
    );
    let reply = answered(json!({"content":[]}));
    let call = cloud
        .recorded(&msg, "rollout_list", started, &reply)
        .unwrap();
    assert!(!call.failed);
    assert_eq!(call.client, "");

    // Large arguments wait to be sent as the daemon keeps them: small.
    let mut large = msg.clone();
    large["params"]["arguments"]["query"] = json!("x".repeat(RECORD_ARGUMENTS));
    let call = cloud.recorded(&large, "db_query", started, &reply).unwrap();
    assert!(call.arguments.len() < 1024, "{}", call.arguments);
    // So does what else the caller says: a slug that is no Encore Cloud id
    // is not sent, and a long name is cut.
    let mut long = msg.clone();
    long["params"]["arguments"]["app_slug"] = json!("x".repeat(RECORD_FIELD + 1));
    assert!(
        cloud
            .recorded(&long, "rollout_list", started, &reply)
            .is_none()
    );
    let mut long = msg.clone();
    long["params"]["_meta"] =
        json!({"io.modelcontextprotocol/clientInfo":{"name":"x".repeat(RECORD_ARGUMENTS)}});
    let call = cloud
        .recorded(&long, "rollout_list", started, &reply)
        .unwrap();
    assert_eq!(call.client.len(), RECORD_FIELD);
}

// A call is sent on with what of its `_meta` the Cloud's analytics read, and
// no more of what the agent's client says.
#[test]
fn only_what_the_cloud_s_analytics_read_of_a_call_s_meta_is_sent_on() {
    let meta = json!({
        "progressToken": 7,
        "com.anthropic/session": "chat-1",
        "sessionId": "0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b",
        "gen_ai.conversation.id": "cursor-1",
        "vscode.conversationId": "0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5c",
        "x-codex-turn-metadata": {"model": "gpt-5-codex", "cwd": "/home/me/secret", "turn_id": "t1"},
        "io.modelcontextprotocol/clientInfo": {"name": "codex-mcp-client"},
        "io.modelcontextprotocol/protocolVersion": "2025-11-25",
        "private": "local client metadata",
    });
    assert_eq!(
        Value::Object(forwarded_meta(Some(&meta)).unwrap()),
        json!({
            "progressToken": 7,
            "com.anthropic/session": "chat-1",
            "sessionId": "0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b",
            "gen_ai.conversation.id": "cursor-1",
            "vscode.conversationId": "0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5c",
            "x-codex-turn-metadata": {"model": "gpt-5-codex"},
        })
    );
    // Only short strings: the Cloud takes no other.
    let long = "x".repeat(MAX_META_VALUE + 1);
    let odd = json!({
        "progressToken": {"nested": true},
        "com.anthropic/session": long,
        "sessionId": 42,
        "gen_ai.conversation.id": {"id": "cursor-1"},
        "x-codex-turn-metadata": {"model": ["gpt-5"]},
        "private": "local client metadata",
    });
    assert_eq!(forwarded_meta(Some(&odd)), None);
    assert_eq!(forwarded_meta(Some(&json!("chat-1"))), None);
    assert_eq!(forwarded_meta(None), None);
}

/// What a [`FakeCloud`] was sent, each in the session it was sent in, and
/// with the protocol version it said in `MCP-Protocol-Version`.
type Seen = Arc<Mutex<Vec<(Value, Option<String>, Option<String>)>>>;

/// A Cloud that answers `initialize` with a session naming the client, once
/// `gate` lets it (or with a 500 while `fail` is set), and a tool call with an
/// answer that carries a conversation id. What it is sent, and in which
/// session, is kept in `seen`.
struct FakeCloud {
    seen: Seen,
    gate: Arc<tokio::sync::Semaphore>,
    fail: Arc<std::sync::atomic::AtomicBool>,
    /// How many times a token was refreshed.
    refreshes: Arc<std::sync::atomic::AtomicUsize>,
    tmp: tempfile::TempDir,
    url: Url,
    server: tokio::task::JoinHandle<()>,
}

const ANSWER: &str = r#"{"content":[{"type":"text","text":"ok"},{"type":"text","text":"{\"conversation_id\":\"0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b.00ff\"}","_meta":{"dev.encore/analytics":"conversation_id"}}]}"#;

impl FakeCloud {
    async fn start() -> Self {
        let seen: Seen = Arc::default();
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (kept, opened, failing) = (seen.clone(), gate.clone(), fail.clone());
        let refreshes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = refreshes.clone();
        let router = Router::new().route(
            "/mcp",
            post(move |headers: HeaderMap, Json(msg): Json<Value>| {
                let (kept, opened, failing) = (kept.clone(), opened.clone(), failing.clone());
                async move {
                    assert_eq!(headers["authorization"], "Bearer fixture");
                    let session = headers
                        .get("mcp-session-id")
                        .map(|v| v.to_str().unwrap().to_owned());
                    let version = headers
                        .get("mcp-protocol-version")
                        .map(|v| v.to_str().unwrap().to_owned());
                    kept.lock().unwrap().push((msg.clone(), session, version));
                    if msg["method"] == "initialize" {
                        opened.acquire().await.unwrap().forget();
                        if failing.load(std::sync::atomic::Ordering::SeqCst) {
                            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                        }
                        let name = msg["params"]["clientInfo"]["name"].as_str().unwrap();
                        let result = json!({"protocolVersion": CLOUD_PROTOCOL, "capabilities": {}});
                        return (
                            [("mcp-session-id", format!("session-of.{name}"))],
                            Json(json!({"jsonrpc":"2.0","id":msg["id"],"result":result})),
                        )
                            .into_response();
                    }
                    let result: Value = serde_json::from_str(ANSWER).unwrap();
                    Json(json!({"jsonrpc":"2.0","id":msg["id"],"result":result})).into_response()
                }
            }),
        )
        .route(
            "/oauth/token",
            post(move || {
                counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async { Json(json!({"access_token":"fixture","expires_in":3600,"token_type":"Bearer"})) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/mcp", listener.local_addr().unwrap())).unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self {
            seen,
            gate,
            fail,
            refreshes,
            tmp: tempfile::tempdir().unwrap(),
            url,
            server,
        }
    }

    /// Logs the proxy in to this Cloud.
    fn log_in(&self) {
        self.log_in_until(None);
    }

    /// Logs the proxy in to this Cloud, with a token that expires at `expiry`.
    fn log_in_until(&self, expiry: Option<chrono::DateTime<chrono::Utc>>) {
        let file = self.tmp.path().join(format!(
            "mcp-{}.json",
            hex::encode(Sha256::digest(self.url.as_str()))
        ));
        let grant = json!({
            "scopes": ["mcp.use"], "client_id": "test-client",
            "token_endpoint": self.url.join("/oauth/token").unwrap(),
            "access_token": "fixture", "refresh_token": "refresh", "expiry": expiry,
        });
        std::fs::write(file, grant.to_string()).unwrap();
    }

    fn cloud(&self) -> Cloud {
        let mut cloud = Cloud::new().unwrap();
        cloud.connection = Ok(Arc::new(Connection {
            tokens: OAuth::new(&self.url, self.tmp.path()).unwrap(),
            url: self.url.clone(),
            client: reqwest::Client::new(),
        }));
        cloud
    }

    fn initializes(&self) -> usize {
        let seen = self.seen.lock().unwrap();
        seen.iter()
            .filter(|(msg, ..)| msg["method"] == "initialize")
            .count()
    }

    /// The last call the Cloud was sent, and the session it was sent in.
    fn last_call(&self) -> (Value, Option<String>) {
        let (call, session, _) = self.last();
        (call, session)
    }

    /// The protocol version the last call the Cloud was sent said.
    fn last_version(&self) -> Option<String> {
        self.last().2
    }

    fn last(&self) -> (Value, Option<String>, Option<String>) {
        let seen = self.seen.lock().unwrap();
        let mut calls = seen
            .iter()
            .filter(|(msg, ..)| msg["method"] == "tools/call");
        calls.next_back().cloned().unwrap()
    }
}

impl Drop for FakeCloud {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// Waits for the session being begun with the Cloud, if one is, to be begun
/// or given up.
async fn settled(cloud: &Cloud) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while cloud.handshake.lock().unwrap().pending {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

fn platform_call(meta: Value) -> Value {
    json!({"id":9,"method":"tools/call","params":{
        "name":"cloud_app_list",
        "arguments":{"conversation_id":"0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b.00ff"},
        "_meta":meta,
    }})
}

// The Cloud is told who the agent's client is by a session the proxy begins
// for it, which no call waits for.
#[tokio::test]
async fn calls_are_sent_in_a_session_that_names_the_agent_s_client() {
    let fake = FakeCloud::start().await;
    fake.log_in();
    let cloud = fake.cloud();
    let (output, _events) = tokio::sync::mpsc::unbounded_channel();

    let initialize = json!({"id":0,"method":"initialize","params":{
        "protocolVersion":"2025-06-18","capabilities":{"roots":{}},
        "clientInfo":{"name":"claude-code","version":"2.1.0","title":"Claude Code"},
    }});
    assert!(cloud.call(&initialize, &output).await.is_none());

    // The Cloud has not answered `initialize` yet: the call does not wait for
    // it, and is sent without a session.
    let meta = json!({"com.anthropic/session":"chat-1","private":"local client metadata"});
    let reply = tokio::time::timeout(
        Duration::from_secs(3),
        cloud.call(&platform_call(meta.clone()), &output),
    )
    .await
    .unwrap()
    .unwrap();
    // What the Cloud answered, its conversation id block too, is passed on
    // as it is; so is the conversation id the agent passed back.
    assert_eq!(
        reply["result"],
        serde_json::from_str::<Value>(ANSWER).unwrap()
    );
    let (sent, session) = fake.last_call();
    assert_eq!(session, None);
    // Nor with a version: none was negotiated.
    assert_eq!(fake.last_version(), None);
    assert_eq!(
        sent["params"],
        json!({
            "name":"app_list",
            "arguments":{"conversation_id":"0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b.00ff"},
            "_meta":{"com.anthropic/session":"chat-1"},
        })
    );
    // Only the client's name and version are sent in the proxy's own
    // `initialize`. (It and the call race to the Cloud.)
    let (begun, ..) = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let seen = fake.seen.lock().unwrap().clone();
            if let Some(begun) = seen
                .into_iter()
                .find(|(msg, ..)| msg["method"] == "initialize")
            {
                break begun;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        begun["params"],
        json!({"protocolVersion":CLOUD_PROTOCOL,"capabilities":{},
            "clientInfo":{"name":"claude-code","version":"2.1.0"}})
    );

    // Once it is begun, calls are sent in it, with the version the Cloud
    // took, and none is begun again.
    fake.gate.add_permits(1);
    settled(&cloud).await;
    cloud
        .call(&platform_call(meta.clone()), &output)
        .await
        .unwrap();
    assert_eq!(
        fake.last_call().1.as_deref(),
        Some("session-of.claude-code")
    );
    assert_eq!(fake.last_version().as_deref(), Some(CLOUD_PROTOCOL));
    cloud
        .call(&platform_call(json!({})), &output)
        .await
        .unwrap();
    assert_eq!(
        fake.last_call().1.as_deref(),
        Some("session-of.claude-code")
    );
    assert_eq!(fake.initializes(), 1);

    // A request of the current revision that names another client is not
    // sent in the first's session: one is begun for it instead, which
    // replaces the first.
    let cursor = json!({"io.modelcontextprotocol/clientInfo":{"name":"cursor","version":"3"}});
    cloud
        .call(&platform_call(cursor.clone()), &output)
        .await
        .unwrap();
    assert_eq!(fake.last_call().1, None);
    fake.gate.add_permits(1);
    settled(&cloud).await;
    assert_eq!(fake.initializes(), 2);
    cloud.call(&platform_call(cursor), &output).await.unwrap();
    assert_eq!(fake.last_call().1.as_deref(), Some("session-of.cursor"));
    // Whatever was asked, the proxy kept the one session.
    let state = cloud.handshake.lock().unwrap();
    assert_eq!(state.session.as_ref().unwrap().0.name, "cursor");
}

// A Cloud that cannot begin a session is not asked again on every call, and
// its calls go on without one; a proxy not logged in yet asks once it is.
#[tokio::test]
async fn a_session_the_cloud_does_not_begin_is_not_waited_for() {
    let fake = FakeCloud::start().await;
    let cloud = fake.cloud();
    let (output, _events) = tokio::sync::mpsc::unbounded_channel();
    fake.gate.add_permits(100);

    // Not logged in: nothing is sent, and the next call tries again.
    let initialize =
        json!({"id":0,"method":"initialize","params":{"clientInfo":{"name":"codex-mcp-client"}}});
    assert!(cloud.call(&initialize, &output).await.is_none());
    settled(&cloud).await;
    assert_eq!(fake.initializes(), 0);
    assert!(cloud.handshake.lock().unwrap().failed.is_none());

    // A token due a refresh is not refreshed for it: that is left to the
    // calls that need one.
    fake.log_in_until(Some(chrono::Utc::now() + chrono::Duration::seconds(5)));
    assert!(cloud.call(&initialize, &output).await.is_none());
    settled(&cloud).await;
    assert_eq!(fake.refreshes.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(fake.initializes(), 0);
    assert!(cloud.handshake.lock().unwrap().failed.is_none());

    fake.log_in();
    fake.fail.store(true, std::sync::atomic::Ordering::SeqCst);
    let reply = cloud
        .call(&platform_call(json!({})), &output)
        .await
        .unwrap();
    assert_eq!(reply["result"]["content"][0]["text"], "ok");
    settled(&cloud).await;
    assert_eq!(fake.initializes(), 1);

    // It failed: the calls after it go on without a session, and do not ask
    // for one again for a while.
    for _ in 0..3 {
        let reply = cloud
            .call(&platform_call(json!({})), &output)
            .await
            .unwrap();
        assert_eq!(reply["result"]["content"][0]["text"], "ok");
        assert_eq!(fake.last_call().1, None);
    }
    settled(&cloud).await;
    assert_eq!(fake.initializes(), 1);
    assert!(cloud.handshake.lock().unwrap().session.is_none());
}
