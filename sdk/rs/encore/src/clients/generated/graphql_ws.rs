//! GraphQL subscriptions over `graphql-transport-ws` (`graphql-ws`).
//!
//! For generated service clients: internal items may change alongside the
//! generator. [`GraphQlSubscription`] is re-exported from [`crate::clients`].

use std::fmt;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use futures_core::Stream;
use futures_util::{SinkExt, StreamExt};
use http::header::{HeaderName, HeaderValue, SEC_WEBSOCKET_PROTOCOL};
use serde::de::DeserializeOwned;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::error::Error as WsError;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

use super::http::{Variables, error_body, graphql_error, shown_url, undecodable};
use super::{CallError, Settings, base_url_of, invalid_header};
use crate::{ErrCode, clients};

const GRAPHQL_WS_PROTOCOL: &str = "graphql-transport-ws";
const SUBSCRIPTION_ID: &str = "1";
const CHANNEL_CAPACITY: usize = 16;

/// A stream of decoded payloads from a GraphQL subscription over
/// `graphql-transport-ws`.
///
/// Implements [`Stream`] and also provides [`GraphQlSubscription::message`] and
/// [`GraphQlSubscription::close`]. Dropping the subscription sends a
/// `complete` message and closes the underlying WebSocket connection.
pub struct GraphQlSubscription<T> {
    rx: mpsc::Receiver<Result<T, CallError>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl<T> fmt::Debug for GraphQlSubscription<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GraphQlSubscription")
            .finish_non_exhaustive()
    }
}

impl<T> GraphQlSubscription<T> {
    /// Returns the next subscription payload, or `Ok(None)` once the server
    /// completes the subscription.
    pub async fn message(&mut self) -> Result<Option<T>, CallError> {
        match self.rx.recv().await {
            Some(Ok(v)) => Ok(Some(v)),
            Some(Err(err)) => Err(err),
            None => Ok(None),
        }
    }

    /// Cancels the subscription, sending `complete` and closing the WebSocket.
    pub async fn close(mut self) {
        self.rx.close();
        if let Some(task) = self.task.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
        }
    }
}

