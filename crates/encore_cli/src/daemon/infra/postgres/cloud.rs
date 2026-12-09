//! Reaching an app's databases on Encore Cloud from this machine.
//!
//! `encore postgres shell --env`, `conn-uri --env` and `proxy --env` connect a
//! Postgres client to a deployed environment's database. The platform carries
//! each connection over a WebSocket of its own ([`encore_platform::sqldb`]),
//! so the daemon listens on a local port and bridges every client that
//! connects there onto a tunnel, as the Go daemon did:
//!
//! 1. The client's startup is read here: TLS and GSS encryption are declined,
//!    since the client is on this machine, and with a [`CloudDatabases::password`]
//!    the client is asked for it in clear text and refused if it is wrong.
//! 2. A tunnel is opened with the client's startup message, as the app's
//!    environment, database (the startup's `database`, an Encore name) and
//!    role. The platform logs in to the database itself; a refusal is told to
//!    the client as a `FATAL` error naming what was wrong.
//! 3. The client is told `AuthenticationOk`, and from then on the connection's
//!    bytes are copied both ways. The database's `BackendKeyData` is noted on
//!    the way, so that a client's cancel request, which arrives on a connection
//!    of its own, can be sent on the tunnel of the connection it cancels.
//!
//! The listener is the daemon's, not the CLI's, so that `conn-uri` can print a
//! connection string and exit: it is closed once nothing has been connected
//! through it for [`IDLE`].

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::BytesMut;
use encore_platform::sqldb::{self, Role};
use encore_platform::{AuthError, PlatformClient, PlatformError, TokenSource};
use postgres_protocol::message::startup::StartupResponse;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

/// How long a `conn-uri` listener waits with nothing connected before it
/// closes: long enough to paste the string into a client, and to reconnect.
pub const IDLE: Duration = Duration::from_secs(10 * 60);

/// The protocol codes of the requests a client may open a connection with.
const CANCEL_REQUEST: u32 = 80_877_102;
const SSL_REQUEST: u32 = 80_877_103;
const GSSENC_REQUEST: u32 = 80_877_104;

/// The longest startup packet Postgres accepts (`MAX_STARTUP_PACKET_LENGTH`).
const MAX_STARTUP_LEN: usize = 10_000;

/// Where the connections go, and what a client must give to be let through.
pub struct CloudDatabases {
    pub client: PlatformClient,
    pub tokens: TokenSource,
    /// The app's id on Encore Cloud.
    pub app_id: String,
    /// The environment's name or id.
    pub env: String,
    pub role: Role,
    /// The password a client must log in with, or `None` to let any client
    /// on this machine through.
    pub password: Option<String>,
}

/// Bridges each connection accepted on `listener` onto a tunnel to `target`,
/// until `cancel` is triggered or, with an `idle` timeout, until nothing has
/// been connected for that long. Connections still open then are left to end
/// on their own.
pub async fn serve(
    listener: TcpListener,
    target: Arc<CloudDatabases>,
    idle: Option<Duration>,
    cancel: CancellationToken,
) {
    let cancels = Arc::new(Cancels::default());
    let open = Arc::new(Open::default());
    loop {
        let idle_out = async {
            match idle {
                Some(after) if open.count.load(Ordering::SeqCst) == 0 => {
                    tokio::time::sleep(after).await
                }
                _ => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = idle_out => break,
            // A connection ended: start the idle wait over.
            _ = open.ended.notified() => {}
            accepted = listener.accept() => match accepted {
                Ok((stream, _peer)) => {
                    // Replies are small and latency-bound: don't let Nagle
                    // hold them back waiting for the client's ACK.
                    let _ = stream.set_nodelay(true);
                    open.count.fetch_add(1, Ordering::SeqCst);
                    let (target, cancels, open) = (target.clone(), cancels.clone(), open.clone());
                    tokio::spawn(async move {
                        if let Err(err) = bridge(stream, &target, &cancels).await {
                            tracing::debug!(error = %err, env = %target.env, "cloud db proxy: connection ended");
                        }
                        open.count.fetch_sub(1, Ordering::SeqCst);
                        open.ended.notify_one();
                    });
                }
                Err(err) => {
                    tracing::warn!(error = %err, "cloud db proxy: failed to accept connection");
                }
            },
        }
    }
}

/// How many connections are open, and word of each one ending.
#[derive(Default)]
struct Open {
    count: AtomicUsize,
    ended: Notify,
}

/// Identifies a connection to the database for a cancel request: the
/// `BackendKeyData` it was given.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CancelKey {
    process_id: i32,
    secret: Vec<u8>,
}

