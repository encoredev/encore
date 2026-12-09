//! The daemon's dev dashboard: the listener its frontend is served on, beside
//! the daemon's API.

use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use anyhow::Context;
use encore_lib::settings::listen;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

/// The dev dashboard's default localhost port. Overridable via
/// `ENCORE_DEVDASH_LISTEN_ADDR` (like the v1 daemon).
const DEFAULT_DASH_PORT: u16 = 9400;

/// Handle to the daemon's dev dashboard, cloned into each run.
#[derive(Clone)]
pub struct Dashboard {
    /// Where the dashboard is served.
    addr: SocketAddr,
}

/// The dashboard's listener, bound and not yet served: see
/// [`Dashboard::bind`].
pub struct DashboardListener {
    listener: TcpListener,
    shutdown: CancellationToken,
}

impl DashboardListener {
    /// Serves `app` — the daemon's API — with the dashboard's frontend behind
    /// it, until the token given to [`Dashboard::bind`] fires.
    pub fn serve(self, app: axum::Router) {
        let app = app.merge(encore_devdash::frontend());
        tokio::spawn(async move {
            let shutdown = self.shutdown.cancelled_owned();
            if let Err(err) = encore_devdash::serve(self.listener, app, shutdown).await {
                tracing::warn!("dev dashboard server error: {err}");
            }
        });
    }
}

impl Dashboard {
    /// Binds the dashboard listener, to be served until `shutdown` fires.
    ///
    /// Bound and served in two steps because what is served there beside the
    /// dashboard — the daemon's API — is made from a daemon that is itself
    /// made with the dashboard.
    ///
    /// A bind failure is returned as an error, so a dashboard that can't bind
    /// fails daemon startup. Binding retries with backoff for a few seconds
    /// first, to tolerate a port briefly held by a predecessor daemon.
    pub async fn bind(shutdown: CancellationToken) -> anyhow::Result<(Self, DashboardListener)> {
        let dash_addr = dash_listen_addr()?;
        let dash_listener = bind_listener("dev dashboard", dash_addr).await?;
        let dash_local = dash_listener.local_addr().unwrap_or(dash_addr);
        tracing::info!(dashboard = %dash_local, "serving dev dashboard");

        Ok((
            Self { addr: dash_local },
            DashboardListener {
                listener: dash_listener,
                shutdown,
            },
        ))
    }

    /// The address the dashboard is served on.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// The URL an `encore test` process reaches the service, gateway or
    /// frontend `name` at: the endpoint that answers every request with an
    /// error, as none runs under `encore test` (see
    /// [`calls`](super::test::calls)).
    pub fn test_url(&self, target: super::test::calls::Target, name: &str) -> String {
        let base = format!("http://{}", listen::advertised(self.addr));
        target.url(&base, name)
    }

    /// Where the dashboard shows the workspace `app_ref` names. See
    /// [`workspace_url`].
    pub fn workspace_url(&self, app_ref: &str) -> String {
        let base = format!("http://{}", listen::advertised(self.addr));
        workspace_url(&base, app_ref)
    }
}

/// Where the dashboard served at `base` ("http://127.0.0.1:9400") shows the
/// workspace `app_ref` names: `<app-id>`, or `<app-id>#<workspace>` (see
/// [`Identity::app_ref`](super::app_registry::Identity::app_ref)).
///
/// The ref is one segment of the URL's path, escaped, so the `#` of a
/// workspace's ref is `%23` and not where the URL's fragment starts.
pub fn workspace_url(base: &str, app_ref: &str) -> String {
    format!("{base}/{}", url_segment(app_ref))
}

/// `text` as one segment of a URL's path: anything but the characters that
/// need no escaping, escaped.
pub(crate) fn url_segment(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            b => format!("%{b:02X}"),
        })
        .collect()
}

