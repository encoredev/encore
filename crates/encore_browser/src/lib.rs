//! The browser Encore runs for a system test.
//!
//! A test drives its app's frontends with a tool of its own: Puppeteer,
//! Playwright, chromedp, chromiumoxide. Encore does not replace the tool. It
//! runs the browser the tool connects to, a headless Chromium, and stands on
//! both of the browser's sides:
//!
//! - Between the tool and the browser, on the DevTools Protocol
//!   ([`endpoint`]): it reads what the test has the browser do, and answers
//!   an adapter's word of which statement of the test is running.
//! - Between the browser and the app, as its HTTP proxy ([`proxy`]): it
//!   sends the app's usual addresses to the test session, makes each request
//!   the test's, and records it.
//!
//! Beside the tool's connection it has one of its own ([`recorder`]), which
//! records every page as rrweb does: the DOM, then each change to it.
//!
//! What comes of it is a [`Timeline`] of spans — statement, action, request
//! — each the child of what caused it, and a [`Recording`] that plays the
//! pages back beside it ([`viewer`]).
//!
//! This crate knows nothing of a test session: the daemon gives it the
//! routes and the headers, and takes the spans.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub mod endpoint;
pub mod proxy;
pub mod recorder;
pub mod timeline;
pub mod viewer;

pub use proxy::{Route, Tagging};
pub use recorder::Page;
pub use timeline::{Kind, Span, SpanId, Timeline, hex_id};

/// How long a browser has to start and say where its DevTools endpoint is.
const START_TIMEOUT: Duration = Duration::from_secs(30);

/// How to run a browser for a test.
#[derive(Debug, Default)]
pub struct Config {
    /// The browser: a Chromium, such as the `browser/chromium` component's
    /// `chrome-headless-shell`.
    pub executable: PathBuf,
    /// More arguments for it, after Encore's own.
    pub args: Vec<String>,
    /// Its window's size, in CSS pixels: 1280×800 when 0.
    pub window: (u32, u32),
    /// The app's addresses, and where the test session has each.
    pub routes: Vec<Route>,
    /// What makes a request to one of them the test's.
    pub tagging: Tagging,
    /// What `Encore.info` answers an adapter: whatever the session wants
    /// its adapters to know, such as where the recording will be.
    pub info: serde_json::Value,
    /// Handed each span of the timeline as it ends.
    pub spans: Option<mpsc::UnboundedSender<Span>>,
    /// Whether nothing of what the browser shows will be kept: a page the
    /// test closes then has no picture taken of how it was left.
    pub discard: bool,
}

/// Why a browser could not be had.
#[derive(Debug, thiserror::Error)]
pub enum LaunchError {
    #[error("could not start the browser {0}: {1}")]
    Spawn(PathBuf, std::io::Error),
    #[error("the browser did not start{0}")]
    NoEndpoint(String),
    #[error("could not make the browser's profile directory: {0}")]
    Profile(std::io::Error),
    #[error("could not listen for the browser: {0}")]
    Listen(std::io::Error),
    #[error("{0}")]
    Recorder(String),
}

/// A running browser. Dropping it ends it.
pub struct Browser {
    ws_url: String,
    child: tokio::process::Child,
    /// Its profile, which goes with it.
    _profile: tempfile::TempDir,
    recorder: Arc<recorder::Recorder>,
    timeline: Arc<Timeline>,
    cancel: CancellationToken,
}

/// What a browser recorded.
#[derive(Debug, Clone, Default)]
pub struct Recording {
    /// The pages it had, in the order they were opened.
    pub pages: Vec<Page>,
    /// Its timeline, oldest first.
    pub spans: Vec<Span>,
    /// A picture of each page open at the end, as a PNG, with its address.
    pub screenshots: Vec<(String, Vec<u8>)>,
    /// Whether the pages' recording was cut short for its size.
    pub truncated: bool,
}

