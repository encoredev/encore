//! A gateway program behind the supervisor's front (build ADR 0007): it takes
//! its gateway's public requests on a unix socket the front connects to, and
//! from the front only.
//!
//! The front tells the program what it alone saw, the client's address, in
//! [`CLIENT_IP_HEADER`](crate::CLIENT_IP_HEADER). The program trusts it only
//! from a peer that is its supervisor (ADR 0002), as the signing service
//! trusts only the programs it started: by the process id the kernel names
//! for the connection's peer, not by anything the peer sends. Every process
//! in a container usually runs as one user, so the socket's permissions keep
//! none of them out.
//!
//! Pingora names a connection's peer by address, which a unix socket's peer
//! has none of, and shows a request no more of its connection, over HTTP/2
//! not even the socket. So the program accepts connections itself: each
//! whose peer is an ancestor of the program — its supervisor, or a launcher
//! between them — is handed to pingora to serve, and any other is closed
//! unread, and logged. A request on a connection served is from the front.

#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(windows)]
use std::os::windows::io::AsRawSocket;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use encore_os::ipc::{UnixListener, UnixStream};
use pingora::apps::ServerApp;
use pingora::protocols::{GetSocketDigest, SocketDigest};
use pingora::proxy::ProxyHttp;
use tokio::sync::watch;

use crate::GatewayError;

/// A program's socket behind the front, bound, and who may connect to it.
pub(crate) struct FrontSocket {
    listener: UnixListener,
    path: PathBuf,
    front: Front,
}

/// Who the front is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Front {
    /// An ancestor of this process: the supervisor that started it.
    Ancestor,
    /// The process with this id: a test's own, which is no ancestor of
    /// itself.
    #[cfg(test)]
    Process(u32),
}

impl Front {
    /// Whether the process `pid` is the front.
    fn is(self, pid: u32) -> bool {
        match self {
            Front::Ancestor => encore_call_signing::ancestry(std::process::id())
                .skip(1)
                .any(|ancestor| ancestor == pid),
            #[cfg(test)]
            Front::Process(front) => pid == front,
        }
    }

    /// Why the peer of `stream` is not the front, if it is not.
    fn check(self, stream: &UnixStream) -> Result<(), String> {
        let pid = stream
            .peer_pid()
            .map_err(|err| format!("its peer process cannot be named: {err}"))?
            .ok_or("the kernel does not name its peer process")?;
        if self.is(pid) {
            Ok(())
        } else {
            Err(format!(
                "its peer, process {pid}, is not the supervisor that started this program"
            ))
        }
    }
}

impl FrontSocket {
    /// Listens at `path`, replacing a socket an earlier run of the program
    /// left there, and refusing to replace anything else, as the core binds
    /// a push socket. Only this user may connect to it.
    pub(crate) fn bind(path: &Path, front: Front) -> std::io::Result<FrontSocket> {
        // Windows parent PIDs cannot prove that the supervisor created us.
        // Container fronts require that authentication; local runs use TCP.
        #[cfg(windows)]
        if front == Front::Ancestor {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "authenticating a container front by ancestry requires Unix",
            ));
        }
        let listener = UnixListener::bind_private(path)?;
        Ok(FrontSocket {
            listener,
            path: path.to_path_buf(),
            front,
        })
    }

    /// Serves `app` on the connections the front opens until `shutdown` is
    /// set to `true`, speaking HTTP/1.1 and cleartext HTTP/2 as the TCP
    /// listeners do. Then it stops taking connections, removes the socket,
    /// and tells the connections it served to close once their requests are
    /// answered.
    pub(crate) async fn serve<SV>(
        self,
        app: SV,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<(), GatewayError>
    where
        SV: ProxyHttp + Send + Sync + 'static,
        <SV as ProxyHttp>::CTX: Send + Sync,
    {
        let conf = crate::server_conf()?;
        let mut proxy = pingora::proxy::http_proxy(&conf, app);
        proxy.server_options = Some(crate::server_options());
        let proxy = Arc::new(proxy);

        loop {
            let accepted = tokio::select! {
                accepted = self.listener.accept() => accepted,
                changed = shutdown.changed() => match changed {
                    Ok(()) if !*shutdown.borrow() => continue,
                    _ => break,
                },
            };
            let stream = match accepted {
                Ok(stream) => stream,
                Err(err) => {
                    tracing::error!("accepting a connection from the front: {err}");
                    // Out of file descriptors, accept fails at once until
                    // some are released.
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    continue;
                }
            };
            if let Err(why) = self.front.check(&stream) {
                tracing::warn!(
                    socket = %self.path.display(),
                    "refused a connection to the gateway's socket: {why}"
                );
                continue;
            }
            let proxy = Arc::clone(&proxy);
            let shutdown = shutdown.clone();
            tokio::spawn(async move {
                let mut stream = pingora_stream(stream);
                while let Some(reused) = proxy.process_new(stream, &shutdown).await {
                    stream = reused;
                }
            });
        }

        drop(self.listener);
        let _ = std::fs::remove_file(&self.path);
        proxy.cleanup().await;
        Ok(())
    }
}

/// `stream` as pingora serves a connection it accepted on a unix socket
/// itself, with its socket digest. Without the read and write buffers
/// pingora gives the streams it accepts, which it lets no one else size:
/// pingora reads requests into buffers of its own, and the front is on the
/// same host.
fn pingora_stream(stream: UnixStream) -> pingora::protocols::Stream {
    let mut stream = pingora::protocols::l4::stream::Stream::from(stream.into_inner());
    #[cfg(unix)]
    let digest = SocketDigest::from_raw_fd(stream.as_raw_fd());
    #[cfg(windows)]
    let digest = SocketDigest::from_raw_socket(stream.as_raw_socket());
    stream.set_socket_digest(digest);
    Box::new(stream)
}
