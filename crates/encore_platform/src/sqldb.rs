//! Tunnelling a Postgres connection to a database on Encore Cloud.
//!
//! The platform's `sqldb-connect` route carries one Postgres connection over a
//! WebSocket, as the Go CLI's `encore db shell --env` used it:
//!
//! * **The client's startup message goes in the handshake**, base64-encoded in
//!   `X-Startup-Message`, whole: its length prefix, the protocol version and
//!   the parameters. The platform opens the connection to the database with it
//!   *before* upgrading, logging in as `role` itself, so a database that does
//!   not exist or a role the caller may not use is a refusal of the handshake
//!   ([`PlatformError::Api`], with `database_not_found` or
//!   `permission_denied`), not something that arrives on the socket.
//! * **After that the socket is the connection's bytes**, both ways, in binary
//!   messages, starting with what the database sends after authenticating —
//!   its parameter statuses, its `BackendKeyData` and `ReadyForQuery`. The
//!   client is never asked to authenticate by the database: whoever bridges a
//!   Postgres client onto the tunnel tells it `AuthenticationOk` itself.
//! * **A text message is a cancel request**: the base64 of the raw
//!   `CancelRequest` a client sent, which the platform delivers to the database
//!   on a connection of its own. It is sent on the socket of the connection
//!   being cancelled, since there is nothing else to address it to.
//!
//! The platform pings every 25 seconds and drops a socket that has not
//! answered within 30, as it does for the log stream. Pongs are queued by the
//! read and flushed by the next read or write, so a [`TunnelReader`] that is
//! kept polled keeps the tunnel alive.

use base64::Engine as _;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

use crate::PlatformClient;
use crate::app::check_app_id;
use crate::config::path_segment;
use crate::error::PlatformError;
use crate::secret::Secret;
use crate::websocket::{self, Socket};

/// Whom the platform connects to the database as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Role {
    /// Reads only. What the platform picks when none is named.
    #[default]
    Read,
    /// Reads and writes rows.
    Write,
    /// Changes the schema too.
    Admin,
    /// The database server's superuser.
    Superuser,
}

impl Role {
    /// The name the platform knows the role by.
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Read => "read",
            Role::Write => "write",
            Role::Admin => "admin",
            Role::Superuser => "superuser",
        }
    }
}

impl std::fmt::Display for Role {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Opens a tunnel to `database` (its Encore name) in `app`'s environment `env`,
/// connected as `role`.
///
/// `startup` is the client's startup message, whole. `app` is the app's id, as
/// `encore.app.json` records it; `env` is an environment's name or id.
pub async fn connect(
    client: &PlatformClient,
    token: &Secret,
    app: &str,
    env: &str,
    database: &str,
    role: Role,
    startup: &[u8],
) -> Result<Tunnel, PlatformError> {
    let path = format!(
        "/apps/{}/envs/{}/sqldb-connect/{}?role={}",
        check_app_id(app)?,
        path_segment(env),
        path_segment(database),
        role.as_str(),
    );
    let startup = base64::engine::general_purpose::STANDARD.encode(startup);
    let (socket, url) =
        websocket::dial(client, token, &path, &[("x-startup-message", &startup)]).await?;
    Ok(Tunnel { socket, url })
}

/// An open tunnel, logged in to the database.
pub struct Tunnel {
    socket: Socket,
    url: String,
}

/// Names the tunnel rather than its socket, as [`crate::logs::LogStream`] does.
impl std::fmt::Debug for Tunnel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tunnel").field("url", &self.url).finish()
    }
}

impl Tunnel {
    /// Splits the tunnel into the half that sends to the database and the half
    /// that receives from it, to drive from tasks of their own.
    pub fn split(self) -> (TunnelWriter, TunnelReader) {
        let (sink, stream) = self.socket.split();
        (
            TunnelWriter {
                sink,
                url: self.url.clone(),
            },
            TunnelReader {
                stream,
                url: self.url,
            },
        )
    }
}

/// The half of a [`Tunnel`] that sends to the database.
pub struct TunnelWriter {
    sink: SplitSink<Socket, Message>,
    url: String,
}