impl<T> Stream for GraphQlSubscription<T> {
    type Item = Result<T, CallError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

/// Connects a GraphQL subscription over `graphql-transport-ws` at `path`,
/// completes the `connection_init` / `connection_ack` handshake, sends
/// `subscribe`, and returns a [`GraphQlSubscription`] yielding decoded `data`
/// payloads.
pub async fn subscribe<T: DeserializeOwned + Send + 'static>(
    service: &clients::ServiceClient,
    client: &Settings,
    call: &Settings,
    path: &str,
    document: &str,
    variables: Variables,
) -> Result<GraphQlSubscription<T>, CallError> {
    let vars = variables.into_parts()?;
    let settings = call.under(client);
    let base = base_url_of(service, &settings)?;
    let http_url = format!("{base}{path}");
    let ws_url = to_ws_url(&http_url);

    let mut req = ws_url.as_str().into_client_request().map_err(|err| {
        CallError::failed(
            ErrCode::InvalidArgument,
            format!("invalid websocket url {}: {err}", shown_url(&http_url)),
        )
    })?;
    for (name, value) in &settings.headers {
        let name_val = HeaderName::try_from(name.as_str())
            .map_err(|e| invalid_header(name, e))
            .and_then(|n| {
                Ok((
                    n,
                    HeaderValue::try_from(value.as_str()).map_err(|e| invalid_header(name, e))?,
                ))
            })?;
        req.headers_mut().insert(name_val.0, name_val.1);
    }
    if let Ok(http_uri) = http_url.parse::<http::Uri>() {
        clients::prepare_headers_for_uri(&http_uri, req.headers_mut());
    }
    req.headers_mut().insert(
        SEC_WEBSOCKET_PROTOCOL,
        HeaderValue::from_static(GRAPHQL_WS_PROTOCOL),
    );

    let response_info = settings.response_info.clone();
    let subscribe_payload = serde_json::json!({
        "type": "subscribe",
        "id": SUBSCRIPTION_ID,
        "payload": {
            "query": document,
            "variables": vars,
        },
    })
    .to_string();

    let connect_and_handshake = async {
        let (mut ws, response) = match tokio_tungstenite::connect_async(req).await {
            Ok(pair) => pair,
            Err(WsError::Http(resp)) => {
                if let Some(info) = &response_info {
                    info.set_header(resp.status().as_u16(), resp.headers().clone());
                }
                let body = resp.body().as_deref().unwrap_or(&[]);
                return Err(error_body(resp.status(), body));
            }
            Err(err) => {
                return Err(CallError::failed(
                    ErrCode::Unavailable,
                    format!("GET {}: {err}", shown_url(&http_url)),
                )
                .caused_by(err));
            }
        };
        if let Some(info) = &response_info {
            info.set_header(response.status().as_u16(), response.headers().clone());
        }

        // Send connection_init and wait for connection_ack.
        ws.send(Message::Text(r#"{"type":"connection_init"}"#.into()))
            .await
            .map_err(|err| handshake_err(&http_url, err))?;

        loop {
            match ws.next().await {
                Some(Ok(Message::Text(text))) => {
                    let msg: WsEnvelope =
                        serde_json::from_str(text.as_str()).map_err(undecodable)?;
                    match msg.msg_type.as_str() {
                        "connection_ack" => break,
                        "ping" => {
                            ws.send(Message::Text(r#"{"type":"pong"}"#.into()))
                                .await
                                .map_err(|err| handshake_err(&http_url, err))?;
                        }
                        _ => {}
                    }
                }
                Some(Ok(Message::Ping(data))) => {
                    ws.send(Message::Pong(data))
                        .await
                        .map_err(|err| handshake_err(&http_url, err))?;
                }
                Some(Ok(Message::Pong(_))) | Some(Ok(Message::Binary(_))) => {}
                Some(Ok(Message::Close(frame))) => {
                    let reason = frame
                        .as_ref()
                        .map(|f| f.reason.to_string())
                        .unwrap_or_default();
                    let detail = if reason.is_empty() {
                        "connection closed during graphql-ws handshake".to_string()
                    } else {
                        format!("graphql subscription handshake closed: {reason}")
                    };
                    return Err(CallError::failed(ErrCode::Unavailable, detail));
                }
                Some(Ok(Message::Frame(_))) => {}
                Some(Err(err)) => return Err(handshake_err(&http_url, err)),
                None => {
                    return Err(CallError::failed(
                        ErrCode::Unavailable,
                        "connection closed during graphql-ws handshake",
                    ));
                }
            }
        }

        // Send subscribe message.
        ws.send(Message::Text(subscribe_payload.into()))
            .await
            .map_err(|err| handshake_err(&http_url, err))?;

        Ok(ws)
    };

    let ws = match settings.limit() {
        Some(limit) => tokio::time::timeout(limit, connect_and_handshake)
            .await
            .map_err(|_| {
                CallError::failed(
                    ErrCode::DeadlineExceeded,
                    format!("GET {}: timed out", shown_url(&http_url)),
                )
            })??,
        None => connect_and_handshake.await?,
    };

    let (tx, rx) = mpsc::channel::<Result<T, CallError>>(CHANNEL_CAPACITY);
    let task = tokio::spawn(async move {
        let mut ws = ws;
        let mut completed = false;
        loop {
            tokio::select! {
                _ = tx.closed() => {
                    break;
                }
                frame = ws.next() => {
                    match frame {
                        Some(Ok(Message::Text(text))) => {
                            let msg: WsEnvelope = match serde_json::from_str(text.as_str()) {
                                Ok(m) => m,
                                Err(err) => {
                                    let _ = tx.send(Err(undecodable(err))).await;
                                    break;
                                }
                            };
                            match msg.msg_type.as_str() {
                                "next" => {
                                    if msg.id.as_deref() != Some(SUBSCRIPTION_ID) {
                                        continue;
                                    }
                                    let mut payload = match msg.payload {
                                        Some(serde_json::Value::Object(map)) => map,
                                        _ => {
                                            let _ = tx.send(Err(CallError::failed(
                                                ErrCode::Unknown,
                                                "graphql: subscription next message has neither data nor errors",
                                            ))).await;
                                            break;
                                        }
                                    };
                                    let errors = payload.remove("errors");
                                    if let Some(errors) = errors.filter(|e| {
                                        !e.is_null() && e.as_array().is_none_or(|a| !a.is_empty())
                                    }) {
                                        let _ = tx.send(Err(graphql_error(errors, 0))).await;
                                        break;
                                    }
                                    let Some(data) = payload.remove("data").filter(|d| !d.is_null()) else {
                                        let _ = tx.send(Err(CallError::failed(
                                            ErrCode::Unknown,
                                            "graphql: subscription next message has neither data nor errors",
                                        ))).await;
                                        break;
                                    };
                                    match serde_json::from_value::<T>(data) {
                                        Ok(val) => {
                                            if tx.send(Ok(val)).await.is_err() {
                                                break;
                                            }
                                        }
                                        Err(err) => {
                                            let _ = tx.send(Err(undecodable(err))).await;
                                            break;
                                        }
                                    }
                                }
                                "error" => {
                                    if msg.id.as_deref() != Some(SUBSCRIPTION_ID) {
                                        continue;
                                    }
                                    let errs = msg.payload.unwrap_or(serde_json::Value::Array(Vec::new()));
                                    let _ = tx.send(Err(graphql_error(errs, 0))).await;
                                    break;
                                }
                                "complete" => {
                                    if msg.id.as_deref() != Some(SUBSCRIPTION_ID) {
                                        continue;
                                    }
                                    completed = true;
                                    break;
                                }
                                "ping"
                                    if ws
                                        .send(Message::Text(r#"{"type":"pong"}"#.into()))
                                        .await
                                        .is_err() =>
                                {
                                    break;
                                }
                                _ => {}
                            }
                        }
                        Some(Ok(Message::Ping(data))) => {
                            if ws.send(Message::Pong(data)).await.is_err() {
                                break;
                            }
                        }
                        Some(Ok(Message::Pong(_))) | Some(Ok(Message::Binary(_))) | Some(Ok(Message::Frame(_))) => {}
                        Some(Ok(Message::Close(frame))) => {
                            if let Some(f) = frame
                                && f.code != CloseCode::Normal
                                && f.code != CloseCode::Status
                            {
                                let detail = if f.reason.is_empty() {
                                    format!("the service closed the subscription ({})", f.code)
                                } else {
                                    format!("the service closed the subscription: {}", f.reason)
                                };
                                let _ = tx.send(Err(CallError::failed(ErrCode::Unavailable, detail))).await;
                            }
                            completed = true;
                            break;
                        }
                        Some(Err(err)) => {
                            let _ = tx.send(Err(CallError::failed(
                                ErrCode::Unavailable,
                                format!("the subscription's connection was lost: {err}"),
                            ).caused_by(err))).await;
                            completed = true;
                            break;
                        }
                        None => {
                            completed = true;
                            break;
                        }
                    }
                }
            }
        }
        if !completed {
            let _ = ws
                .send(Message::Text(
                    format!(r#"{{"type":"complete","id":"{SUBSCRIPTION_ID}"}}"#).into(),
                ))
                .await;
            let _ = ws
                .close(Some(CloseFrame {
                    code: CloseCode::Normal,
                    reason: "".into(),
                }))
                .await;
        }
    });

    Ok(GraphQlSubscription {
        rx,
        task: Some(task),
    })
}

#[derive(serde::Deserialize)]
struct WsEnvelope {
    #[serde(rename = "type")]
    msg_type: String,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    payload: Option<serde_json::Value>,
}

fn to_ws_url(url: &str) -> String {
    if let Some(rest) = url.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = url.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        url.to_string()
    }
}

fn handshake_err(http_url: &str, err: WsError) -> CallError {
    CallError::failed(
        ErrCode::Unavailable,
        format!("GET {}: {err}", shown_url(http_url)),
    )
    .caused_by(err)
}
