//! `encore mcp` serves the daemon and Encore Cloud over one stdio connection.
//! The hidden `encore mcp stdio <url>` form forwards only the given endpoint.
//! Migration agents use that form for their session-specific local tools. Each
//! JSON-RPC message read from stdin is posted to `url`, and what comes back —
//! a JSON answer, or the events of a stream — is written to stdout, a message
//! per line. Requests are forwarded as they come, so a tool call that takes
//! minutes does not hold up the rest. Nothing is kept but what an earlier
//! revision's server answers `initialize` with: the session, and the protocol
//! version it took (see [`Negotiated`]).

mod cloud;

pub fn login() -> anyhow::Result<()> {
    crate::runtime()?.block_on(cloud::login())
}

use cloud::Cloud;
use std::sync::Arc;

use anyhow::Context as _;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{RwLock, mpsc};

const SESSION_HEADER: &str = "mcp-session-id";
const VERSION_HEADER: &str = "mcp-protocol-version";

/// What an earlier revision's server answered `initialize` with, which each
/// request after it is sent with: the session it began, in `mcp-session-id`,
/// and the protocol version it took, in `mcp-protocol-version` (from
/// 2025-06-18, a client sends it on every request after `initialize`). A new
/// `initialize` replaces them.
#[derive(Default)]
struct Negotiated {
    session: Option<String>,
    version: Option<String>,
}

pub fn run(url: &str) -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("build tokio runtime")?;
    runtime.block_on(forward(url.to_string(), None))
}

/// The user-facing entry point. Credentials belong to this subprocess;
/// the daemon's loopback endpoint continues to serve only local tools.
pub fn unified() -> anyhow::Result<()> {
    crate::runtime()?.block_on(async {
        let socket = crate::daemon::default_socket_path()?;
        let api = crate::daemon_api(&socket).await?;
        let host = api.host.version(encore_daemon_api::VersionRequest::default()).await?.into_owned();
        anyhow::ensure!(!host.mcp_url.is_empty(), "the running daemon did not report its MCP endpoint; restart it with this version of Encore");
        let url = host.mcp_url;
        let cloud = Cloud::new()?.recording_to(api);
        forward(url, Some(Arc::new(cloud))).await
    })
}

async fn forward(url: String, cloud: Option<Arc<Cloud>>) -> anyhow::Result<()> {
    let client = encore_platform::tls::http_client().build()?;
    let negotiated: Arc<RwLock<Negotiated>> = Arc::default();
    let (out, mut to_write) = mpsc::unbounded_channel::<String>();

    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(mut line) = to_write.recv().await {
            line.push('\n');
            if stdout.write_all(line.as_bytes()).await.is_err() || stdout.flush().await.is_err() {
                break;
            }
        }
    });

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut first = true;
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let forwarding = post(
            client.clone(),
            url.clone(),
            negotiated.clone(),
            cloud.clone(),
            line,
            message,
            out.clone(),
        );
        // The first message — `initialize`, for an earlier revision — answers
        // with the session and version the rest are sent in: it is forwarded
        // before anything else is.
        if first {
            first = false;
            forwarding.await;
        } else {
            tokio::spawn(forwarding);
        }
    }
    drop(out);
    let _ = writer.await;
    Ok(())
}

/// Posts one message, and writes what comes back.
async fn post(
    client: reqwest::Client,
    url: String,
    negotiated: Arc<RwLock<Negotiated>>,
    cloud: Option<Arc<Cloud>>,
    body: String,
    message: Value,
    out: mpsc::UnboundedSender<String>,
) {
    let id = message.get("id").cloned().filter(|id| !id.is_null());
    if let Some(cloud) = &cloud
        && let Some(reply) = cloud.call(&message, &out).await
    {
        if id.is_some() {
            let _ = out.send(reply.to_string());
        }
        return;
    }
    let mut request = client
        .post(&url)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(body);
    let method = message["method"].as_str().unwrap_or_default();
    // A request of the current revision says over HTTP what it says in its
    // body: its version, its method, and what it names.
    let params = message.get("params");
    let declared = params
        .and_then(|p| p.pointer("/_meta/io.modelcontextprotocol~1protocolVersion"))
        .and_then(Value::as_str);
    {
        let negotiated = negotiated.read().await;
        if let Some(session) = &negotiated.session {
            request = request.header(SESSION_HEADER, session);
        }
        // One of an earlier revision is sent with the version `initialize`
        // took; `initialize` itself asks for one.
        if declared.is_none()
            && method != "initialize"
            && let Some(version) = &negotiated.version
        {
            request = request.header(VERSION_HEADER, version);
        }
    }
    if let Some(version) = declared {
        request = request
            .header(VERSION_HEADER, version)
            .header("mcp-method", method);
        let named = match method {
            "tools/call" | "prompts/get" => params.and_then(|p| p["name"].as_str()),
            "resources/read" => params.and_then(|p| p["uri"].as_str()),
            _ => None,
        };
        if let Some(named) = named.filter(|n| n.is_ascii()) {
            request = request.header("mcp-name", named);
        }
    }
    let failed = |why: String| {
        if let Some(id) = &id {
            let error = json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32603, "message": format!("Encore daemon error: {why}") },
            });
            let _ = out.send(error.to_string());
        }
    };
    let response = match request.send().await {
        Ok(response) => response,
        Err(err) => return failed(err.to_string()),
    };
    if let Some(value) = response
        .headers()
        .get(SESSION_HEADER)
        .and_then(|v| v.to_str().ok())
    {
        negotiated.write().await.session = Some(value.to_string());
    }
    let status = response.status();
    let streamed = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("text/event-stream"));
    let text = match response.text().await {
        Ok(text) => text,
        Err(err) => return failed(err.to_string()),
    };
    if streamed {
        for line in text.lines() {
            if let Some(data) = line.strip_prefix("data:") {
                let data = data.trim();
                if method == "initialize"
                    && let Ok(reply) = serde_json::from_str::<Value>(data)
                {
                    took(&negotiated, id.as_ref(), &reply).await;
                }
                let _ = out.send(data.to_string());
            }
        }
    } else if let Ok(mut reply) = serde_json::from_str::<Value>(&text) {
        if method == "initialize" {
            took(&negotiated, id.as_ref(), &reply).await;
        }
        if let Some(cloud) = &cloud {
            cloud.extend(&message, &mut reply).await;
        }
        let _ = out.send(reply.to_string());
    } else if !status.is_success() && status.as_u16() != 202 {
        failed(format!("{status}: {}", text.trim()));
    }
}

/// Keeps the protocol version `reply`, the answer to the `initialize` of `id`,
/// says the server took, if it is one.
async fn took(negotiated: &RwLock<Negotiated>, id: Option<&Value>, reply: &Value) {
    if reply.get("id") != id {
        return;
    }
    let version = reply
        .pointer("/result/protocolVersion")
        .and_then(Value::as_str)
        .filter(|version| reqwest::header::HeaderValue::from_str(version).is_ok());
    if let Some(version) = version {
        negotiated.write().await.version = Some(version.to_string());
    }
}

#[cfg(test)]
mod tests;
