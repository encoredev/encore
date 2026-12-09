//! A web surface's front: its fallback port, which the run binds itself and
//! forwards to the process serving the surface — a frontend's dev server, or
//! a service hosting a frontend — on a port of its own. The process is
//! started on demand: each connection asks the run for it, as a request to a
//! service does, and is held until it listens. See
//! `workspace/docs/adr/0008-one-port-serves-the-app-by-name.md`. The surface
//! is first reached by name on the app port (ADR 0008, `run::app_port`),
//! which resolves it the same way; this port is where `*.localhost` does not
//! resolve.
//!
//! The forwarding is TCP, so a dev server's hot-reload socket, HTTP/2, and the
//! browser's `Host` all pass through as they are.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

use super::state::{Activity, ServiceActivity};

/// Where a front's connections go: the port the process serving its surface
/// listens on, which it starts if it has to.
#[async_trait]
pub(super) trait FrontResolver: Send + Sync {
    /// The port of the process serving the surface, once it listens.
    /// `unreachable` is the port a connection was last given and could not
    /// connect to: the process there has gone, and is to be started again.
    /// An error says why there is nothing to forward to.
    async fn resolve(&self, unreachable: Option<u16>) -> Result<u16, String>;
}

/// A web surface's fallback port, bound on the interface the app port is.
/// Dropping it stops listening and closes the connections going through it.
pub(super) struct Front {
    port: u16,
    cancel: CancellationToken,
}

/// The addresses a front on `ip` binds `port` at, those it must have first:
/// both loopback addresses for loopback, since `localhost` is either; a
/// wildcard on its own family's and the other's loopback; another
/// interface's address beside loopback, where `localhost` is.
pub(super) fn front_addrs(ip: IpAddr, port: u16) -> (Vec<SocketAddr>, Vec<SocketAddr>) {
    let v4 = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let v6 = SocketAddr::from((Ipv6Addr::LOCALHOST, port));
    match ip {
        ip if ip.is_loopback() => (vec![v4], vec![v6]),
        IpAddr::V4(ip) if ip.is_unspecified() => (vec![SocketAddr::from((ip, port))], vec![v6]),
        IpAddr::V6(ip) if ip.is_unspecified() => (vec![SocketAddr::from((ip, port))], vec![v4]),
        ip => (vec![v4, SocketAddr::new(ip, port)], vec![v6]),
    }
}

/// Whether a front on `ip` could bind `port`: every address it must have is
/// free (see [`front_addrs`]). A port free on loopback may be taken on the
/// interface the app port is on, and the other way round.
pub(super) fn front_port_free(ip: IpAddr, port: u16) -> bool {
    let (required, _) = front_addrs(ip, port);
    // Held together: binding each alone would not see one conflict with
    // another, as a wildcard and loopback can.
    let mut held = Vec::with_capacity(required.len());
    for addr in required {
        match std::net::TcpListener::bind(addr) {
            Ok(listener) => held.push(listener),
            Err(_) => return false,
        }
    }
    true
}

