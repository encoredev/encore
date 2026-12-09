use super::{SocketIdentity, UnixListener, UnixStream};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

const DEADLINE: Duration = Duration::from_secs(10);

#[tokio::test]
async fn identity_detects_replacement_while_old_listener_is_open() {
    timeout(DEADLINE, async {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ipc.sock");
        assert_eq!(
            SocketIdentity::read(&path).unwrap_err().kind(),
            std::io::ErrorKind::NotFound,
        );

        let old_listener = UnixListener::bind(&path).unwrap();
        let original = SocketIdentity::read(&path).unwrap();
        assert_eq!(SocketIdentity::read(&path).unwrap(), original);

        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            SocketIdentity::read(&path).unwrap_err().kind(),
            std::io::ErrorKind::NotFound,
        );
        let replacement = UnixListener::bind(&path).unwrap();
        let current = SocketIdentity::read(&path).unwrap();
        assert_ne!(current, original);

        drop(old_listener);
        assert_eq!(SocketIdentity::read(&path).unwrap(), current);
        let (client, server) = tokio::join!(UnixStream::connect(&path), replacement.accept());
        client.unwrap();
        server.unwrap();
    })
    .await
    .expect("replacement socket stalled");
}

#[tokio::test]
async fn transfers_large_payload_and_half_closes() {
    timeout(DEADLINE, async {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ipc.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let payload: Vec<u8> = (0..4 * 1024 * 1024).map(|n| (n % 251) as u8).collect();

        let server = async {
            let mut stream = listener.accept().await.unwrap();
            // Make the sender encounter backpressure before we start draining.
            tokio::time::sleep(Duration::from_millis(25)).await;
            let mut received = Vec::new();
            stream.read_to_end(&mut received).await.unwrap();
            assert_eq!(received, payload);
            // The client's write shutdown must leave its read half usable.
            stream.write_all(b"received").await.unwrap();
            stream.shutdown().await.unwrap();
        };
        let client = async {
            let mut stream = UnixStream::connect(&path).await.unwrap();
            stream.write_all(&payload).await.unwrap();
            stream.shutdown().await.unwrap();
            let mut reply = Vec::new();
            stream.read_to_end(&mut reply).await.unwrap();
            assert_eq!(reply, b"received");
        };
        tokio::join!(server, client);
    })
    .await
    .expect("socket I/O stalled");
}

#[tokio::test]
async fn accept_rearms_after_idle_and_cancellation() {
    timeout(DEADLINE, async {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ipc.sock");
        let listener = UnixListener::bind(&path).unwrap();
        for _ in 0..3 {
            // Exercise pending accept after draining the previous connection,
            // then drop that future and verify a new accept can still wake up.
            assert!(
                timeout(Duration::from_millis(20), listener.accept())
                    .await
                    .is_err()
            );
            let server = async {
                let mut stream = listener.accept().await.unwrap();
                let mut buf = [0];
                assert_eq!(stream.read(&mut buf).await.unwrap(), 0);
            };
            let client = async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                drop(UnixStream::connect(&path).await.unwrap());
            };
            tokio::join!(server, client);
        }
    })
    .await
    .expect("listener failed to wake up");
}

#[tokio::test]
async fn missing_socket_and_duplicate_bind_fail_without_removing_files() {
    timeout(DEADLINE, async {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ipc.sock");
        assert!(UnixStream::connect(&path).await.is_err());
        let listener = UnixListener::bind(&path).unwrap();
        assert!(UnixListener::bind(&path).is_err());
        drop(listener);
        std::fs::remove_file(&path).unwrap();

        std::fs::write(&path, b"keep me").unwrap();
        assert!(UnixListener::bind(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"keep me");
    })
    .await
    .expect("connect to missing socket stalled");
}

#[tokio::test]
async fn read_rearms_after_cancelled_read() {
    timeout(DEADLINE, async {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ipc.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let (client, server) = tokio::join!(UnixStream::connect(&path), listener.accept());
        let mut client = client.unwrap();
        let mut server = server.unwrap();
        let mut buf = [0; 1];
        assert!(
            timeout(Duration::from_millis(20), server.read(&mut buf))
                .await
                .is_err()
        );
        let sender = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            client.write_all(b"x").await.unwrap();
        };
        let receiver = async {
            server.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"x");
        };
        tokio::join!(sender, receiver);
        drop(client);
        assert_eq!(server.read(&mut buf).await.unwrap(), 0);
    })
    .await
    .expect("read failed to wake up");
}

