//! Port allocation and readiness helpers for the run orchestrator.
//!
//! Process spawning, supervision, and output streaming are handled by the
//! [`encore_procmgr`] crate (see [`super::state`]); what remains here are the
//! two pieces procmgr doesn't cover for a local run: reserving a localhost
//! port for a service to listen on, and polling until it accepts connections
//! (procmgr has no readiness probe).

use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::net::{TcpSocket, TcpStream};
use tokio::sync::mpsc;
use tonic::Status;

use crate::daemon::pb::{RunMessage, run_message};

/// A sender for streaming structured run events back to the client.
pub type OutputTx = mpsc::Sender<Result<RunMessage, Status>>;

/// Wraps an event as a [`RunMessage`] stamped with the current time. Every
/// message the run emits is built here, so none goes out undated.
pub fn stamped(msg: run_message::Msg) -> RunMessage {
    RunMessage {
        msg: Some(msg),
        ts_unix_ms: unix_ms(SystemTime::now()),
    }
}

/// `at` in milliseconds since the Unix epoch.
pub fn unix_ms(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Picks a free TCP port on localhost by binding and immediately releasing
/// it, for what binds it right away. Anything else on the machine may be
/// handed the port from then on: a process that is built before it listens
/// is given a [`ReservedPort`] instead.
pub fn allocate_port() -> std::io::Result<u16> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    Ok(port)
}

/// A localhost port kept for a process that is yet to listen on it.
///
/// A process is told its port before it is built, and binds it only once it
/// runs: seconds later for a Go service, minutes for a Rust one. A port that
/// is merely picked ([`allocate_port`]) is anyone's in between, and Linux
/// hands it out again as readily as any other: it picks at random among a
/// few thousand, so with enough else binding ports the service finds its own
/// taken. What listens there then also passes for the service to a readiness
/// probe.
///
/// So the socket the port was picked with is kept, bound but not listening:
/// the port is nobody else's, and nothing can connect to it. It is let go
/// ([`release`](Self::release)) when the process is about to start, which
/// leaves the port free only for as long as the process takes to bind it.
#[derive(Debug)]
pub struct ReservedPort {
    addr: SocketAddr,
    socket: Mutex<Option<TcpSocket>>,
}

impl ReservedPort {
    /// Reserves a port of the OS's choosing on localhost. Nothing else can
    /// bind it while it is kept.
    ///
    /// Unit tests and the smoke harness (which runs a packaged CLI) use
    /// [`below_ephemeral`](Self::below_ephemeral) to avoid competing with
    /// other fixtures for ephemeral ports during the handoff.
    pub fn any() -> std::io::Result<Self> {
        if cfg!(test) || std::env::var("ENCORE_TEST_RESERVED_PORTS").as_deref() == Ok("1") {
            Self::below_ephemeral()
        } else {
            Self::from_os()
        }
    }

    /// What [`any`](Self::any) reserves outside tests.
    fn from_os() -> std::io::Result<Self> {
        Self::bind(SocketAddr::from(([127, 0, 0, 1], 0)), false)
    }

    /// A port from 20000-32000, below the range the OS hands out for port 0
    /// (from 32768 on Linux, 49152 on macOS and Windows): what tests reserve.
    ///
    /// Tests run side by side, as processes, each asking the OS for ports to
    /// listen and connect from. One of those could be handed a port from the
    /// OS's range in the moment it is free, released for a test's process
    /// that has yet to bind it: that process cannot, and what took the port
    /// may pass for it to a readiness probe. Nothing is handed these. Each
    /// process steps through the range from a start of its own, so two test
    /// processes rarely come to the same one.
    fn below_ephemeral() -> std::io::Result<Self> {
        use std::sync::atomic::{AtomicU32, Ordering};
        const LOW: u32 = 20_000;
        const PORTS: u32 = 12_000;
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let start = std::process::id().wrapping_mul(2_654_435_761);
        for _ in 0..PORTS {
            let port = LOW + start.wrapping_add(NEXT.fetch_add(1, Ordering::Relaxed)) % PORTS;
            let addr = SocketAddr::from(([127, 0, 0, 1], port as u16));
            if let Ok(reserved) = Self::bind(addr, false) {
                return Ok(reserved);
            }
        }
        Self::from_os()
    }

