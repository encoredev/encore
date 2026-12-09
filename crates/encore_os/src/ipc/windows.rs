//! Windows AF_UNIX sockets registered through Tokio's TCP stream wrapper.
//!
//! The wrapper transfers socket ownership without changing its address family.
//! This relies on Mio's AFD-based readiness polling and the generic socket I/O
//! used by Tokio's TcpStream, rather than a promised AF_UNIX API. Keep TCP-only
//! operations and IP address queries out of this backend, and exercise the IPC
//! tests on Windows when upgrading Tokio/Mio.

use std::fs::OpenOptions;
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::task::{Context, Poll, ready};

use socket2::{Domain, SockAddr, SockRef, Socket, Type};
use tokio::io::Interest;
pub(super) use tokio::net::TcpStream as Stream;
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    GetFileInformationByHandle,
};

// Register the listening socket for readiness only. TcpListener::accept would
// try to interpret the AF_UNIX peer address as an IP address.
pub(super) type Listener = Stream;

fn register(socket: Socket) -> io::Result<Stream> {
    socket.set_nonblocking(true)?;
    // Socket's conversion transfers ownership to std, then Tokio owns it.
    Stream::from_std(socket.into())
}

pub(super) async fn connect(path: &Path) -> io::Result<Stream> {
    let addr = SockAddr::unix(path)?;
    let socket = tokio::task::spawn_blocking(move || {
        let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
        socket.connect(&addr)?;
        Ok::<_, io::Error>(socket)
    })
    .await
    .map_err(io::Error::other)??;
    register(socket)
}

pub(super) fn bind(path: &Path) -> io::Result<Listener> {
    let addr = SockAddr::unix(path)?;
    let socket = Socket::new(Domain::UNIX, Type::STREAM, None)?;
    socket.bind(&addr)?;
    socket.listen(128)?;
    register(socket)
}

pub(super) fn poll_accept(listener: &Listener, cx: &mut Context<'_>) -> Poll<io::Result<Stream>> {
    loop {
        ready!(listener.poll_read_ready(cx))?;
        // try_io clears readiness and rearms Mio's Windows polling on
        // WouldBlock. Calling accept outside it can lose future wakeups.
        match listener.try_io(Interest::READABLE, || SockRef::from(listener).accept()) {
            Ok((socket, _)) => return Poll::Ready(register(socket)),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
            Err(err) => return Poll::Ready(Err(err)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SocketIdentity {
    volume_serial: u32,
    file_index_high: u32,
    file_index_low: u32,
}

impl SocketIdentity {
    pub(super) fn read(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)?;
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: file owns a valid handle and info is writable storage of the
        // required type. Both remain alive for the duration of the call.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            volume_serial: info.dwVolumeSerialNumber,
            file_index_high: info.nFileIndexHigh,
            file_index_low: info.nFileIndexLow,
        })
    }
}

pub(super) fn peer_pid(stream: &Stream) -> io::Result<Option<u32>> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{
        SIO_AF_UNIX_GETPEERPID, SOCKET_ERROR, WSAGetLastError, WSAIoctl,
    };
    // No process has id 0, so a pid still 0 after the call is one the call
    // did not write.
    let mut pid = 0u32;
    // WSAIoctl asks for the count without overlapped I/O; it is not trusted:
    // afunix.sys writes the pid and reports 0 bytes returned
    // (https://github.com/microsoft/WSL/issues/4676).
    let mut returned = 0u32;
    // SAFETY: the socket is live, and output points to a ULONG and its length.
    let result = unsafe {
        WSAIoctl(
            stream.as_raw_socket() as _,
            SIO_AF_UNIX_GETPEERPID,
            std::ptr::null(),
            0,
            (&mut pid as *mut u32).cast(),
            std::mem::size_of_val(&pid) as u32,
            &mut returned,
            std::ptr::null_mut(),
            None,
        )
    };
    if result == SOCKET_ERROR {
        return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
    }
    if pid == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "socket peer has no process id",
        ));
    }
    Ok(Some(pid))
}

pub(super) fn is_socket(path: &Path) -> io::Result<bool> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FindClose, FindFirstFileW, WIN32_FIND_DATAW,
    };
    use windows_sys::Win32::System::SystemServices::IO_REPARSE_TAG_AF_UNIX;
    let path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut data = WIN32_FIND_DATAW::default();
    // SAFETY: path is terminated and data is valid writable storage.
    let handle = unsafe { FindFirstFileW(path.as_ptr(), &mut data) };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: this closes the search handle returned above exactly once.
    unsafe { FindClose(handle) };
    Ok(data.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        && data.dwReserved0 == IO_REPARSE_TAG_AF_UNIX)
}

/// The longest path an AF_UNIX socket's address holds: `sun_path`'s 108
/// bytes, less its terminating NUL.
pub(super) const MAX_SOCKET_PATH: usize = 107;

/// Where [`super::socket_path`] moves a socket whose path is too long: the
/// user's temporary directory, as Windows has no `/tmp`.
pub(super) fn moved_socket_root() -> std::path::PathBuf {
    std::env::temp_dir()
}

/// A moved socket's directory. Nothing is held: it is in the user's own
/// temporary directory, which no one else can put another in.
pub(super) struct MovedDir;

/// Makes `dir`, for a moved socket, the user's alone.
pub(super) fn create_moved_socket_dir(dir: &Path) -> io::Result<MovedDir> {
    create_private_dir(dir)?;
    Ok(MovedDir)
}

/// Whether `dir` is still the one [`create_moved_socket_dir`] made: always,
/// as no other user can replace a directory in the user's temporary one.
pub(super) fn is_same_dir(dir: &Path, _: &MovedDir) -> io::Result<bool> {
    Ok(dir.is_dir())
}

/// Nothing to check: a moved socket is in the user's own temporary
/// directory, where no other user can serve one.
pub(super) fn check_peer_is_owner(_: &Stream, _: &Path) -> io::Result<()> {
    Ok(())
}

pub(super) fn create_private_dir(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    restrict_to_owner(dir)
}

pub(super) fn restrict_to_owner(path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{
        DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, SetFileSecurityW,
    };
    // OW is OWNER RIGHTS: only the file's owner gets access. P disables
    // inherited ACEs, so a permissive parent cannot grant another user access.
    let sddl: Vec<u16> = "D:P(A;;GA;;;OW)".encode_utf16().chain(Some(0)).collect();
    let path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut descriptor = std::ptr::null_mut();
    // SAFETY: SDDL is terminated, and descriptor receives the allocated result.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: path is terminated and descriptor is valid until LocalFree below.
    let result = unsafe {
        SetFileSecurityW(
            path.as_ptr(),
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            descriptor,
        )
    };
    let error = (result == 0).then(io::Error::last_os_error);
    // SAFETY: the conversion allocates using LocalAlloc; free exactly once.
    unsafe { LocalFree(descriptor) };
    error.map_or(Ok(()), Err)
}
