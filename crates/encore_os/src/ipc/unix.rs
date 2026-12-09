use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::task::{Context, Poll};

/// The longest path a socket's address holds: `sun_path`'s size, 108 bytes
/// on Linux and 104 on macOS and the BSDs, less its terminating NUL.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(super) const MAX_SOCKET_PATH: usize = 107;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub(super) const MAX_SOCKET_PATH: usize = 103;

/// Where [`super::socket_path`] moves a socket whose path is too long.
pub(super) fn moved_socket_root() -> PathBuf {
    PathBuf::from("/tmp")
}

/// A moved socket's directory, held open from when [`create_moved_socket_dir`]
/// found it the user's: what [`is_same_dir`] compares its path with later.
pub(super) struct MovedDir(std::fs::File);

/// Makes `dir`, in `/tmp`, for a moved socket, or makes sure the one there
/// is the user's: a directory, not a symlink another user could point
/// elsewhere later, that is the user's own, and that only they can enter.
/// `/tmp`'s sticky bit keeps anyone else from replacing it after that.
///
/// The directory is opened without following a symlink and checked through
/// what was opened, so the one checked is the one returned.
pub(super) fn create_moved_socket_dir(dir: &Path) -> io::Result<MovedDir> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(err) => return Err(err),
    }
    let opened = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir);
    let held = match opened {
        Ok(held) => held,
        Err(err) if matches!(err.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} exists and is not a directory", dir.display()),
            ));
        }
        Err(err) => return Err(err),
    };
    let metadata = held.metadata()?;
    // SAFETY: geteuid has no preconditions and cannot fail.
    let me = unsafe { libc::geteuid() };
    if metadata.uid() != me {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} belongs to another user", dir.display()),
        ));
    }
    if metadata.mode() & 0o777 != 0o700 {
        held.set_permissions(std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(MovedDir(held))
}

/// Whether `dir` is still the directory `held` is. A directory removed from
/// `/tmp` can't come back, and only its owner can put another in its place,
/// so a socket bound at a path in `dir` while this holds is in the directory
/// that was checked, not one another user made after it was removed.
pub(super) fn is_same_dir(dir: &Path, held: &MovedDir) -> io::Result<bool> {
    let held = held.0.metadata()?;
    match std::fs::symlink_metadata(dir) {
        Ok(now) => Ok(now.dev() == held.dev() && now.ino() == held.ino()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

/// Refuses a connection to `path` served by another user: a moved socket's
/// directory may be removed, and made again by someone else, between a
/// client finding it the user's and connecting.
pub(super) fn check_peer_is_owner(stream: &Stream, path: &Path) -> io::Result<()> {
    // SAFETY: geteuid has no preconditions and cannot fail.
    let me = unsafe { libc::geteuid() };
    if stream.peer_cred()?.uid() != me {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} is served by another user", path.display()),
        ));
    }
    Ok(())
}

pub(super) use tokio::net::{UnixListener as Listener, UnixStream as Stream};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SocketIdentity {
    device: u64,
    inode: u64,
}

impl SocketIdentity {
    pub(super) fn read(path: &Path) -> io::Result<Self> {
        let metadata = std::fs::metadata(path)?;
        Ok(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }
}

pub(super) async fn connect(path: &Path) -> io::Result<Stream> {
    Stream::connect(path).await
}

pub(super) fn bind(path: &Path) -> io::Result<Listener> {
    Listener::bind(path)
}

pub(super) fn poll_accept(listener: &Listener, cx: &mut Context<'_>) -> Poll<io::Result<Stream>> {
    listener.poll_accept(cx).map_ok(|(stream, _)| stream)
}

pub(super) fn peer_pid(stream: &Stream) -> io::Result<Option<u32>> {
    Ok(stream
        .peer_cred()?
        .pid()
        .and_then(|pid| u32::try_from(pid).ok()))
}

pub(super) fn is_socket(path: &Path) -> io::Result<bool> {
    use std::os::unix::fs::FileTypeExt;
    Ok(std::fs::symlink_metadata(path)?.file_type().is_socket())
}

pub(super) fn create_private_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    // SAFETY: geteuid has no preconditions and cannot fail.
    let me = unsafe { libc::geteuid() };
    if std::fs::metadata(dir)?.uid() != me {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} belongs to another user", dir.display()),
        ));
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
}

pub(super) fn restrict_to_owner(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}