/// Where to send a cancel request for each open connection.
#[derive(Default)]
struct Cancels(Mutex<HashMap<CancelKey, mpsc::Sender<ToDatabase>>>);

/// What a connection's tunnel is sent.
enum ToDatabase {
    Bytes(Vec<u8>),
    /// A cancel request, whole.
    Cancel(Vec<u8>),
}

/// What a client opened its connection with.
#[derive(Debug, PartialEq, Eq)]
enum Hello {
    Startup {
        /// The startup message, whole, as the platform is sent it.
        raw: Vec<u8>,
        params: HashMap<String, String>,
    },
    Cancel {
        raw: Vec<u8>,
        key: CancelKey,
    },
}

/// A client refused, with the SQLSTATE and message it is told.
#[derive(Debug)]
struct Refusal {
    code: &'static str,
    message: String,
}

impl Refusal {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Refusal {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

/// Handles one client connection from its first byte to its last.
async fn bridge(
    mut client: TcpStream,
    target: &CloudDatabases,
    cancels: &Cancels,
) -> Result<(), String> {
    let (raw, params) = match read_hello(&mut client).await.map_err(|e| e.to_string())? {
        Hello::Startup { raw, params } => (raw, params),
        Hello::Cancel { raw, key } => {
            let tunnel = cancels.0.lock().unwrap().get(&key).cloned();
            if let Some(tunnel) = tunnel {
                let _ = tunnel.send(ToDatabase::Cancel(raw)).await;
            }
            return Ok(());
        }
    };

    let tunnel = match login(&mut client, target, &raw, &params).await {
        Ok(tunnel) => tunnel,
        Err(refusal) => {
            let _ = refuse(&mut client, &refusal).await;
            return Err(refusal.to_string());
        }
    };
    let mut ok = BytesMut::new();
    let _ = StartupResponse::AuthenticationOk.encode(&mut ok);
    client.write_all(&ok).await.map_err(|e| e.to_string())?;

    let (mut writer, mut reader) = tunnel.split();
    let (to_database, mut outbox) = mpsc::channel::<ToDatabase>(16);
    let (mut client_read, mut client_write) = client.into_split();

    // The tunnel's sending half is this task's alone, since a cancel request
    // from another connection is sent on it too.
    let sending = tokio::spawn(async move {
        while let Some(message) = outbox.recv().await {
            let sent = match message {
                ToDatabase::Bytes(bytes) => writer.send(bytes).await,
                ToDatabase::Cancel(request) => writer.cancel(&request).await,
            };
            if sent.is_err() {
                break;
            }
        }
        writer.close().await;
    });

    let upstream = {
        let to_database = to_database.clone();
        async move {
            let mut buf = vec![0u8; 16 * 1024];
            loop {
                match client_read.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if to_database
                            .send(ToDatabase::Bytes(buf[..n].to_vec()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
        }
    };

    let mut key = None;
    let downstream = async {
        let mut handshake = Handshake::default();
        while let Some(Ok(bytes)) = reader.recv().await {
            if let Some(found) = handshake.feed(&bytes) {
                cancels
                    .0
                    .lock()
                    .unwrap()
                    .insert(found.clone(), to_database.clone());
                key = Some(found);
            }
            if client_write.write_all(&bytes).await.is_err() {
                break;
            }
        }
        let _ = client_write.shutdown().await;
    };

    // Either side ending ends the connection.
    tokio::select! {
        _ = upstream => {}
        _ = downstream => {}
    }
    if let Some(key) = key {
        cancels.0.lock().unwrap().remove(&key);
    }
    drop(to_database);
    let _ = sending.await;
    Ok(())
}

/// Checks the client's password, if one is needed, and opens its tunnel.
async fn login(
    client: &mut TcpStream,
    target: &CloudDatabases,
    raw: &[u8],
    params: &HashMap<String, String>,
) -> Result<sqldb::Tunnel, Refusal> {
    // libpq always sends one, defaulting it to the user name.
    let database = params
        .get("database")
        .filter(|db| !db.is_empty())
        .ok_or_else(|| Refusal::new("3D000", "no database was named"))?;

    if let Some(password) = &target.password {
        let given = ask_password(client)
            .await
            .map_err(|err| Refusal::new("08P01", format!("reading the password: {err}")))?;
        if !same(given.as_bytes(), password.as_bytes()) {
            return Err(Refusal::new("28P01", "password authentication failed"));
        }
    }

    let token = target
        .tokens
        .access_token()
        .await
        .map_err(|err| match err {
            AuthError::NotLoggedIn | AuthError::SessionExpired => Refusal::new(
                "28000",
                format!("{err}: run `encore auth login` to connect to the Encore Platform"),
            ),
            other => Refusal::new(
                "08006",
                format!("could not authenticate to the Encore Platform: {other}"),
            ),
        })?;

    sqldb::connect(
        &target.client,
        &token,
        &target.app_id,
        &target.env,
        database,
        target.role,
        raw,
    )
    .await
    .map_err(|err| refused(target, database, &err))
}

/// Whether two passwords are the same, taking as long whichever byte differs.
fn same(given: &[u8], expected: &[u8]) -> bool {
    given.len() == expected.len()
        && given
            .iter()
            .zip(expected)
            .fold(0u8, |diff, (a, b)| diff | (a ^ b))
            == 0
}

/// Explains the platform's refusal to open a tunnel.
fn refused(target: &CloudDatabases, database: &str, err: &PlatformError) -> Refusal {
    let env = &target.env;
    match err.code() {
        Some("database_not_found") => Refusal::new(
            "3D000",
            format!("the {env:?} environment has no database named {database:?}"),
        ),
        Some("permission_denied") => Refusal::new(
            "42501",
            format!(
                "you may not connect to the {env:?} environment's databases as {}",
                target.role
            ),
        ),
        Some("env_not_found") => Refusal::new(
            "08004",
            format!("{} has no environment named {env:?}", target.app_id),
        ),
        _ => Refusal::new("08006", format!("Encore Platform: {}", chain(err))),
    }
}

/// An error with its sources, since the outermost alone often names only the
/// URL it failed to reach.
fn chain(err: &dyn std::error::Error) -> String {
    let mut message = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    message
}

/// Tells the client why it is refused, as a `FATAL` error.
async fn refuse<S: AsyncWrite + Unpin>(client: &mut S, refusal: &Refusal) -> std::io::Result<()> {
    let mut buf = BytesMut::new();
    StartupResponse::ErrorResponse {
        code: refusal.code,
        message: refusal.message.clone(),
    }
    .encode(&mut buf)?;
    client.write_all(&buf).await?;
    client.flush().await
}

/// Reads what the client opens its connection with, declining TLS and GSS
/// encryption until it sends a startup message or a cancel request.
async fn read_hello<S: AsyncRead + AsyncWrite + Unpin>(client: &mut S) -> std::io::Result<Hello> {
    loop {
        let len = client.read_u32().await? as usize;
        if !(8..=MAX_STARTUP_LEN).contains(&len) {
            return Err(invalid(format!("a startup packet of {len} bytes")));
        }
        let mut raw = vec![0u8; len];
        raw[..4].copy_from_slice(&(len as u32).to_be_bytes());
        client.read_exact(&mut raw[4..]).await?;
        let code = u32::from_be_bytes(raw[4..8].try_into().unwrap());
        match code {
            SSL_REQUEST | GSSENC_REQUEST => {
                client.write_all(b"N").await?;
            }
            CANCEL_REQUEST if len >= 16 => {
                let process_id = i32::from_be_bytes(raw[8..12].try_into().unwrap());
                let secret = raw[12..].to_vec();
                return Ok(Hello::Cancel {
                    raw,
                    key: CancelKey { process_id, secret },
                });
            }
            // Protocol 3.0, and the minor versions after it, which the
            // platform's database negotiates.
            code if code >> 16 == 3 => {
                let params = parse_params(&raw[8..]);
                return Ok(Hello::Startup { raw, params });
            }
            code => return Err(invalid(format!("unknown startup request code {code}"))),
        }
    }
}

/// The startup message's parameters: NUL-terminated names and values, ended
/// by an empty name.
fn parse_params(mut body: &[u8]) -> HashMap<String, String> {
    let mut params = HashMap::new();
    let mut next = || {
        let end = body.iter().position(|&b| b == 0)?;
        let value = String::from_utf8_lossy(&body[..end]).into_owned();
        body = &body[end + 1..];
        Some(value)
    };
    while let Some(key) = next().filter(|key| !key.is_empty()) {
        let Some(value) = next() else { break };
        params.insert(key, value);
    }
    params
}

/// Asks the client for its password in clear text and reads it.
async fn ask_password<S: AsyncRead + AsyncWrite + Unpin>(
    client: &mut S,
) -> std::io::Result<String> {
    // AuthenticationCleartextPassword.
    client.write_all(&[b'R', 0, 0, 0, 8, 0, 0, 0, 3]).await?;
    client.flush().await?;
    let tag = client.read_u8().await?;
    let len = client.read_u32().await? as usize;
    if tag != b'p' || !(5..=MAX_STARTUP_LEN).contains(&len) {
        return Err(invalid("expected a password message"));
    }
    let mut body = vec![0u8; len - 4];
    client.read_exact(&mut body).await?;
    let end = body.iter().position(|&b| b == 0).unwrap_or(body.len());
    Ok(String::from_utf8_lossy(&body[..end]).into_owned())
}

fn invalid(message: impl Into<String>) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, message.into())
}

/// Looks through what the database sends at the start of a connection for its
/// `BackendKeyData`, until `ReadyForQuery` says the start is over.
///
/// What arrives is a byte stream, so a message may be split across chunks.
#[derive(Default)]
struct Handshake {
    buf: Vec<u8>,
    done: bool,
}

impl Handshake {
    /// Takes the next chunk, returning the connection's cancel key if this
    /// chunk completed it.
    fn feed(&mut self, bytes: &[u8]) -> Option<CancelKey> {
        if self.done {
            return None;
        }
        self.buf.extend_from_slice(bytes);
        let mut key = None;
        let mut at = 0;
        while self.buf.len() - at >= 5 {
            let tag = self.buf[at];
            let len = u32::from_be_bytes(self.buf[at + 1..at + 5].try_into().unwrap()) as usize;
            if len < 4 {
                // Not the protocol: stop looking rather than misread it.
                self.done = true;
                break;
            }
            if self.buf.len() - at < 1 + len {
                break;
            }
            let body = &self.buf[at + 5..at + 1 + len];
            match tag {
                b'K' if body.len() >= 8 => {
                    key = Some(CancelKey {
                        process_id: i32::from_be_bytes(body[..4].try_into().unwrap()),
                        secret: body[4..].to_vec(),
                    });
                }
                b'Z' => self.done = true,
                _ => {}
            }
            at += 1 + len;
            if self.done {
                break;
            }
        }
        if self.done {
            self.buf = Vec::new();
        } else {
            self.buf.drain(..at);
        }
        key
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use axum::Router;
    use axum::extract::State;
    use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
    use axum::http::{HeaderMap, StatusCode, Uri};
    use axum::response::IntoResponse;
    use base64::Engine as _;
    use encore_platform::{CredentialStore, Credentials, PlatformConfig};

    /// A backend message: its tag, then its length and body.
    fn message(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        out.extend_from_slice(&(body.len() as u32 + 4).to_be_bytes());
        out.extend_from_slice(body);
        out
    }

    fn key_data(process_id: i32, secret: i32) -> Vec<u8> {
        let mut body = process_id.to_be_bytes().to_vec();
        body.extend_from_slice(&secret.to_be_bytes());
        message(b'K', &body)
    }

    #[test]
    fn finds_the_cancel_key_across_chunks_until_ready_for_query() {
        let mut stream = message(b'S', b"server_version\x0016\x00");
        stream.extend(key_data(7, 42));
        stream.extend(message(b'Z', b"I"));
        // A key after the handshake is not the connection's.
        stream.extend(key_data(8, 43));

        let mut handshake = Handshake::default();
        let mut found = Vec::new();
        for chunk in stream.chunks(3) {
            found.extend(handshake.feed(chunk));
        }
        assert_eq!(
            found,
            [CancelKey {
                process_id: 7,
                secret: 42i32.to_be_bytes().to_vec()
            }]
        );
        assert!(handshake.done);
    }

    #[test]
    fn reads_startup_parameters() {
        let params = parse_params(b"user\x00encore\x00database\x00orders\x00\x00");
        assert_eq!(params["user"], "encore");
        assert_eq!(params["database"], "orders");
        assert_eq!(params.len(), 2);
    }

    /// A startup message for `params`, whole.
    fn startup(params: &[(&str, &str)]) -> Vec<u8> {
        let mut body = 196_608u32.to_be_bytes().to_vec();
        for (key, value) in params {
            body.extend_from_slice(key.as_bytes());
            body.push(0);
            body.extend_from_slice(value.as_bytes());
            body.push(0);
        }
        body.push(0);
        let mut raw = (body.len() as u32 + 4).to_be_bytes().to_vec();
        raw.extend(body);
        raw
    }

    #[tokio::test]
    async fn declines_tls_then_reads_the_startup_message_whole() {
        let (mut client, mut server) = tokio::io::duplex(1024);
        let raw = startup(&[("database", "orders")]);
        let mut sent = vec![0, 0, 0, 8];
        sent.extend_from_slice(&SSL_REQUEST.to_be_bytes());
        sent.extend_from_slice(&raw);
        client.write_all(&sent).await.unwrap();

        let hello = read_hello(&mut server).await.unwrap();
        let mut answer = [0u8; 1];
        client.read_exact(&mut answer).await.unwrap();
        assert_eq!(&answer, b"N");
        match hello {
            Hello::Startup { raw: got, params } => {
                assert_eq!(got, raw);
                assert_eq!(params["database"], "orders");
            }
            other => panic!("expected a startup, got {other:?}"),
        }
    }

    /// What the fake platform was asked, and the cancel requests it got.
    #[derive(Clone, Default)]
    struct Seen {
        uri: Arc<Mutex<Option<Uri>>>,
        startup: Arc<Mutex<Option<Vec<u8>>>>,
        cancels: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    /// A fake Encore Cloud: a database named `orders` that answers every
    /// query with `SELECT 0`; any other is refused as the platform does.
    async fn handle(
        State(seen): State<Seen>,
        uri: Uri,
        headers: HeaderMap,
        upgrade: WebSocketUpgrade,
    ) -> axum::response::Response {
        *seen.uri.lock().unwrap() = Some(uri.clone());
        let startup = headers["x-startup-message"].to_str().unwrap();
        *seen.startup.lock().unwrap() = Some(
            base64::engine::general_purpose::STANDARD
                .decode(startup)
                .unwrap(),
        );
        if !uri.path().ends_with("/sqldb-connect/orders") {
            return (
                StatusCode::NOT_FOUND,
                [(axum::http::header::CONTENT_TYPE, "application/json")],
                r#"{"ok":false,"error":{"code":"database_not_found","detail":null}}"#,
            )
                .into_response();
        }
        upgrade.on_upgrade(move |mut socket: WebSocket| async move {
            let mut hello = key_data(7, 42);
            hello.extend(message(b'Z', b"I"));
            let _ = socket.send(Message::Binary(hello.into())).await;
            while let Some(Ok(received)) = socket.recv().await {
                match received {
                    Message::Binary(bytes) if bytes.first() == Some(&b'Q') => {
                        let mut reply = message(b'C', b"SELECT 0\x00");
                        reply.extend(message(b'Z', b"I"));
                        let _ = socket.send(Message::Binary(reply.into())).await;
                    }
                    Message::Binary(bytes) if bytes.first() == Some(&b'X') => break,
                    Message::Text(text) => seen.cancels.lock().unwrap().push(
                        base64::engine::general_purpose::STANDARD
                            .decode(text.as_str())
                            .unwrap(),
                    ),
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            let _ = socket.send(Message::Close(None)).await;
        })
    }

    /// Serves a cloud proxy in front of a fake platform, and returns the
    /// proxy's port and what the platform sees.
    async fn proxy(role: Role, password: Option<&str>) -> (u16, Seen, tempfile::TempDir) {
        let seen = Seen::default();
        let app = Router::new().fallback(handle).with_state(seen.clone());
        let platform = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", platform.local_addr().unwrap());
        tokio::spawn(async move {
            let _ = axum::serve(platform, app).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let store = CredentialStore::at(dir.path().join(".auth_token"));
        let credentials: Credentials = serde_json::from_str(
            r#"{"access_token":"tok-123","token_type":"Bearer","expiry":"2999-01-01T00:00:00Z"}"#,
        )
        .unwrap();
        store.store(&credentials).unwrap();
        let client = PlatformClient::new(PlatformConfig::new(&base, "9.9.9").unwrap()).unwrap();
        let target = Arc::new(CloudDatabases {
            tokens: TokenSource::new(store, client.clone()),
            client,
            app_id: "shop-a4b2".to_owned(),
            env: "prod".to_owned(),
            role,
            password: password.map(str::to_owned),
        });

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(serve(listener, target, None, CancellationToken::new()));
        (port, seen, dir)
    }

    fn config(port: u16, database: &str, password: &str) -> tokio_postgres::Config {
        let mut config = tokio_postgres::Config::new();
        config
            .host("127.0.0.1")
            .port(port)
            .user("encore")
            .password(password)
            .dbname(database);
        config
    }

    #[tokio::test]
    async fn bridges_a_client_to_the_database_as_the_role() {
        let (port, seen, _dir) = proxy(Role::Write, Some("pw")).await;
        let (client, connection) = config(port, "orders", "pw")
            .connect(tokio_postgres::NoTls)
            .await
            .unwrap();
        tokio::spawn(connection);

        client.simple_query("SELECT 1 WHERE false").await.unwrap();

        let uri = seen.uri.lock().unwrap().clone().unwrap();
        assert_eq!(uri.path(), "/apps/shop-a4b2/envs/prod/sqldb-connect/orders");
        assert_eq!(uri.query(), Some("role=write"));
        let sent = seen.startup.lock().unwrap().clone().unwrap();
        assert_eq!(&sent[4..8], &196_608u32.to_be_bytes());
        assert_eq!(parse_params(&sent[8..])["database"], "orders");

        // A cancel request reaches the tunnel of the connection it names.
        client
            .cancel_token()
            .cancel_query(tokio_postgres::NoTls)
            .await
            .unwrap();
        let mut cancels = Vec::new();
        for _ in 0..100 {
            cancels = seen.cancels.lock().unwrap().clone();
            if !cancels.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(cancels.len(), 1);
        assert_eq!(&cancels[0][4..8], &CANCEL_REQUEST.to_be_bytes());
        assert_eq!(&cancels[0][8..], &[0, 0, 0, 7, 0, 0, 0, 42]);
    }

    #[tokio::test]
    async fn refuses_a_wrong_password_before_reaching_the_platform() {
        let (port, seen, _dir) = proxy(Role::Read, Some("pw")).await;
        let err = config(port, "orders", "wrong")
            .connect(tokio_postgres::NoTls)
            .await
            .err()
            .unwrap();
        assert_eq!(
            err.code(),
            Some(&tokio_postgres::error::SqlState::INVALID_PASSWORD)
        );
        assert!(seen.uri.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn tells_the_client_which_database_the_environment_lacks() {
        let (port, _seen, _dir) = proxy(Role::Read, None).await;
        let err = config(port, "missing", "")
            .connect(tokio_postgres::NoTls)
            .await
            .err()
            .unwrap();
        assert_eq!(
            err.code(),
            Some(&tokio_postgres::error::SqlState::INVALID_CATALOG_NAME)
        );
        let message = err.as_db_error().unwrap().message().to_owned();
        assert_eq!(
            message,
            r#"the "prod" environment has no database named "missing""#
        );
    }
}