/// The arguments Encore starts a browser with.
fn arguments(
    config: &Config,
    profile: &std::path::Path,
    proxy: std::net::SocketAddr,
) -> Vec<String> {
    let (width, height) = match config.window {
        (0, _) | (_, 0) => (1280, 800),
        size => size,
    };
    let mut args = vec![
        "--headless=new".to_string(),
        "--remote-debugging-port=0".into(),
        format!("--user-data-dir={}", profile.display()),
        format!("--window-size={width},{height}"),
        // Everything goes through the session's proxy, this machine's own
        // addresses too, which a browser would otherwise reach directly.
        format!("--proxy-server=http://{proxy}"),
        "--proxy-bypass-list=<-loopback>".into(),
        "--hide-scrollbars".into(),
        "--mute-audio".into(),
        "--no-first-run".into(),
        "--no-default-browser-check".into(),
        "--disable-extensions".into(),
        "--disable-sync".into(),
        "--disable-background-networking".into(),
        "--disable-component-update".into(),
        "--disable-default-apps".into(),
        "--disable-features=Translate,MediaRouter,OptimizationHints".into(),
        "--no-pings".into(),
        "--enable-automation".into(),
        // Keep out of the system keychain: a fresh profile otherwise stores
        // its encryption key there, which on macOS asks the developer.
        "--use-mock-keychain".into(),
        "--password-store=basic".into(),
    ];
    if cfg!(target_os = "linux") {
        // /dev/shm is small in containers, where CI runs.
        args.push("--disable-dev-shm-usage".into());
        // Chromium does not run sandboxed as root, which a container's
        // user often is.
        if std::env::var("USER").is_ok_and(|user| user == "root")
            || std::env::var("HOME").is_ok_and(|home| home == "/root")
        {
            args.push("--no-sandbox".into());
        }
    }
    args.extend(config.args.iter().cloned());
    args.push("about:blank".into());
    args
}

impl Browser {
    /// Starts a browser and everything around it. It is ready for a tool to
    /// connect to [`ws_url`](Self::ws_url) when this returns.
    pub async fn launch(config: Config) -> Result<Browser, LaunchError> {
        let cancel = CancellationToken::new();
        let guard = cancel.clone().drop_guard();
        let timeline = Arc::new(Timeline::new(config.spans.clone()));
        let proxy = proxy::Proxy::start(
            config.routes.clone(),
            config.tagging.clone(),
            timeline.clone(),
            cancel.clone(),
        )
        .await
        .map_err(LaunchError::Listen)?;

        let profile = tempfile::Builder::new()
            .prefix("encore-browser-")
            .tempdir()
            .map_err(LaunchError::Profile)?;
        let mut child = tokio::process::Command::new(&config.executable)
            .args(arguments(&config, profile.path(), proxy.addr))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|err| LaunchError::Spawn(config.executable.clone(), err))?;

        // The browser says where its endpoint is on stderr, then goes on
        // writing there: read to the end, so that it never waits on a full
        // pipe.
        let stderr = child.stderr.take().expect("piped");
        let (found, endpoint) = tokio::sync::oneshot::channel::<Result<String, String>>();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            let mut found = Some(found);
            let mut said = Vec::new();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(url) = line.strip_prefix("DevTools listening on ") {
                    if let Some(found) = found.take() {
                        let _ = found.send(Ok(url.trim().to_string()));
                    }
                } else if found.is_some() && !line.trim().is_empty() && said.len() < 20 {
                    said.push(line);
                }
            }
            if let Some(found) = found.take() {
                let _ = found.send(Err(said.join("\n")));
            }
        });
        let upstream = match tokio::time::timeout(START_TIMEOUT, endpoint).await {
            Ok(Ok(Ok(url))) => url,
            Ok(Ok(Err(said))) if said.is_empty() => {
                return Err(LaunchError::NoEndpoint(String::new()));
            }
            Ok(Ok(Err(said))) => return Err(LaunchError::NoEndpoint(format!(":\n{said}"))),
            _ => return Err(LaunchError::NoEndpoint(" in time".into())),
        };

        let recorder = recorder::Recorder::connect(&upstream, timeline.clone(), cancel.clone())
            .await
            .map_err(LaunchError::Recorder)?;
        let endpoint = endpoint::Endpoint::start(
            upstream,
            recorder.clone(),
            timeline.clone(),
            config.info,
            !config.discard,
            cancel.clone(),
        )
        .await
        .map_err(LaunchError::Listen)?;

        let cancel = guard.disarm();
        Ok(Browser {
            ws_url: endpoint.ws_url,
            child,
            _profile: profile,
            recorder,
            timeline,
            cancel,
        })
    }

    /// What a tool connects to: the address of a DevTools Protocol
    /// WebSocket, as a browser gives for itself.
    pub fn ws_url(&self) -> &str {
        &self.ws_url
    }

    /// Ends the browser. With `keep`, first takes what it recorded, and a
    /// picture of each page as it was left.
    pub async fn finish(mut self, keep: bool) -> Option<Recording> {
        let recording = if keep {
            let screenshots = self.recorder.screenshots().await;
            let (pages, truncated) = self.recorder.pages();
            Some(Recording {
                pages,
                spans: self.timeline.finish(),
                screenshots,
                truncated,
            })
        } else {
            self.timeline.finish();
            None
        };
        self.recorder.close_browser().await;
        if tokio::time::timeout(Duration::from_secs(2), self.child.wait())
            .await
            .is_err()
        {
            let _ = self.child.kill().await;
        }
        self.cancel.cancel();
        recording
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        self.cancel.cancel();
        let _ = self.child.start_kill();
    }
}