#[test]
fn transport_is_send_sync_and_unpin() {
    fn assert_traits<T: Send + Sync + Unpin>() {}
    assert_traits::<UnixStream>();
    assert_traits::<UnixListener>();
    fn assert_io<T: tokio::io::AsyncRead + tokio::io::AsyncWrite>() {}
    assert_io::<UnixStream>();
}

#[tokio::test]
async fn private_listener_replaces_only_sockets_and_reports_the_peer() {
    timeout(DEADLINE, async {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("private.sock");
        drop(UnixListener::bind(&path).unwrap());
        let listener = UnixListener::bind_private(&path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let (client, server) = tokio::join!(UnixStream::connect(&path), listener.accept());
        let client = client.unwrap();
        let server = server.unwrap();
        assert_eq!(server.peer_pid().unwrap(), Some(std::process::id()));
        assert_eq!(client.peer_pid().unwrap(), Some(std::process::id()));
        drop((client, server, listener));
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, b"keep me").unwrap();
        assert_eq!(
            UnixListener::bind_private(&path).unwrap_err().kind(),
            std::io::ErrorKind::AlreadyExists
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"keep me");
    })
    .await
    .expect("private socket stalled");
}

#[cfg(unix)]
#[tokio::test]
async fn private_listener_never_replaces_a_symlink_to_a_socket() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target.sock");
    let link = dir.path().join("link.sock");
    let _listener = UnixListener::bind(&target).unwrap();
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert_eq!(
        UnixListener::bind_private(&link).unwrap_err().kind(),
        std::io::ErrorKind::AlreadyExists
    );
    assert!(
        std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[cfg(unix)]
#[test]
fn a_private_dir_is_the_owners_alone_new_or_not() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    let mode = |dir: &std::path::Path| std::fs::metadata(dir).unwrap().permissions().mode() & 0o777;

    let new = root.path().join("a/b");
    super::create_private_dir(&new).unwrap();
    assert_eq!(mode(&new), 0o700);

    let existing = root.path().join("shared");
    std::fs::create_dir(&existing).unwrap();
    std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o755)).unwrap();
    super::create_private_dir(&existing).unwrap();
    assert_eq!(mode(&existing), 0o700);
}

/// A socket path in `dir` too long to be bound where it is.
fn too_long(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    dir.join("d".repeat(120)).join(name)
}

#[test]
fn a_short_socket_path_stays_where_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("short.sock");
    assert_eq!(super::socket_path(&path).unwrap(), path);
}

#[tokio::test]
async fn a_long_socket_path_moves_to_a_private_dir_of_its_own() {
    timeout(DEADLINE, async {
        let dir = tempfile::tempdir().unwrap();
        let path = too_long(dir.path(), "daemon.sock");
        let moved = super::socket_path(&path).unwrap();
        let moved_dir = moved.parent().unwrap().to_path_buf();
        let _cleanup = RemoveDir(moved_dir.clone());

        assert_eq!(moved.file_name(), path.file_name());
        assert!(moved.as_os_str().len() <= super::imp::MAX_SOCKET_PATH);
        assert_eq!(super::socket_path(&path).unwrap(), moved);
        let other = too_long(dir.path(), "other.sock");
        let other_dir = super::socket_path(&other).unwrap();
        let _other_cleanup = RemoveDir(other_dir.parent().unwrap().to_path_buf());
        assert_ne!(other_dir.parent(), moved.parent());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&moved_dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }

        let listener = UnixListener::bind_private(&moved).unwrap();
        let connect_to = super::socket_path(&path).unwrap();
        let (client, server) = tokio::join!(UnixStream::connect(&connect_to), listener.accept());
        client.unwrap();
        server.unwrap();
    })
    .await
    .expect("moved socket stalled");
}

