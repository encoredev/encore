//! Where the local SQL proxy listens, and the connection strings that reach it.
//!
//! On Unix systems the proxy listens on a Unix socket, in a directory of the
//! process's own that only its user can open: a round trip over one costs a
//! fraction of one over loopback TCP, and the proxy is a round trip on every
//! query a client of its own makes. Postgres drivers reach a socket by its
//! directory, as the `host` of the connection string, and the port, which
//! names the socket file in it: `.s.PGSQL.5432`. On Windows, or should the
//! socket fail to open, the proxy listens on loopback TCP.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;

use crate::postgres::Access;

/// Where the proxy is reached: what its connection strings name.
#[derive(Debug, Clone)]
pub(crate) enum ProxyAddr {
    /// A loopback TCP port.
    Tcp(u16),
    /// The directory of a Unix socket, `.s.PGSQL.5432` in it.
    #[cfg_attr(not(unix), allow(dead_code))]
    Unix(Arc<SocketDir>),
}

#[cfg(test)]
impl ProxyAddr {
    /// A connection to the proxy, as a client makes one.
    pub async fn connect(&self) -> std::io::Result<Box<dyn ProxyStream>> {
        match self {
            ProxyAddr::Tcp(port) => Ok(Box::new(
                tokio::net::TcpStream::connect(("127.0.0.1", *port)).await?,
            )),
            #[cfg(unix)]
            ProxyAddr::Unix(dir) => Ok(Box::new(
                tokio::net::UnixStream::connect(dir.path.join(format!(".s.PGSQL.{SOCKET_PORT}")))
                    .await?,
            )),
            #[cfg(not(unix))]
            ProxyAddr::Unix(_) => unreachable!("no Unix sockets"),
        }
    }
}

/// A client's connection to the proxy, in the tests.
#[cfg(test)]
pub(crate) trait ProxyStream:
    tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send
{
}
#[cfg(test)]
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> ProxyStream for T {}

/// The port naming the socket file.
const SOCKET_PORT: u16 = 5432;

impl ProxyAddr {
    /// The connection string that reaches the proxy as `access` for the
    /// database `db`. A Unix socket's leaves the URL's host empty and names
    /// the directory in the `host` parameter: a driver that does not know the
    /// parameter then fails, rather than reach a server on localhost.
    pub fn conn_string(&self, db: &str, access: Access) -> String {
        let user = super::manager::proxy_user(access);
        match self {
            ProxyAddr::Tcp(port) => {
                format!("postgresql://{user}:password@127.0.0.1:{port}/{db}?sslmode=disable")
            }
            ProxyAddr::Unix(dir) => {
                let host =
                    percent_encoding::utf8_percent_encode(&dir.path.to_string_lossy(), QUERY_VALUE)
                        .to_string();
                format!("postgresql://{user}:password@/{db}?host={host}&sslmode=disable")
            }
        }
    }

    /// SQLx parses the URL before reading its query parameters and rejects
    /// credentials with an empty host. Encode the socket directory as the
    /// host for Rust clients only: Go's net/url rejects escaped slashes there.
    pub fn url(&self, db: &str, access: Access) -> String {
        let ProxyAddr::Unix(dir) = self else {
            return self.conn_string(db, access);
        };
        let user = super::manager::proxy_user(access);
        let path = dir.path.to_string_lossy();
        let host = percent_encoding::utf8_percent_encode(&path, SOCKET_HOST);
        // SQLx otherwise takes the socket's port from PGPORT.
        format!("postgresql://{user}:password@{host}:{SOCKET_PORT}/{db}?sslmode=disable")
    }
}

/// What a query parameter's value escapes: all but the unreserved characters
/// and `/`, which a path is made of.
const QUERY_VALUE: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~')
    .remove(b'/');

const SOCKET_HOST: &percent_encoding::AsciiSet = &QUERY_VALUE.add(b'/');

/// A directory the process made for its socket, removed with it when the
/// manager shuts down, or dropped. A process that exits without either, as one
/// killed does, leaves it for the next to sweep: see [`sweep`].
#[derive(Debug)]
pub(crate) struct SocketDir {
    path: PathBuf,
    /// The directory's lock file, locked while the process lives: the OS
    /// unlocks it as the process ends, however it ends.
    _lock: Option<std::fs::File>,
}