    /// Reserves `addr`, failing if something else listens there: for a
    /// process that comes back where it was.
    ///
    /// Bound as a listener binds, with `SO_REUSEADDR`: the port of a process
    /// that just went down is otherwise refused for as long as its last
    /// connections take to close. On Linux that lets another socket bound
    /// the same way take the port by its number while it is kept here, which
    /// a port fresh from the OS ([`any`](Self::any)) is kept from; either is
    /// kept from what asks the OS for a port.
    pub fn at(addr: SocketAddr) -> std::io::Result<Self> {
        Self::bind(addr, true)
    }

    fn bind(addr: SocketAddr, reuse: bool) -> std::io::Result<Self> {
        let socket = match addr {
            SocketAddr::V4(_) => TcpSocket::new_v4()?,
            SocketAddr::V6(_) => TcpSocket::new_v6()?,
        };
        // Not on Windows, where it lets two sockets listen on one port.
        if reuse && cfg!(unix) {
            socket.set_reuseaddr(true)?;
        }
        socket.bind(addr)?;
        Ok(Self {
            addr: socket.local_addr()?,
            socket: Mutex::new(Some(socket)),
        })
    }

    /// The address reserved.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Lets go of the port, for the process to bind. Does nothing the second
    /// time.
    pub fn release(&self) {
        self.socket.lock().expect("reserved port poisoned").take();
    }
}

/// Polls `addr` until a TCP connection succeeds (the service is accepting
/// connections) or `timeout` elapses; a `None` timeout waits indefinitely.
/// Returns whether the service became ready.
pub async fn wait_until_ready(addr: SocketAddr, timeout: Option<Duration>) -> bool {
    let poll = async {
        loop {
            if TcpStream::connect(addr).await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    match timeout {
        Some(timeout) => tokio::time::timeout(timeout, poll).await.is_ok(),
        None => {
            poll.await;
            true
        }
    }
}

/// Binds with `bind` once the address is let go: retried, for a few seconds,
/// while it is in use.
///
/// A socket closed here may live on a moment in a process another thread is
/// spawning: the child starts with a copy of every descriptor the test
/// process has, and closes them only as it executes its program. Until then
/// the port is still bound, by the child, and a test that binds it again at
/// once can find it taken.
#[cfg(test)]
pub(crate) fn bind_once_let_go<T>(
    mut bind: impl FnMut() -> std::io::Result<T>,
) -> std::io::Result<T> {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match bind() {
            Err(err)
                if err.kind() == std::io::ErrorKind::AddrInUse
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            bound => return bound,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_reserved_port_is_kept_from_others_until_it_is_released() {
        let port = ReservedPort::any().unwrap();
        let addr = port.addr();
        assert_ne!(addr.port(), 0);
        // Nobody else can listen there.
        assert!(std::net::TcpListener::bind(addr).is_err());

        port.release();
        port.release();
        let listener = bind_once_let_go(|| std::net::TcpListener::bind(addr)).unwrap();
        // Nor reserve what something listens on.
        assert!(ReservedPort::at(addr).is_err());
        drop(listener);
        let again = bind_once_let_go(|| ReservedPort::at(addr)).unwrap();
        assert_eq!(again.addr(), addr);
    }

    // Linux refuses a connection to a socket that does not listen; macOS
    // leaves it unanswered.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn nothing_connects_to_a_reserved_port() {
        let port = ReservedPort::from_os().unwrap();
        let err = TcpStream::connect(port.addr()).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::ConnectionRefused);
    }

    // Linux picks a port for `:0` at random, so often enough to come to
    // every port that is free.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_os_hands_a_reserved_port_to_nobody_else() {
        let port = ReservedPort::from_os().unwrap();
        for _ in 0..50_000 {
            let other = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            assert_ne!(other.local_addr().unwrap().port(), port.addr().port());
        }
    }

    /// Tests reserve no port the OS hands out for port 0, and still none
    /// another holds.
    #[test]
    fn a_test_reserves_a_port_the_os_hands_to_nobody() {
        let ports: Vec<_> = (0..3).map(|_| ReservedPort::any().unwrap()).collect();
        for port in &ports {
            assert!((20_000..32_000).contains(&port.addr().port()), "{port:?}");
            assert!(std::net::TcpListener::bind(port.addr()).is_err());
        }
        assert_ne!(ports[0].addr(), ports[1].addr());
        assert_ne!(ports[1].addr(), ports[2].addr());
    }
}
