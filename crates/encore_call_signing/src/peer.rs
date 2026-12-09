//! Who is at the other end of a connection to the server.
//!
//! Every process in a container usually runs as one user, so the socket
//! file's permissions keep no process of the container out. What tells a
//! gateway program from any other is its process id, which the kernel names
//! for the socket's peer: `SO_PEERCRED` on Linux, `LOCAL_PEEREPID` on macOS
//! and `SIO_AF_UNIX_GETPEERPID` on Windows, through `encore_os`. The id is
//! of the process that connected, as it was when it connected.
//!
//! A gateway program may run its work in a child, as a language's launcher
//! does, so a descendant of a registered process is accepted as it: the
//! peer's ancestry is walked to the first registered process.
//!
//! - **Linux**: through `/proc/<pid>/stat`, whose fourth field is the parent.
//! - **macOS**: through `proc_pidinfo`'s `PROC_PIDTBSDINFO`, whose
//!   `pbi_ppid` is the parent.
//! - **Windows and elsewhere**: only the registered process itself is
//!   accepted. Windows parent PIDs can be chosen by the creator and must
//!   not be used to authorize descendants.
//!
//! On Unix, a process whose parent exits is adopted by another, so a
//! descendant outliving its gateway program is no longer its descendant.
//! Registration is checked on every call on all platforms.

use std::io;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};

use encore_os::ipc::UnixStream;
use encore_os::process::ancestry;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tonic::transport::server::Connected;

use crate::server::{Client, Clients};

/// The peer of one connection.
#[derive(Debug)]
pub(crate) struct Peer {
    /// Its process id, as the kernel named it when it connected. `None` where
    /// the platform names none.
    pid: Option<u32>,
    /// The registered process it is, or descends from, with that process's
    /// registration, once found. Not looked for again; still checked to be
    /// registered, as it was, on every call.
    registered: OnceLock<(u32, Arc<Client>)>,
}

impl Peer {
    fn of(stream: &UnixStream) -> Peer {
        let pid = stream.peer_pid().ok().flatten();
        Peer {
            pid,
            registered: OnceLock::new(),
        }
    }

    /// The gateway program this peer is, or descends from, among `clients`;
    /// or why it is none.
    ///
    /// A peer not found is looked for again on its next call: a program may
    /// connect before the supervisor has registered it.
    pub(crate) fn client(&self, clients: &Clients) -> Result<Arc<Client>, String> {
        let Some(pid) = self.pid else {
            return Err("the kernel does not name this connection's peer process".to_string());
        };
        if let Some((registered, client)) = self.registered.get() {
            return match clients.get(*registered) {
                Some(current) if Arc::ptr_eq(&current, client) => Ok(current),
                _ => Err(format!(
                    "process {pid} was started by gateway program {registered}, which has \
                     since stopped"
                )),
            };
        }
        let found = ancestry(pid).find_map(|p| clients.get(p).map(|client| (p, client)));
        let Some((registered, client)) = found else {
            return Err(format!(
                "process {pid} is not a gateway program this supervisor started, nor a \
                 descendant of one"
            ));
        };
        let _ = self.registered.set((registered, Arc::clone(&client)));
        Ok(client)
    }
}

/// An accepted connection, with its peer, which the server finds in each
/// call's extensions.
pub(crate) struct PeerStream {
    io: UnixStream,
    peer: Arc<Peer>,
}

impl PeerStream {
    pub(crate) fn new(io: UnixStream) -> PeerStream {
        let peer = Arc::new(Peer::of(&io));
        PeerStream { io, peer }
    }
}

impl Connected for PeerStream {
    type ConnectInfo = Arc<Peer>;

    fn connect_info(&self) -> Arc<Peer> {
        Arc::clone(&self.peer)
    }
}

impl AsyncRead for PeerStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_read(cx, buf)
    }
}

impl AsyncWrite for PeerStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().io).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().io).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().io).poll_shutdown(cx)
    }
}