impl Front {
    /// Binds `port` on `ip`, the app port's interface — on loopback,
    /// `127.0.0.1` and, where the machine has it, `::1`: `localhost` is
    /// either. Fails if the address it must have can't be had.
    ///
    /// Each connection is forwarded to the port `resolver` gives it, and
    /// counted into `activity` under `key` while it is open, so that what
    /// serves the surface is not stopped as idle while a browser holds it.
    /// `cancel` stops it along with the run.
    ///
    /// A port in use is tried again for a moment: a front just dropped, as
    /// when a surface is removed and declared again, frees its port only once
    /// its listeners have seen it go.
    pub(super) async fn bind(
        ip: IpAddr,
        port: u16,
        resolver: Arc<dyn FrontResolver>,
        activity: Activity,
        key: String,
        cancel: &CancellationToken,
    ) -> io::Result<Self> {
        let (required, optional) = front_addrs(ip, port);
        let mut tries = 0;
        let first = loop {
            match std::net::TcpListener::bind(required[0]) {
                Err(err) if err.kind() == io::ErrorKind::AddrInUse && port != 0 && tries < 20 => {
                    tries += 1;
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                bound => break bound?,
            }
        };
        let port = first.local_addr()?.port();
        let mut listeners = vec![first];
        for addr in &required[1..] {
            listeners.push(std::net::TcpListener::bind(SocketAddr::new(
                addr.ip(),
                port,
            ))?);
        }
        listeners.extend(
            optional.iter().filter_map(|addr| {
                std::net::TcpListener::bind(SocketAddr::new(addr.ip(), port)).ok()
            }),
        );
        let cancel = cancel.child_token();
        let conn = Arc::new(Conn {
            resolver,
            activity,
            key,
        });
        for listener in listeners {
            listener.set_nonblocking(true)?;
            let listener = TcpListener::from_std(listener)?;
            tokio::spawn(serve(listener, conn.clone(), cancel.clone()));
        }
        Ok(Front { port, cancel })
    }

    /// The fallback port.
    pub(super) fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for Front {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// What every connection to one front shares.
struct Conn {
    resolver: Arc<dyn FrontResolver>,
    activity: Activity,
    key: String,
}

/// A request or connection counted into a surface's activity while it is
/// kept: what serves the surface is not stopped as idle while one is open.
pub(super) struct Counted {
    activity: Activity,
    key: String,
}

impl Counted {
    /// Counts one in, under `key`.
    pub(super) fn new(activity: Activity, key: String) -> Self {
        count(&activity, &key, true);
        Counted { activity, key }
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        count(&self.activity, &self.key, false);
    }
}

/// Counts one in (`open`) or out of the activity of `key`.
fn count(activity: &Activity, key: &str, open: bool) {
    let now = std::time::Instant::now();
    let mut activity = activity.lock().unwrap();
    let a = activity
        .entry(key.to_string())
        .or_insert(ServiceActivity::new(now));
    a.in_flight = match open {
        true => a.in_flight + 1,
        false => a.in_flight.saturating_sub(1),
    };
    a.last = now;
}

async fn serve(listener: TcpListener, conn: Arc<Conn>, cancel: CancellationToken) {
    loop {
        let accepted = tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            accepted = listener.accept() => accepted,
        };
        let Ok((inbound, _)) = accepted else {
            // Out of file descriptors, most likely: give the ones in use a
            // moment to be returned rather than spin.
            tokio::time::sleep(Duration::from_millis(50)).await;
            continue;
        };
        let (conn, cancel) = (conn.clone(), cancel.clone());
        tokio::spawn(async move {
            let _counted = Counted::new(conn.activity.clone(), conn.key.clone());
            tokio::select! {
                _ = cancel.cancelled() => {}
                _ = forward(inbound, &conn) => {}
            }
        });
    }
}

async fn forward(mut inbound: TcpStream, conn: &Conn) {
    // Once more if the port it is given has nobody listening: the process
    // there went away (it crashed, or was stopped as the connection came),
    // and the run starts it again.
    let mut unreachable = None;
    let mut outbound = None;
    for _ in 0..2 {
        match conn.resolver.resolve(unreachable).await {
            Err(why) => return refuse(inbound, &why).await,
            Ok(port) => match connect(port).await {
                Some(stream) => {
                    outbound = Some(stream);
                    break;
                }
                None => unreachable = Some(port),
            },
        }
    }
    let Some(mut outbound) = outbound else {
        let port = unreachable.unwrap_or_default();
        return refuse(inbound, &format!("nothing is listening on port {port}")).await;
    };
    let _ = inbound.set_nodelay(true);
    let _ = outbound.set_nodelay(true);
    let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
}

/// Answers a connection there is nothing to forward to with `why`, as an
/// HTTP error: what connects is a browser, as a rule, and a page saying what
/// went wrong beats a reset connection.
async fn refuse(mut inbound: TcpStream, why: &str) {
    // What the browser has sent is read first: closing a socket with unread
    // data resets it, and the response with it.
    let mut buf = [0u8; 8192];
    let _ = tokio::time::timeout(Duration::from_millis(100), inbound.read(&mut buf)).await;
    let body = format!("{why}\n");
    let response = format!(
        "HTTP/1.1 502 Bad Gateway\r\ncontent-type: text/plain; charset=utf-8\r\n\
         content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = inbound.write_all(response.as_bytes()).await;
    let _ = inbound.shutdown().await;
}

/// A connection to the process listening on `port`, on whichever loopback
/// address it listens on (see [`super::frontend::loopback_probe`]).
async fn connect(port: u16) -> Option<TcpStream> {
    for addr in [
        SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
        SocketAddr::from((Ipv6Addr::LOCALHOST, port)),
    ] {
        if let Ok(stream) = TcpStream::connect(addr).await {
            return Some(stream);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};

    /// A server on `addr` that answers each connection with `tag` and then
    /// what it was sent.
    async fn server(addr: SocketAddr, tag: &'static [u8]) -> u16 {
        let listener = TcpListener::bind(addr).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut conn, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 64];
                    if let Ok(n) = conn.read(&mut buf).await {
                        let _ = conn.write_all(tag).await;
                        let _ = conn.write_all(&buf[..n]).await;
                    }
                });
            }
        });
        port
    }

    async fn exchange(addr: SocketAddr, text: &[u8]) -> Vec<u8> {
        let mut conn = TcpStream::connect(addr).await.unwrap();
        conn.write_all(text).await.unwrap();
        let mut buf = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(5), conn.read_to_end(&mut buf)).await;
        buf
    }

    fn v4(port: u16) -> SocketAddr {
        SocketAddr::from((Ipv4Addr::LOCALHOST, port))
    }

    /// A resolver that answers with whatever port it is set to, recording
    /// what each call was told was unreachable.
    #[derive(Default)]
    struct Fixed {
        port: AtomicU16,
        calls: AtomicUsize,
        unreachable: Mutex<Vec<Option<u16>>>,
    }

    #[async_trait]
    impl FrontResolver for Fixed {
        async fn resolve(&self, unreachable: Option<u16>) -> Result<u16, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.unreachable.lock().unwrap().push(unreachable);
            match self.port.load(Ordering::SeqCst) {
                0 => Err("no dev server".to_string()),
                port => Ok(port),
            }
        }
    }

    async fn front(resolver: Arc<dyn FrontResolver>, activity: &Activity) -> Front {
        Front::bind(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            0,
            resolver,
            activity.clone(),
            "web".to_string(),
            &CancellationToken::new(),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_front_forwards_each_connection_where_it_is_told() {
        let resolver = Arc::new(Fixed::default());
        let activity = Activity::default();
        let front = front(resolver.clone(), &activity).await;

        resolver
            .port
            .store(server(v4(0), b"1:").await, Ordering::SeqCst);
        assert_eq!(exchange(v4(front.port()), b"hi").await, b"1:hi");

        // A process on a new port takes over on the same stable port.
        resolver
            .port
            .store(server(v4(0), b"2:").await, Ordering::SeqCst);
        assert_eq!(exchange(v4(front.port()), b"hi").await, b"2:hi");
        assert_eq!(resolver.calls.load(Ordering::SeqCst), 2);
    }

    /// A resolver whose answer waits for a port to be sent, as a start does
    /// for the dev server to listen.
    struct Held(tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<u16>>>);

    #[async_trait]
    impl FrontResolver for Held {
        async fn resolve(&self, _: Option<u16>) -> Result<u16, String> {
            let rx = self.0.lock().await.take().ok_or("asked twice")?;
            rx.await.map_err(|_| "never started".to_string())
        }
    }

    #[tokio::test]
    async fn a_connection_is_held_until_what_serves_it_listens() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let resolver = Arc::new(Held(tokio::sync::Mutex::new(Some(rx))));
        let activity = Activity::default();
        let front = front(resolver, &activity).await;
        let stable = front.port();
        let early = tokio::spawn(async move { exchange(v4(stable), b"early").await });
        tokio::time::sleep(Duration::from_millis(100)).await;
        // Open while it waits: what it waits for is not idle.
        assert_eq!(activity.lock().unwrap()["web"].in_flight, 1);
        tx.send(server(v4(0), b"up:").await).unwrap();
        assert_eq!(early.await.unwrap(), b"up:early");
    }

    #[tokio::test]
    async fn a_connection_counts_as_activity_while_it_is_open() {
        let resolver = Arc::new(Fixed::default());
        resolver
            .port
            .store(server(v4(0), b"").await, Ordering::SeqCst);
        let activity = Activity::default();
        let front = front(resolver, &activity).await;

        let _ = exchange(v4(front.port()), b"hi").await;
        // Counted out once it is closed, the moment of which is when it was
        // last needed.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while activity.lock().unwrap().get("web").map(|a| a.in_flight) != Some(0) {
            assert!(std::time::Instant::now() < deadline, "never counted out");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn an_unreachable_port_is_reported_and_resolved_again() {
        // A port nobody listens on, as when the dev server crashed.
        let gone = {
            let listener = std::net::TcpListener::bind(v4(0)).unwrap();
            listener.local_addr().unwrap().port()
        };
        struct Restarts {
            gone: u16,
            up: u16,
            seen: Mutex<Vec<Option<u16>>>,
        }
        #[async_trait]
        impl FrontResolver for Restarts {
            async fn resolve(&self, unreachable: Option<u16>) -> Result<u16, String> {
                self.seen.lock().unwrap().push(unreachable);
                Ok(match unreachable {
                    None => self.gone,
                    Some(_) => self.up,
                })
            }
        }
        let resolver = Arc::new(Restarts {
            gone,
            up: server(v4(0), b"again:").await,
            seen: Mutex::new(Vec::new()),
        });
        let front = front(resolver.clone(), &Activity::default()).await;
        assert_eq!(exchange(v4(front.port()), b"hi").await, b"again:hi");
        assert_eq!(*resolver.seen.lock().unwrap(), vec![None, Some(gone)]);
    }

    #[tokio::test]
    async fn a_connection_with_nothing_to_go_to_is_told_why() {
        let resolver = Arc::new(Fixed::default());
        let front = front(resolver, &Activity::default()).await;
        let answer = exchange(v4(front.port()), b"GET / HTTP/1.1\r\n\r\n").await;
        let answer = String::from_utf8(answer).unwrap();
        assert!(
            answer.starts_with("HTTP/1.1 502 Bad Gateway\r\n")
                && answer.ends_with("no dev server\n"),
            "{answer}"
        );
    }

    #[tokio::test]
    async fn a_process_listening_on_ipv6_loopback_is_reached() {
        // Some dev servers listen on `localhost` as `::1` only.
        let Ok(listener) = std::net::TcpListener::bind((Ipv6Addr::LOCALHOST, 0)) else {
            return; // no IPv6 on this machine
        };
        drop(listener);
        let resolver = Arc::new(Fixed::default());
        resolver.port.store(
            server(SocketAddr::from((Ipv6Addr::LOCALHOST, 0)), b"v6:").await,
            Ordering::SeqCst,
        );
        let front = front(resolver, &Activity::default()).await;
        assert_eq!(exchange(v4(front.port()), b"hi").await, b"v6:hi");
    }

    #[tokio::test]
    async fn dropping_a_front_frees_its_port() {
        let activity = Activity::default();
        let front = front(Arc::new(Fixed::default()), &activity).await;
        let port = front.port();
        let cancel = CancellationToken::new();
        let bind = |port| {
            Front::bind(
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                port,
                Arc::new(Fixed::default()),
                activity.clone(),
                "web".to_string(),
                &cancel,
            )
        };
        assert!(bind(port).await.is_err(), "taken while the front lives");
        drop(front);
        // At once: as when a frontend is removed and declared again.
        assert!(
            bind(port).await.is_ok(),
            "the port is free once the front is gone"
        );
    }

    /// A front binds the interface the app port does, and loopback beside
    /// it: its fallback URL says `localhost`.
    #[test]
    fn a_front_binds_the_app_ports_interface() {
        let addr = |s: &str| s.parse::<SocketAddr>().unwrap();
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert_eq!(
            front_addrs(ip("127.0.0.1"), 4001),
            (vec![addr("127.0.0.1:4001")], vec![addr("[::1]:4001")])
        );
        assert_eq!(
            front_addrs(ip("0.0.0.0"), 4001),
            (vec![addr("0.0.0.0:4001")], vec![addr("[::1]:4001")])
        );
        assert_eq!(
            front_addrs(ip("::"), 4001),
            (vec![addr("[::]:4001")], vec![addr("127.0.0.1:4001")])
        );
        assert_eq!(
            front_addrs(ip("192.168.1.5"), 4001),
            (
                vec![addr("127.0.0.1:4001"), addr("192.168.1.5:4001")],
                vec![addr("[::1]:4001")]
            )
        );
    }
}