impl SocketDir {
    /// Removes the directory, and the socket with it.
    pub fn remove(&self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

impl Drop for SocketDir {
    fn drop(&mut self) {
        self.remove();
    }
}

/// The proxy's listener, bound so that its connection strings can be made
/// before it serves.
pub(crate) enum ProxyListener {
    Tcp(std::net::TcpListener),
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixListener),
}

impl ProxyListener {
    /// Listens on a Unix socket where there are any, and on loopback TCP
    /// otherwise or should that fail.
    pub fn bind() -> anyhow::Result<(ProxyListener, ProxyAddr)> {
        #[cfg(unix)]
        match bind_unix() {
            Ok((listener, dir)) => {
                return Ok((
                    ProxyListener::Unix(listener),
                    ProxyAddr::Unix(Arc::new(dir)),
                ));
            }
            Err(err) => {
                tracing::debug!("database proxy: no Unix socket, listening on TCP: {err:#}");
            }
        }
        let listener = std::net::TcpListener::bind("127.0.0.1:0")
            .context("unable to bind to postgres port")?;
        let port = listener
            .local_addr()
            .context("unable to get local address")?
            .port();
        Ok((ProxyListener::Tcp(listener), ProxyAddr::Tcp(port)))
    }
}

/// The longest path a socket can have: `sun_path` holds 104 bytes on macOS
/// and the BSDs, 108 on Linux, with the terminating NUL.
#[cfg(unix)]
const MAX_SOCKET_PATH: usize = 103;

/// What the socket directories' names start with.
#[cfg(unix)]
const DIR_PREFIX: &str = "encore-pgproxy-";

/// The lock file in a socket directory.
#[cfg(unix)]
const LOCK_FILE: &str = "lock";

/// A Unix socket in a new directory of the process's own, only its user may
/// enter, in the temporary directory, or `/tmp` where that one's path is too
/// long for a socket. The directories of processes that are gone are removed
/// first.
#[cfg(unix)]
fn bind_unix() -> anyhow::Result<(std::os::unix::net::UnixListener, SocketDir)> {
    use std::os::unix::fs::DirBuilderExt;

    let id = format!("{}-{:08x}", std::process::id(), rand::random::<u32>());
    let name = format!("{DIR_PREFIX}{id}");
    let socket = format!(".s.PGSQL.{SOCKET_PORT}");
    let fits = |base: &std::path::Path| {
        base.join(&name).join(&socket).as_os_str().len() <= MAX_SOCKET_PATH
    };
    let temp = absolute(std::env::temp_dir());
    let base = if fits(&temp) {
        temp
    } else {
        PathBuf::from("/tmp")
    };
    anyhow::ensure!(fits(&base), "no directory short enough for a socket");
    sweep(&base);

    // Made under a name the sweep passes over, and given its own once locked,
    // so that no sweep finds it unlocked.
    let staging = base.join(format!(".{DIR_PREFIX}{id}"));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&staging)
        .with_context(|| format!("create {}", staging.display()))?;
    let staged = SocketDir {
        path: staging,
        _lock: None,
    };
    let lock =
        std::fs::File::create(staged.path.join(LOCK_FILE)).context("create the lock file")?;
    lock.try_lock().context("lock the lock file")?;
    let path = base.join(&name);
    std::fs::rename(&staged.path, &path).context("name the socket directory")?;
    std::mem::forget(staged);
    let dir = SocketDir {
        path,
        _lock: Some(lock),
    };
    let listener = std::os::unix::net::UnixListener::bind(dir.path.join(&socket))
        .with_context(|| format!("listen in {}", dir.path.display()))?;
    Ok((listener, dir))
}

/// `dir` as an absolute path, for one given relative to the working directory
/// (a relative `TMPDIR`): a connection string names the socket's directory,
/// and a client takes a `host` that is no absolute path for a host name.
/// `/tmp` if there is no telling, as without a working directory.
#[cfg(unix)]
fn absolute(dir: PathBuf) -> PathBuf {
    std::path::absolute(&dir).unwrap_or_else(|_| PathBuf::from("/tmp"))
}

