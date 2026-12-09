//! Streaming an environment's logs from the Encore Cloud platform.
//!
//! Three things about the WebSocket route shape the code below:
//!
//! * **The server pings every 25 seconds and expects a pong within 30.** That
//!   interval exists because the load balancer terminates connections idle for
//!   30 seconds — it is the whole reason this route is the usable one. Pongs are
//!   sent by simply reading: tungstenite queues a reply when it sees a ping and
//!   flushes it at the top of the next read, so a caller that keeps polling
//!   [`LogStream::next_line`] keeps the connection alive without doing anything.
//! * **One message can carry several lines**, which is why [`LogStream`] yields
//!   lines rather than messages.
//! * **The server sleeps three seconds before closing**, to work around a load
//!   balancer 502. So the end of a stream takes a moment to arrive; that is the
//!   platform pausing, not this client hanging.
//!
//! Logs are a live tail: the providers behind this start at *now* (Cloud
//! Logging's `TailLogEntries`, CloudWatch's `FilterLogEvents` from the current
//! timestamp) and carry no cursor. So there is nothing to resume from, and this
//! module does not reconnect — a dropped stream has lost whatever arrived during
//! the gap, and silently continuing would hide that.

use futures_util::StreamExt;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

use crate::PlatformClient;
use crate::app::check_app_id;
use crate::config::path_segment;
use crate::error::PlatformError;
use crate::secret::Secret;
use crate::websocket::{self, Socket};

pub const PRIMARY_ENV: &str = "@primary";

/// Opens the log stream for one environment.
///
/// `env` is a name, an environment id, or [`PRIMARY_ENV`]. `app` is the app's
/// slug or id — whatever `encore.app.json` records.
///
/// A handshake the platform refuses comes back as [`PlatformError::Api`], so the
/// caller can match on the code: `env_not_found` and `no_primary_env` are the
/// two worth distinguishing.
pub async fn stream(
    client: &PlatformClient,
    token: &Secret,
    app: &str,
    env: &str,
) -> Result<LogStream, PlatformError> {
    let path = format!(
        "/apps/{}/envs/{}/log",
        // Validated rather than encoded, as everywhere else in this crate: an
        // "id" holding a slash is not an id, and refusing it beats sending a
        // request built out of it.
        check_app_id(app)?,
        // `@primary` has to survive intact — the platform matches the literal
        // string — which `path_segment` is careful about.
        path_segment(env)
    );
    let (socket, url) = websocket::dial(client, token, &path, &[]).await?;
    Ok(LogStream {
        socket,
        url,
        pending: std::collections::VecDeque::new(),
    })
}

/// An open log stream, read one line at a time.
pub struct LogStream {
    socket: Socket,
    url: String,
    /// Lines from a message that carried more than one.
    pending: std::collections::VecDeque<String>,
}

/// Names the stream rather than its socket: what a reader wants from a
/// `{:?}` here is which environment this is, and the socket has nothing to add.
impl std::fmt::Debug for LogStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LogStream").field("url", &self.url).finish()
    }
}

