//! Async, path-addressed local sockets on Unix and Windows.
//!
//! Windows uses AF_UNIX sockets with Tokio's TCP wrapper for readiness and I/O.
//! This relies on Tokio/Mio's current Windows socket implementation; see the
//! Windows backend for details. RPC protocols belong to the caller.

use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

#[cfg(unix)]
#[path = "unix.rs"]
mod imp;

#[cfg(windows)]
#[path = "windows.rs"]
mod imp;

/// Filesystem identity used to detect replacement of a local socket path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SocketIdentity(imp::SocketIdentity);

impl SocketIdentity {
    /// Reads the current identity. Returns `NotFound` when the path is missing.
    /// This performs synchronous filesystem I/O and does not retain a handle.
    pub fn read(path: impl AsRef<Path>) -> io::Result<Self> {
        imp::SocketIdentity::read(path.as_ref()).map(Self)
    }
}

/// An async Unix-domain socket stream, including on Windows with AF_UNIX support.
#[derive(Debug)]
pub struct UnixStream {
    inner: imp::Stream,
}

impl UnixStream {
    /// The process at the other end, as reported by the kernel. Errors and
    /// unavailable credentials must not be treated as an authenticated peer.
    pub fn peer_pid(&self) -> io::Result<Option<u32>> {
        imp::peer_pid(&self.inner)
    }

    /// Transfers the underlying Tokio socket to a transport adapter.
    /// On Windows this is an AF_UNIX socket carried by a TCP wrapper; do not
    /// use TCP-specific options or assume that it has IP addresses.
    pub fn into_inner(self) -> imp::Stream {
        self.inner
    }

    /// Connects to a local socket. On Windows the blocking connect runs on
    /// Tokio's blocking pool; cancelling the future does not interrupt that call.
    ///
    /// A socket [`socket_path`] moved has to be served by the user: its
    /// directory may be removed, and made again by someone else, after the
    /// path was found.
    pub async fn connect(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref();
        let inner = imp::connect(path).await?;
        if moved_dir(path).is_some() {
            imp::check_peer_is_owner(&inner, path)?;
        }
        Ok(Self { inner })
    }
}

impl AsyncRead for UnixStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for UnixStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write_vectored(cx, bufs)
    }
}

/// Creates `dir`, with its parents, for a socket only its owner may reach,
/// and makes it the owner's alone: mode 0700 on Unix, refusing a directory
/// another user owns, and an owner-only protected DACL on Windows. One that
/// exists already is made so too.
///
/// Call it on a socket's directory before [`UnixListener::bind_private`]:
/// that restricts the socket only once it is bound, and until then another
/// user who can reach the path could connect.
pub fn create_private_dir(dir: impl AsRef<Path>) -> io::Result<()> {
    imp::create_private_dir(dir.as_ref())
}

/// What the name of a directory [`socket_path`] moves a socket to starts with.
const MOVED_SOCKET_DIR_PREFIX: &str = "encore-sock-";

/// Where to bind, or connect to, a socket meant to be at `path`: `path`
/// itself, unless it is too long to be a socket's address.
///
/// A socket's address holds a path of at most 103 bytes on macOS, and 107 on
/// Linux and Windows, which a deep `ENCORE_HOME`, as tests make, exceeds.
/// Such a path is replaced by one of the same file name in a directory of its
/// own, named for `path`, under `/tmp` (the temporary directory on Windows),
/// so that a listener and its clients find the same socket from `path`
/// alone. `/tmp` and not `TMPDIR`, which the two need not agree on.
///
/// That directory is made, if it isn't there, and has to be the caller's
/// own, and on Unix a directory rather than a symlink to one: `/tmp` is
/// everyone's, and a client must not reach a socket another user put there.
/// It is left so only the caller can enter it. [`remove_socket`] removes it
/// again with the socket.
pub fn socket_path(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    let path = path.as_ref();
    if path.as_os_str().len() <= imp::MAX_SOCKET_PATH {
        return Ok(path.to_path_buf());
    }
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} names no socket", path.display()),
        )
    })?;
    let dir = imp::moved_socket_root().join(format!(
        "{MOVED_SOCKET_DIR_PREFIX}{:016x}",
        fnv1a(path.as_os_str().as_encoded_bytes())
    ));
    imp::create_moved_socket_dir(&dir)?;
    Ok(dir.join(name))
}