/// Resolves the dashboard listen address: `ENCORE_DEVDASH_LISTEN_ADDR` if set,
/// else `127.0.0.1:9400`. Mirrors the Go daemon's `EncoreDevDashListenAddr`.
pub(crate) fn dash_listen_addr() -> anyhow::Result<SocketAddr> {
    match std::env::var("ENCORE_DEVDASH_LISTEN_ADDR") {
        Ok(addr) if !addr.is_empty() => addr
            .parse()
            .with_context(|| format!("parse ENCORE_DEVDASH_LISTEN_ADDR {addr:?}")),
        _ => Ok(SocketAddr::from(([127, 0, 0, 1], DEFAULT_DASH_PORT))),
    }
}

/// How long a listener's address has to stay taken before an Encore v1 daemon
/// is stopped for it: longer than a predecessor daemon takes to release it.
const V1_DAEMON_GRACE: Duration = Duration::from_secs(1);

/// Binds one of the dashboard's listeners, retrying with backoff (50ms up to
/// 500ms, giving up after ~5s) while the address is briefly unavailable — e.g. a
/// predecessor daemon still releasing the port. `component` names it in logs.
///
/// An address that stays taken may be an Encore v1 daemon's: one an Encore v1
/// installed before this one left running serves its dashboard on the same
/// port, and would keep it for as long as it runs. That daemon is stopped (see
/// [`crate::v1::stop_daemon`]), and binding retries for another ~5s.
async fn bind_listener(component: &str, addr: SocketAddr) -> anyhow::Result<TcpListener> {
    bind_listener_stopping(component, addr, crate::v1::stop_daemon).await
}

/// [`bind_listener`], stopping the Encore v1 daemon with `stop_v1_daemon`,
/// which returns whether there was one.
async fn bind_listener_stopping<F, Fut>(
    component: &str,
    addr: SocketAddr,
    stop_v1_daemon: F,
) -> anyhow::Result<TcpListener>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = bool>,
{
    let mut delay = Duration::from_millis(50);
    let start = tokio::time::Instant::now();
    let mut deadline = start + Duration::from_secs(5);
    let mut stop_v1_daemon = Some(stop_v1_daemon);
    loop {
        let err = match TcpListener::bind(addr).await {
            Ok(listener) => return Ok(listener),
            Err(err) => err,
        };
        if err.kind() == io::ErrorKind::AddrInUse
            && start.elapsed() >= V1_DAEMON_GRACE
            && let Some(stop) = stop_v1_daemon.take()
            && stop().await
        {
            tracing::info!(
                "{component}: {addr} is taken and an Encore v1 daemon was running; \
                 stopped it, as one started before Encore v2 was installed serves its dashboard there"
            );
            deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(anyhow::Error::new(err))
                .with_context(|| format!("start {component} on {addr}"));
        }
        tracing::warn!("{component}: unable to listen on {addr}, retrying: {err}");
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_millis(500));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_workspace_url_names_the_workspace_by_its_ref_in_one_segment() {
        let base = "http://127.0.0.1:9400";
        assert_eq!(
            workspace_url(base, "shopfront"),
            "http://127.0.0.1:9400/shopfront"
        );
        assert_eq!(
            workspace_url(base, "shopfront#shopfront-checkout-redesign"),
            "http://127.0.0.1:9400/shopfront%23shopfront-checkout-redesign"
        );
        assert_eq!(
            workspace_url(base, "my shop#wip/1?x"),
            "http://127.0.0.1:9400/my%20shop%23wip%2F1%3Fx"
        );
    }

    #[tokio::test]
    async fn a_v1_daemon_on_the_dashboard_port_is_stopped_for_it() {
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = held.local_addr().unwrap();
        let held = std::sync::Mutex::new(Some(held));

        // The "v1 daemon" lets go of the port when it is stopped.
        let listener = bind_listener_stopping("test", addr, || async {
            held.lock().unwrap().take().is_some()
        })
        .await
        .unwrap();
        assert_eq!(listener.local_addr().unwrap(), addr);
        assert!(held.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn a_free_address_stops_no_v1_daemon() {
        let listener = bind_listener_stopping("test", "127.0.0.1:0".parse().unwrap(), || async {
            panic!("stopped a v1 daemon for a free address")
        })
        .await;
        assert!(listener.is_ok());
    }
}