/// Removes the socket directories in `base` whose process is gone: those whose
/// lock file it can lock.
#[cfg(unix)]
fn sweep(base: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().starts_with(DIR_PREFIX) {
            continue;
        }
        let dir = entry.path();
        let Ok(lock) = std::fs::File::open(dir.join(LOCK_FILE)) else {
            continue;
        };
        if lock.try_lock().is_ok() {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tcp_proxy_is_named_by_its_port() {
        let addr = ProxyAddr::Tcp(4321);
        assert_eq!(
            addr.conn_string("orders", Access::Read),
            "postgresql://encore_read:password@127.0.0.1:4321/orders?sslmode=disable"
        );
        assert_eq!(
            addr.url("orders", Access::Read),
            addr.conn_string("orders", Access::Read)
        );
    }

    #[cfg(unix)]
    #[test]
    fn rust_clients_parse_the_socket_directory_as_the_url_host() {
        let path = PathBuf::from("/tmp/Encore pg%#?");
        let addr = std::mem::ManuallyDrop::new(ProxyAddr::Unix(Arc::new(SocketDir {
            path: path.clone(),
            _lock: None,
        })));
        let uri = addr.url("orders", Access::Read);
        // The URL parser SQLx uses rejects an empty host with credentials.
        let url = url::Url::parse(&uri).unwrap();
        assert_eq!(url.host_str(), Some("%2Ftmp%2FEncore%20pg%25%23%3F"));
        let config: tokio_postgres::Config = uri.parse().unwrap();
        assert_eq!(
            config.get_hosts(),
            [tokio_postgres::config::Host::Unix(path)]
        );
        assert_eq!(config.get_ports(), [5432]);
        assert_eq!(config.get_user(), Some("encore_read"));
        assert_eq!(config.get_dbname(), Some("orders"));
        assert_eq!(
            config.get_ssl_mode(),
            tokio_postgres::config::SslMode::Disable
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_socket_is_named_by_its_directory() {
        let addr = ProxyAddr::Unix(Arc::new(SocketDir {
            path: PathBuf::from("/tmp/encore pg"),
            _lock: None,
        }));
        assert_eq!(
            addr.conn_string("orders", Access::ReadWrite),
            "postgresql://encore:password@/orders?host=/tmp/encore%20pg&sslmode=disable"
        );
        // Not removed: the test made no such directory.
        std::mem::forget(addr);
    }

    /// tokio-postgres, as the Rust SDK's own clients use, reaches the socket
    /// the string names.
    #[cfg(unix)]
    #[test]
    fn a_sockets_connection_string_names_its_directory_and_port() {
        let addr = ProxyAddr::Unix(Arc::new(SocketDir {
            path: PathBuf::from("/tmp/encore-pg-1-ab"),
            _lock: None,
        }));
        let config: tokio_postgres::Config =
            addr.conn_string("orders", Access::Read).parse().unwrap();
        std::mem::forget(addr);
        assert_eq!(
            config.get_hosts(),
            [tokio_postgres::config::Host::Unix(PathBuf::from(
                "/tmp/encore-pg-1-ab"
            ))]
        );
        assert_eq!(config.get_ports(), [] as [u16; 0]);
        assert_eq!(config.get_user(), Some("encore_read"));
        assert_eq!(config.get_dbname(), Some("orders"));
    }

    #[cfg(unix)]
    #[test]
    fn the_socket_is_in_a_private_directory_removed_with_it() {
        use std::os::unix::fs::PermissionsExt;

        let (listener, dir) = bind_unix().unwrap();
        let path = dir.path.clone();
        assert!(path.join(".s.PGSQL.5432").exists());
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        drop(listener);
        drop(dir);
        assert!(!path.exists());
    }

    /// A temporary directory given relative to the working directory, as a
    /// relative `TMPDIR` is, is named in full: the connection string is read
    /// by clients with a working directory of their own.
    #[cfg(unix)]
    #[test]
    fn a_relative_temporary_directory_is_made_absolute() {
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(
            absolute(PathBuf::from("tmp/encore")),
            cwd.join("tmp/encore")
        );
        assert_eq!(
            absolute(PathBuf::from("/var/tmp")),
            PathBuf::from("/var/tmp")
        );
        // No path at all is not made one.
        assert_eq!(absolute(PathBuf::new()), PathBuf::from("/tmp"));
    }

    /// The directory of a process that is gone, its lock released, goes with
    /// the next process's start; a live one's stays.
    #[cfg(unix)]
    #[test]
    fn the_directories_of_processes_gone_are_swept() {
        let (_listener, live) = bind_unix().unwrap();
        let base = live.path.parent().unwrap().to_path_buf();
        let gone = base.join(format!("{DIR_PREFIX}0-test{:08x}", rand::random::<u32>()));
        std::fs::create_dir(&gone).unwrap();
        std::fs::File::create(gone.join(LOCK_FILE)).unwrap();

        sweep(&base);
        assert!(!gone.exists(), "a gone process's directory stayed");
        assert!(live.path.exists(), "a live process's directory went");
    }
}
