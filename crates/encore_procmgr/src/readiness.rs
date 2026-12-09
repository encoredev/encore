//! Probing a started unit until it serves.
//!
//! The manager runs [`wait_until_ready`] in a task of its own for every start of
//! a unit with a [`Readiness`], and hears back once, with whether the unit
//! passed. The actor never waits on a probe itself, for the same reason it never
//! sleeps through a restart delay.

use std::net::SocketAddr;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::task::JoinSet;

use crate::unit::{Probe, Readiness};

/// The longest one attempt may take, so a peer that accepts a connection but
/// never answers cannot stall the attempts after it.
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(1);

/// The longest the check for something already serving where a unit is to
/// may take. The manager waits on it, and a connection on this machine is
/// accepted or refused at once.
const SERVING_TIMEOUT: Duration = Duration::from_millis(250);

/// How much of an HTTP response is read looking for its status line.
const STATUS_LINE_LIMIT: usize = 1024;

/// Attempt the probe every `interval` until it passes or `timeout`, if there
/// is one, elapses, and say whether it passed.
pub async fn wait_until_ready(readiness: &Readiness) -> bool {
    // Nothing to attempt: the process passes by not exiting first, and one
    // that does ends this probe with it.
    if let Probe::Alive(duration) = readiness.probe {
        return match readiness.timeout {
            Some(timeout) if timeout <= duration => false,
            _ => {
                tokio::time::sleep(duration).await;
                true
            }
        };
    }
    let attempts = async {
        while !attempt(&readiness.probe).await {
            tokio::time::sleep(readiness.interval).await;
        }
    };
    match readiness.timeout {
        Some(timeout) => tokio::time::timeout(timeout, attempts).await.is_ok(),
        None => {
            attempts.await;
            true
        }
    }
}

/// Attempt the probe once.
pub async fn attempt(probe: &Probe) -> bool {
    let attempt = async {
        match probe {
            Probe::Tcp(addr) => TcpStream::connect(addr).await.is_ok(),
            Probe::TcpAny(addrs) => connect_any(addrs).await,
            Probe::Http { addr, path } => http_status(*addr, path)
                .await
                .is_ok_and(|status| status.is_some_and(|s| (200..400).contains(&s))),
            Probe::Unix(path) => connect_unix(path).await,
            // Only the probe as a whole can tell; see `wait_until_ready`.
            Probe::Alive(_) => false,
        }
    };
    tokio::time::timeout(ATTEMPT_TIMEOUT, attempt)
        .await
        .unwrap_or(false)
}

/// Whether something already takes connections where `probe` connects. An
/// HTTP probe's server is not asked anything: whatever accepts is serving
/// there. Nothing serves where an alive probe connects, since it connects
/// nowhere.
pub async fn serving(probe: &Probe) -> bool {
    let connect = async {
        match probe {
            Probe::Tcp(addr) | Probe::Http { addr, .. } => TcpStream::connect(addr).await.is_ok(),
            Probe::TcpAny(addrs) => connect_any(addrs).await,
            Probe::Unix(path) => connect_unix(path).await,
            Probe::Alive(_) => false,
        }
    };
    tokio::time::timeout(SERVING_TIMEOUT, connect)
        .await
        .unwrap_or(false)
}

/// Whether a TCP connection to any of `addrs` succeeds. The connections are
/// attempted at once, so one address that hangs cannot use up the attempt's
/// time before the others are tried.
async fn connect_any(addrs: &[SocketAddr]) -> bool {
    let mut connects: JoinSet<bool> = addrs
        .iter()
        .map(|&addr| async move { TcpStream::connect(addr).await.is_ok() })
        .collect();
    while let Some(connected) = connects.join_next().await {
        if connected.unwrap_or(false) {
            return true;
        }
    }
    false
}

/// Whether a connection to the unix socket at `path` succeeds.
#[cfg(unix)]
async fn connect_unix(path: &std::path::Path) -> bool {
    tokio::net::UnixStream::connect(path).await.is_ok()
}

#[cfg(not(unix))]
async fn connect_unix(_path: &std::path::Path) -> bool {
    false
}

/// `GET` `path` from `addr`, and return the response's status code, if the
/// response has one.
async fn http_status(addr: SocketAddr, path: &str) -> std::io::Result<Option<u16>> {
    let mut stream = TcpStream::connect(addr).await?;
    let request = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await?;

    let mut response = Vec::new();
    let mut chunk = [0u8; 256];
    while !response.contains(&b'\n') && response.len() < STATUS_LINE_LIMIT {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        response.extend_from_slice(&chunk[..n]);
    }
    Ok(parse_status(&response))
}

/// The status code in a response's status line, `HTTP/1.1 200 OK`.
fn parse_status(response: &[u8]) -> Option<u16> {
    let line = response.split(|&b| b == b'\n').next()?;
    let mut parts = std::str::from_utf8(line).ok()?.split_whitespace();
    if !parts.next()?.starts_with("HTTP/") {
        return None;
    }
    parts.next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_status_line_yields_its_code() {
        assert_eq!(
            parse_status(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n"),
            Some(200)
        );
        assert_eq!(
            parse_status(b"HTTP/1.0 503 Service Unavailable\r\n"),
            Some(503)
        );
        // Some servers omit the reason phrase.
        assert_eq!(parse_status(b"HTTP/1.1 204\r\n"), Some(204));
    }

    #[tokio::test]
    async fn a_tcp_any_probe_passes_on_any_of_its_addresses() {
        // A server on IPv6 loopback only, like Vite's default `localhost` on
        // macOS.
        let Ok(listener) = tokio::net::TcpListener::bind("[::1]:0").await else {
            eprintln!("skipping: IPv6 loopback is unavailable");
            return;
        };
        let port = listener.local_addr().unwrap().port();
        let v4 = SocketAddr::from(([127, 0, 0, 1], port));
        let v6 = SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, port));

        assert!(!attempt(&Probe::Tcp(v4)).await, "nothing listens on IPv4");
        assert!(attempt(&Probe::TcpAny(vec![v4, v6])).await);
        assert!(attempt(&Probe::TcpAny(vec![v6, v4])).await);

        drop(listener);
        assert!(!attempt(&Probe::TcpAny(vec![v4, v6])).await);
        assert!(!attempt(&Probe::TcpAny(Vec::new())).await);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_unix_probe_passes_once_the_socket_takes_connections() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("server.sock");
        assert!(!attempt(&Probe::Unix(path.clone())).await, "no socket yet");

        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        assert!(attempt(&Probe::Unix(path.clone())).await);

        drop(listener);
        assert!(!attempt(&Probe::Unix(path)).await, "nothing listens on it");
    }

    #[test]
    fn anything_else_has_no_code() {
        assert_eq!(parse_status(b""), None);
        assert_eq!(parse_status(b"SSH-2.0-OpenSSH_9.6\r\n"), None);
        assert_eq!(parse_status(b"HTTP/1.1 OK\r\n"), None);
    }
}