/// The directory [`socket_path`] moved `socket` to, if it moved it.
fn moved_dir(socket: &Path) -> Option<&Path> {
    let dir = socket.parent()?;
    let named = dir
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(MOVED_SOCKET_DIR_PREFIX));
    (named && dir.parent() == Some(imp::moved_socket_root().as_path())).then_some(dir)
}

/// Removes the socket a listener bound at `path`, and the directory
/// [`socket_path`] moved it to, if it is empty then: a listener taking over
/// may have bound its own socket there, which keeps the directory.
pub fn remove_socket(path: impl AsRef<Path>) -> io::Result<()> {
    let path = path.as_ref();
    std::fs::remove_file(path)?;
    if let Some(dir) = moved_dir(path) {
        // Not removed when something is in it, and a client or listener that
        // finds it gone makes it again.
        let _ = std::fs::remove_dir(dir);
    }
    Ok(())
}

/// The 64-bit FNV-1a hash of `bytes`: one that every build of every program
/// computes alike, as the CLI, the daemon and the apps' SDK, which may be
/// built by other compilers, have to agree on [`socket_path`]'s directory.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// A local socket listener. Binding does not remove an existing path, and
/// dropping the listener does not unlink it; the caller owns path cleanup.
#[derive(Debug)]
pub struct UnixListener {
    inner: imp::Listener,
}

impl UnixListener {
    /// Replaces an existing socket (never an ordinary file or symlink), binds,
    /// and restricts access to its owner: mode 0600 on Unix, an owner-only
    /// protected DACL on Windows. Callers must also secure the parent directory.
    ///
    /// A socket [`socket_path`] moved is bound only in the directory found
    /// to be the user's: a listener stopping may remove it, and another user
    /// make one at its path, as this one binds. Then it is made again, and
    /// the socket bound anew, before anything has been accepted.
    pub fn bind_private(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref();
        let Some(dir) = moved_dir(path) else {
            return Self::bind_private_in(path, None);
        };
        let mut attempts = 0;
        loop {
            let held = imp::create_moved_socket_dir(dir)?;
            match Self::bind_private_in(path, Some((dir, &held))) {
                Err(err) if err.kind() == io::ErrorKind::NotFound && attempts < 3 => {
                    attempts += 1;
                }
                result => return result,
            }
        }
    }

    /// [`Self::bind_private`] at `path`, in `moved`'s directory, if given,
    /// as long as it is still the one held.
    fn bind_private_in(path: &Path, moved: Option<(&Path, &imp::MovedDir)>) -> io::Result<Self> {
        match imp::is_socket(path) {
            Ok(true) => std::fs::remove_file(path)?,
            Ok(false) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("{} exists and is not a socket", path.display()),
                ));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        let listener = Self::bind(path)?;
        if let Some((dir, held)) = moved
            && !imp::is_same_dir(dir, held)?
        {
            // Not removed: it isn't in the user's directory.
            drop(listener);
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("{} was removed as the socket was bound", dir.display()),
            ));
        }
        if let Err(err) = imp::restrict_to_owner(path) {
            drop(listener);
            let _ = std::fs::remove_file(path);
            return Err(err);
        }
        Ok(listener)
    }

    /// Binds a socket inside a Tokio runtime with I/O enabled.
    pub fn bind(path: impl AsRef<Path>) -> io::Result<Self> {
        Ok(Self {
            inner: imp::bind(path.as_ref())?,
        })
    }

    /// Accepts a connection. This operation is cancellation safe.
    pub async fn accept(&self) -> io::Result<UnixStream> {
        std::future::poll_fn(|cx| self.poll_accept(cx)).await
    }

    /// Polls for a connection. Only the latest caller's waker is retained.
    pub fn poll_accept(&self, cx: &mut Context<'_>) -> Poll<io::Result<UnixStream>> {
        imp::poll_accept(&self.inner, cx).map_ok(|inner| UnixStream { inner })
    }
}

#[cfg(test)]
mod tests;