impl TunnelWriter {
    /// Sends bytes of the connection to the database.
    pub async fn send(&mut self, bytes: Vec<u8>) -> Result<(), PlatformError> {
        self.write(Message::Binary(bytes.into())).await
    }

    /// Asks the platform to cancel what the connection is running: `request` is
    /// the `CancelRequest` the client sent, whole.
    pub async fn cancel(&mut self, request: &[u8]) -> Result<(), PlatformError> {
        let encoded = base64::engine::general_purpose::STANDARD.encode(request);
        self.write(Message::Text(encoded.into())).await
    }

    /// Closes the tunnel, telling the platform so.
    pub async fn close(&mut self) {
        let _ = self.sink.close().await;
    }

    async fn write(&mut self, message: Message) -> Result<(), PlatformError> {
        self.sink
            .send(message)
            .await
            .map_err(|source| PlatformError::Stream {
                url: self.url.clone(),
                source,
            })
    }
}

/// The half of a [`Tunnel`] that receives from the database.
pub struct TunnelReader {
    stream: SplitStream<Socket>,
    url: String,
}

impl TunnelReader {
    /// The next bytes of the connection from the database, or `None` once the
    /// platform has closed the tunnel.
    ///
    /// Keeping this polled is also what keeps the tunnel alive; see the module
    /// note on pings.
    pub async fn recv(&mut self) -> Option<Result<Vec<u8>, PlatformError>> {
        loop {
            match self.stream.next().await? {
                Ok(Message::Binary(bytes)) => return Some(Ok(bytes.into())),
                Ok(Message::Close(_)) => return None,
                // The platform sends the connection as binary only; pings are
                // answered by reading, and the rest carries nothing.
                Ok(Message::Text(_) | Message::Ping(_) | Message::Pong(_) | Message::Frame(_)) => {}
                Err(WsError::ConnectionClosed | WsError::AlreadyClosed) => return None,
                Err(source) => {
                    return Some(Err(PlatformError::Stream {
                        url: self.url.clone(),
                        source,
                    }));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::Router;
    use axum::extract::State;
    use axum::extract::ws::{Message as ServerMessage, WebSocket, WebSocketUpgrade};
    use axum::http::{HeaderMap, StatusCode, Uri};
    use axum::response::IntoResponse;

    use super::*;
    use crate::PlatformConfig;

    /// What the fake platform was asked for and sent.
    #[derive(Clone, Default)]
    struct Seen {
        uri: Arc<Mutex<Option<Uri>>>,
        headers: Arc<Mutex<Option<HeaderMap>>>,
        /// Every message the client sent, text ones prefixed with `text:`.
        received: Arc<Mutex<Vec<String>>>,
    }

    #[derive(Clone)]
    struct Platform {
        seen: Seen,
        /// The refusal to answer the handshake with, if any: a status and the
        /// platform's error code.
        refuse: Option<(StatusCode, &'static str)>,
    }

    async fn serve(refuse: Option<(StatusCode, &'static str)>) -> (String, Seen) {
        let state = Platform {
            seen: Seen::default(),
            refuse,
        };
        let seen = state.seen.clone();
        let app = Router::new().fallback(handle).with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), seen)
    }

    /// Accepts a tunnel, sends `hello`, then echoes each binary message back
    /// and records everything until the client closes.
    async fn handle(
        State(platform): State<Platform>,
        uri: Uri,
        headers: HeaderMap,
        upgrade: WebSocketUpgrade,
    ) -> axum::response::Response {
        *platform.seen.uri.lock().unwrap() = Some(uri);
        *platform.seen.headers.lock().unwrap() = Some(headers);
        if let Some((status, code)) = platform.refuse {
            let body = format!(r#"{{"ok":false,"error":{{"code":"{code}","detail":null}}}}"#);
            return (
                status,
                [(axum::http::header::CONTENT_TYPE, "application/json")],
                body,
            )
                .into_response();
        }
        let received = platform.seen.received.clone();
        upgrade.on_upgrade(move |mut socket: WebSocket| async move {
            let _ = socket
                .send(ServerMessage::Binary(b"hello".to_vec().into()))
                .await;
            while let Some(Ok(message)) = socket.recv().await {
                match message {
                    ServerMessage::Binary(bytes) => {
                        received
                            .lock()
                            .unwrap()
                            .push(String::from_utf8_lossy(&bytes).into_owned());
                        let _ = socket.send(ServerMessage::Binary(bytes)).await;
                    }
                    ServerMessage::Text(text) => {
                        received
                            .lock()
                            .unwrap()
                            .push(format!("text:{}", text.as_str()));
                    }
                    // Answered, as the platform's `WriteClose` does, so the
                    // client sees the tunnel end rather than reset.
                    ServerMessage::Close(_) => {
                        let _ = socket.send(ServerMessage::Close(None)).await;
                        break;
                    }
                    _ => {}
                }
            }
        })
    }

    fn client(base: &str) -> PlatformClient {
        PlatformClient::new(PlatformConfig::new(base, "9.9.9").unwrap()).unwrap()
    }

    async fn open(base: &str, role: Role) -> Result<Tunnel, PlatformError> {
        connect(
            &client(base),
            &Secret::new("tok-123"),
            "shop-a4b2",
            "prod",
            "orders",
            role,
            b"\x00\x00\x00\x08startup",
        )
        .await
    }

    #[tokio::test]
    async fn asks_for_the_database_as_the_role_with_the_startup_message() {
        let (base, seen) = serve(None).await;
        let tunnel = open(&base, Role::Admin).await.unwrap();
        drop(tunnel);

        let uri = seen.uri.lock().unwrap().clone().unwrap();
        assert_eq!(uri.path(), "/apps/shop-a4b2/envs/prod/sqldb-connect/orders");
        assert_eq!(uri.query(), Some("role=admin"));
        let headers = seen.headers.lock().unwrap().clone().unwrap();
        let startup = headers["x-startup-message"].to_str().unwrap();
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(startup)
                .unwrap(),
            b"\x00\x00\x00\x08startup"
        );
        assert_eq!(headers["authorization"], "Bearer tok-123");
        assert_eq!(headers["origin"], "http://encore-cli.local");
    }

    #[tokio::test]
    async fn carries_the_connection_as_binary_and_a_cancel_as_text() {
        let (base, seen) = serve(None).await;
        let (mut writer, mut reader) = open(&base, Role::Read).await.unwrap().split();

        assert_eq!(reader.recv().await.unwrap().unwrap(), b"hello");
        writer.send(b"query".to_vec()).await.unwrap();
        assert_eq!(reader.recv().await.unwrap().unwrap(), b"query");
        writer.cancel(b"cancel!").await.unwrap();
        // The echo of a message sent after the cancel says the platform has
        // seen the cancel too: it reads the socket in order.
        writer.send(b"after".to_vec()).await.unwrap();
        assert_eq!(reader.recv().await.unwrap().unwrap(), b"after");
        writer.close().await;

        assert_eq!(
            *seen.received.lock().unwrap(),
            [
                "query".to_owned(),
                format!(
                    "text:{}",
                    base64::engine::general_purpose::STANDARD.encode(b"cancel!")
                ),
                "after".to_owned(),
            ]
        );
    }

    /// A database the environment does not have is refused at the handshake,
    /// with the platform's code intact for the caller to explain.
    #[tokio::test]
    async fn reports_a_refusal_with_the_platform_code_intact() {
        let (base, _) = serve(Some((StatusCode::NOT_FOUND, "database_not_found"))).await;
        let err = open(&base, Role::Read).await.unwrap_err();
        assert_eq!(err.code(), Some("database_not_found"));
        assert_eq!(err.http_status(), Some(404));
    }

    #[tokio::test]
    async fn escapes_the_environment_and_database_names() {
        let (base, seen) = serve(None).await;
        drop(
            connect(
                &client(&base),
                &Secret::new("tok"),
                "shop-a4b2",
                "feature/x",
                "a b",
                Role::Superuser,
                b"",
            )
            .await
            .unwrap(),
        );
        let uri = seen.uri.lock().unwrap().clone().unwrap();
        assert_eq!(
            uri.path(),
            "/apps/shop-a4b2/envs/feature%2Fx/sqldb-connect/a%20b"
        );
        assert_eq!(uri.query(), Some("role=superuser"));
    }
}