#[cfg(unix)]
#[test]
fn a_moved_socket_dir_is_never_a_symlink() {
    let dir = tempfile::tempdir().unwrap();
    let path = too_long(dir.path(), "linked.sock");
    let moved_dir = super::socket_path(&path)
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    std::fs::remove_dir(&moved_dir).unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), &moved_dir).unwrap();
    let _cleanup = RemoveDir(moved_dir.clone());
    assert_eq!(
        super::socket_path(&path).unwrap_err().kind(),
        std::io::ErrorKind::AlreadyExists
    );
}

/// Removes a directory [`super::socket_path`] made, or a symlink in its
/// place, when dropped: they are outside the test's temporary directory.
struct RemoveDir(std::path::PathBuf);

impl Drop for RemoveDir {
    fn drop(&mut self) {
        if std::fs::symlink_metadata(&self.0).is_ok_and(|m| m.file_type().is_symlink()) {
            let _ = std::fs::remove_file(&self.0);
        } else {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

#[tokio::test]
async fn removing_a_moved_socket_removes_its_dir_unless_another_is_in_it() {
    timeout(DEADLINE, async {
        let dir = tempfile::tempdir().unwrap();
        let path = too_long(dir.path(), "removed.sock");
        let moved = super::socket_path(&path).unwrap();
        let moved_dir = moved.parent().unwrap().to_path_buf();
        let _cleanup = RemoveDir(moved_dir.clone());

        drop(UnixListener::bind_private(&moved).unwrap());
        super::remove_socket(&moved).unwrap();
        assert!(!moved_dir.exists());

        // A listener taking over has bound its own socket beside the one
        // removed: the directory stays, with that socket in it.
        let moved = super::socket_path(&path).unwrap();
        let successor = moved_dir.join("successor.sock");
        let _first = UnixListener::bind_private(&moved).unwrap();
        let _successor = UnixListener::bind_private(&successor).unwrap();
        super::remove_socket(&moved).unwrap();
        assert!(successor.exists());
    })
    .await
    .expect("removing a moved socket stalled");
}

#[tokio::test]
async fn a_moved_socket_binds_again_after_its_dir_is_removed() {
    timeout(DEADLINE, async {
        let dir = tempfile::tempdir().unwrap();
        let path = too_long(dir.path(), "rebound.sock");
        let moved = super::socket_path(&path).unwrap();
        let moved_dir = moved.parent().unwrap().to_path_buf();
        let _cleanup = RemoveDir(moved_dir.clone());

        // Removed by a daemon stopping after this one found the path.
        std::fs::remove_dir(&moved_dir).unwrap();
        let listener = UnixListener::bind_private(&moved).unwrap();
        let (client, server) = tokio::join!(UnixStream::connect(&moved), listener.accept());
        client.unwrap();
        server.unwrap();
    })
    .await
    .expect("rebinding a moved socket stalled");
}

#[cfg(unix)]
#[test]
fn a_moved_socket_dir_made_again_is_not_the_one_checked() {
    let dir = tempfile::tempdir().unwrap();
    let moved = super::socket_path(too_long(dir.path(), "replaced.sock")).unwrap();
    let moved_dir = moved.parent().unwrap().to_path_buf();
    let _cleanup = RemoveDir(moved_dir.clone());

    let held = super::imp::create_moved_socket_dir(&moved_dir).unwrap();
    assert!(super::imp::is_same_dir(&moved_dir, &held).unwrap());
    std::fs::remove_dir(&moved_dir).unwrap();
    assert!(!super::imp::is_same_dir(&moved_dir, &held).unwrap());
    // Made again at the same path, as another user could: still not it.
    std::fs::create_dir(&moved_dir).unwrap();
    assert!(!super::imp::is_same_dir(&moved_dir, &held).unwrap());
}