impl LogStream {
    /// The next log line, or `None` when the platform closed the stream.
    ///
    /// Keeping this polled is also what keeps the connection alive; see the
    /// module note on pings.
    pub async fn next_line(&mut self) -> Option<Result<String, PlatformError>> {
        loop {
            if let Some(line) = self.pending.pop_front() {
                return Some(Ok(line));
            }

            match self.socket.next().await? {
                Ok(Message::Text(text)) => self.split_into_pending(&text),
                // Not a shape the platform sends today, but a log line is bytes
                // and reading it as one is closer to right than dropping it.
                Ok(Message::Binary(bytes)) => {
                    self.split_into_pending(&String::from_utf8_lossy(&bytes))
                }
                // Pings are answered by the read itself; a close ends the
                // stream, and the frames below carry nothing to show.
                Ok(Message::Close(_)) => return None,
                Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_)) => {}
                // The two ways a closed connection is reported. Both mean the
                // stream ended, which is not a failure to report.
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

    /// Queues a message's lines. One message can hold several, and the trailing
    /// newline a message often ends with is not a line of its own.
    fn split_into_pending(&mut self, message: &str) {
        let message = message.strip_suffix('\n').unwrap_or(message);
        self.pending.extend(message.split('\n').map(str::to_owned));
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

    /// What the fake platform was asked for, once it has been asked.
    #[derive(Clone, Default)]
    struct Asked {
        uri: Arc<Mutex<Option<Uri>>>,
        headers: Arc<Mutex<Option<HeaderMap>>>,
    }

    impl Asked {
        fn path(&self) -> String {
            self.uri.lock().unwrap().as_ref().unwrap().path().to_owned()
        }

        fn header(&self, name: &str) -> String {
            self.headers
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .get(name)
                .map(|value| value.to_str().unwrap().to_owned())
                .unwrap_or_default()
        }
    }

    #[derive(Clone)]
    struct Platform {
        asked: Asked,
        /// Messages to send once connected, then close. `None` refuses the
        /// handshake with the enveloped 404 the platform sends for an env it
        /// cannot resolve.
        sends: Option<Vec<String>>,
    }

    /// Starts a fake platform that accepts one log stream, and returns its base
    /// URL alongside a record of what it was asked for.
    async fn serve(sends: Option<Vec<&str>>) -> (String, Asked) {
        let state = Platform {
            asked: Asked::default(),
            sends: sends.map(|lines| lines.into_iter().map(str::to_owned).collect()),
        };
        let asked = state.asked.clone();

        let app = Router::new().fallback(handle).with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        (format!("http://{addr}"), asked)
    }

    async fn handle(
        State(platform): State<Platform>,
        uri: Uri,
        headers: HeaderMap,
        upgrade: WebSocketUpgrade,
    ) -> axum::response::Response {
        *platform.asked.uri.lock().unwrap() = Some(uri);
        *platform.asked.headers.lock().unwrap() = Some(headers);

        let Some(sends) = platform.sends else {
            return (
                StatusCode::NOT_FOUND,
                [(axum::http::header::CONTENT_TYPE, "application/json")],
                r#"{"ok":false,"error":{"code":"env_not_found","detail":null}}"#,
            )
                .into_response();
        };

        upgrade.on_upgrade(move |mut socket: WebSocket| async move {
            for message in sends {
                if socket
                    .send(ServerMessage::Text(message.into()))
                    .await
                    .is_err()
                {
                    return;
                }
            }
            let _ = socket.send(ServerMessage::Close(None)).await;
        })
    }

    /// Opens a stream against a fake platform, panicking if it is refused.
    async fn open(base: &str, app: &str, env: &str) -> LogStream {
        let client = PlatformClient::new(PlatformConfig::new(base, "9.9.9").unwrap()).unwrap();
        stream(&client, &Secret::new("tok-123"), app, env)
            .await
            .unwrap()
    }

    /// Every line the stream produced before it ended.
    async fn drain(mut logs: LogStream) -> Vec<String> {
        let mut lines = Vec::new();
        while let Some(line) = logs.next_line().await {
            lines.push(line.unwrap());
        }
        lines
    }

    #[tokio::test]
    async fn yields_each_line_of_a_message_that_carries_several() {
        // The Go CLI splits messages the same way, which is the evidence that
        // the platform really does send more than one line at a time.
        let (base, _) = serve(Some(vec!["first\nsecond\nthird"])).await;
        let logs = open(&base, "shop-a4b2", PRIMARY_ENV).await;
        assert_eq!(drain(logs).await, ["first", "second", "third"]);
    }

    /// A message ending in a newline is one line, not a line and a blank one.
    #[tokio::test]
    async fn does_not_invent_a_line_from_a_trailing_newline() {
        let (base, _) = serve(Some(vec!["only\n"])).await;
        let logs = open(&base, "shop-a4b2", PRIMARY_ENV).await;
        assert_eq!(drain(logs).await, ["only"]);
    }

    /// A blank line *between* two lines is real output and is kept.
    #[tokio::test]
    async fn keeps_a_blank_line_inside_a_message() {
        let (base, _) = serve(Some(vec!["before\n\nafter"])).await;
        let logs = open(&base, "shop-a4b2", PRIMARY_ENV).await;
        assert_eq!(drain(logs).await, ["before", "", "after"]);
    }

    #[tokio::test]
    async fn ends_when_the_platform_closes_the_stream() {
        let (base, _) = serve(Some(vec!["one", "two"])).await;
        let mut logs = open(&base, "shop-a4b2", PRIMARY_ENV).await;
        assert_eq!(logs.next_line().await.unwrap().unwrap(), "one");
        assert_eq!(logs.next_line().await.unwrap().unwrap(), "two");
        assert!(logs.next_line().await.is_none());
    }

    /// The handshake carries the token, and the `Origin` the platform's upgrader
    /// allowlists for the CLI — without which every connection is refused.
    #[tokio::test]
    async fn presents_the_credentials_and_the_origin_the_upgrader_requires() {
        let (base, asked) = serve(Some(vec!["hello"])).await;
        drain(open(&base, "shop-a4b2", PRIMARY_ENV).await).await;

        assert_eq!(asked.header("authorization"), "Bearer tok-123");
        assert_eq!(asked.header("origin"), "http://encore-cli.local");
        assert_eq!(asked.header("user-agent"), "EncoreCLI/9.9.9");
        assert_eq!(asked.header("x-encore-version"), "9.9.9");
    }

    /// `@primary` has to reach the platform intact — it matches the literal
    /// string — while an environment name that could change which endpoint the
    /// request reaches is escaped.
    #[tokio::test]
    async fn keeps_the_primary_placeholder_and_escapes_the_environment() {
        let (base, asked) = serve(Some(vec!["hello"])).await;
        drain(open(&base, "shop-a4b2", PRIMARY_ENV).await).await;
        assert_eq!(asked.path(), "/apps/shop-a4b2/envs/@primary/log");

        let (base, asked) = serve(Some(vec!["hello"])).await;
        drain(open(&base, "shop-a4b2", "feature/x").await).await;
        assert_eq!(asked.path(), "/apps/shop-a4b2/envs/feature%2Fx/log");
    }

    /// An app id is refused rather than escaped, as everywhere else in this
    /// crate: something holding a slash is not an id, and sending a request
    /// built out of it would be reaching a different endpoint than intended.
    #[tokio::test]
    async fn refuses_an_app_id_that_is_not_one() {
        let client =
            PlatformClient::new(PlatformConfig::new("http://127.0.0.1:1", "9.9.9").unwrap())
                .unwrap();
        let err = stream(&client, &Secret::new("tok"), "../admin", PRIMARY_ENV)
            .await
            .unwrap_err();

        assert!(
            matches!(err, PlatformError::InvalidAppId { .. }),
            "got {err:?}"
        );
    }

    /// A refused handshake is enveloped exactly as any other refusal, so the
    /// code survives to the caller instead of becoming "handshake failed".
    #[tokio::test]
    async fn reports_a_refusal_with_the_platform_code_intact() {
        let (base, _) = serve(None).await;
        let client = PlatformClient::new(PlatformConfig::new(&base, "9.9.9").unwrap()).unwrap();
        let err = stream(&client, &Secret::new("tok-123"), "shop-a4b2", "prod")
            .await
            .unwrap_err();

        assert_eq!(err.code(), Some("env_not_found"));
        assert_eq!(err.http_status(), Some(404));
    }

    /// Nothing listening at all is a connection failure, not a refusal — and
    /// says which URL it could not reach.
    #[tokio::test]
    async fn reports_an_unreachable_platform_as_a_stream_failure() {
        let client =
            PlatformClient::new(PlatformConfig::new("http://127.0.0.1:1", "9.9.9").unwrap())
                .unwrap();
        let err = stream(&client, &Secret::new("tok-123"), "shop-a4b2", "prod")
            .await
            .unwrap_err();

        match err {
            PlatformError::Stream { url, .. } => {
                assert_eq!(url, "ws://127.0.0.1:1/apps/shop-a4b2/envs/prod/log");
            }
            other => panic!("expected a stream failure, got {other:?}"),
        }
    }
}
