//! The local Redis servers, one per app and infra namespace, shared by every
//! run of it.
//!
//! A run's Redis server keeps its data on disk, in a directory of its app and
//! namespace's (see `run::resources::redis_data_dir`), and only one server may
//! have that directory open. So two runs of one app in one namespace — two
//! checkouts set to the same namespace, or `encore check` beside a running
//! session — cannot each start their own: they share one, as they share the
//! namespace's Postgres cluster.
//!
//! Each user of a server takes a [`RedisHold`] on it. The first starts it; the
//! last to release its hold stops it, which writes what the server has not yet
//! to disk and frees the directory. Starting and stopping a server are
//! serialized, one directory at a time, so that a run starting as the last one
//! stops waits for the stop and starts the server afresh, rather than finding
//! the directory still in use.
//!
//! Each run mounts its app's Redis databases on the server by name (see
//! `encore_infra_emu::redis`), so runs that declare different ones still agree
//! on the number of each they share.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use encore_infra_emu::redis;

/// See the module docs.
pub struct RedisServers {
    /// By data directory. Locked for as long as a server is started or
    /// stopped, as well as to count a hold.
    servers: Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<Slot>>>>,
}

#[derive(Default)]
struct Slot {
    server: Option<redis::Server>,
    holds: usize,
}

/// A claim on a running server: while it lives, the server runs. Release it
/// with [`RedisHold::release`], which waits for the server to stop if this was
/// the last hold; dropping it releases it in the background.
pub struct RedisHold {
    servers: Arc<RedisServers>,
    data_dir: PathBuf,
    endpoint: String,
    handle: redis::Handle,
    released: bool,
}

impl RedisServers {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            servers: Mutex::new(HashMap::new()),
        })
    }

    /// The daemon's: every run's Redis server is started here.
    pub fn global() -> Arc<Self> {
        static GLOBAL: OnceLock<Arc<RedisServers>> = OnceLock::new();
        GLOBAL.get_or_init(Self::new).clone()
    }

    fn slot(&self, data_dir: &Path) -> Arc<tokio::sync::Mutex<Slot>> {
        self.servers
            .lock()
            .expect("redis servers poisoned")
            .entry(data_dir.to_owned())
            .or_default()
            .clone()
    }

    /// Claims the server keeping its data in `data_dir`, starting it if none
    /// is running — with its data kept within `max_memory` bytes, or not
    /// limited if `None`. A server running already keeps the limit it was
    /// started with.
    pub async fn acquire(
        self: &Arc<Self>,
        data_dir: PathBuf,
        max_memory: Option<u64>,
    ) -> Result<RedisHold, redis::Error> {
        let slot = self.slot(&data_dir);
        let mut slot = slot.lock().await;
        let server = match &mut slot.server {
            Some(server) => server,
            empty => empty.insert(redis::Server::start_kept(data_dir.clone(), max_memory).await?),
        };
        let (endpoint, handle) = (server.endpoint(), server.handle());
        slot.holds += 1;
        Ok(RedisHold {
            servers: self.clone(),
            data_dir,
            endpoint,
            handle,
            released: false,
        })
    }

    /// Makes `dest` a store of what the server keeping its data in
    /// `data_dir` holds now, sharing its files (see
    /// [`redis::Handle::checkpoint`]), for a server started on `dest` to
    /// start from. The server is started for it if no run has it, with
    /// `max_memory` as [`acquire`](Self::acquire) would, and stopped again
    /// after. Reports whether there was anything to copy: a `data_dir` that
    /// isn't there, or is empty, makes nothing.
    pub async fn checkpoint(
        self: &Arc<Self>,
        data_dir: &Path,
        dest: &Path,
        max_memory: Option<u64>,
    ) -> Result<bool, redis::Error> {
        let has_data = std::fs::read_dir(data_dir).is_ok_and(|mut dir| dir.next().is_some());
        if !has_data {
            return Ok(false);
        }
        let hold = self.acquire(data_dir.to_owned(), max_memory).await?;
        let made = hold.handle().checkpoint(dest).await;
        hold.release().await;
        made.map(|()| true)
    }

    /// Removes `data_dir` and what is kept in it, unless a server has it
    /// open, which the error says. Holds the directory while it does, so that
    /// no server is started on it meanwhile.
    pub async fn remove(&self, data_dir: &Path) -> Result<(), RemoveError> {
        let slot = self.slot(data_dir);
        let slot = slot.lock().await;
        if slot.server.is_some() {
            return Err(RemoveError::InUse);
        }
        match std::fs::remove_dir_all(data_dir) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(RemoveError::Io(err)),
            _ => Ok(()),
        }
    }

    async fn release(&self, data_dir: &Path) {
        let slot = self.slot(data_dir);
        let mut slot = slot.lock().await;
        slot.holds = slot.holds.saturating_sub(1);
        if slot.holds == 0
            && let Some(server) = slot.server.take()
        {
            server.shutdown().await;
        }
    }
}

/// Why [`RedisServers::remove`] removed nothing.
#[derive(Debug, thiserror::Error)]
pub enum RemoveError {
    #[error("in use by a running Redis server")]
    InUse,
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl RedisHold {
    /// The server's address, as `host:port`.
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// A handle for looking at what the server holds.
    pub fn handle(&self) -> redis::Handle {
        self.handle.clone()
    }

    /// Releases the hold, stopping the server if it was the last.
    pub async fn release(mut self) {
        self.released = true;
        self.servers.release(&self.data_dir).await;
    }
}

impl Drop for RedisHold {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let (servers, data_dir) = (self.servers.clone(), std::mem::take(&mut self.data_dir));
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move { servers.release(&data_dir).await });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get(hold: &RedisHold, key: &str) -> Option<String> {
        match hold.handle().value(0, "", key)? {
            redis::Value::String(value) => Some(value),
            other => panic!("not a string: {other:?}"),
        }
    }

    /// Sets `key` over the wire, as a service would.
    async fn set(endpoint: &str, key: &str, value: &str) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut conn = tokio::net::TcpStream::connect(endpoint).await.unwrap();
        let command = format!(
            "*3\r\n$3\r\nSET\r\n${}\r\n{key}\r\n${}\r\n{value}\r\n",
            key.len(),
            value.len()
        );
        conn.write_all(command.as_bytes()).await.unwrap();
        let mut reply = [0; 5];
        conn.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"+OK\r\n");
    }

    #[tokio::test]
    async fn holds_on_one_directory_share_one_server() {
        let servers = RedisServers::new();
        let dir = tempfile::tempdir().unwrap();
        let first = servers.acquire(dir.path().to_owned(), None).await.unwrap();
        let second = servers.acquire(dir.path().to_owned(), None).await.unwrap();
        assert_eq!(first.endpoint(), second.endpoint());

        // One run stopping leaves the other's server running.
        first.release().await;
        set(second.endpoint(), "k", "v").await;
        assert_eq!(get(&second, "k").as_deref(), Some("v"));
        second.release().await;
    }

    #[tokio::test]
    async fn the_last_release_stops_the_server_and_frees_its_data() {
        let servers = RedisServers::new();
        let dir = tempfile::tempdir().unwrap();
        let hold = servers.acquire(dir.path().to_owned(), None).await.unwrap();
        set(hold.endpoint(), "k", "v").await;
        hold.release().await;

        // Stopped, so the next hold starts a server afresh — on what the last
        // one wrote.
        let hold = servers.acquire(dir.path().to_owned(), None).await.unwrap();
        assert_eq!(get(&hold, "k").as_deref(), Some("v"));
        hold.release().await;
    }

    #[tokio::test]
    async fn holds_on_different_directories_get_different_servers() {
        let servers = RedisServers::new();
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let a = servers.acquire(a.path().to_owned(), None).await.unwrap();
        let b = servers.acquire(b.path().to_owned(), None).await.unwrap();
        assert_ne!(a.endpoint(), b.endpoint());
        a.release().await;
        b.release().await;
    }

    #[tokio::test]
    async fn a_checkpoint_is_a_store_of_its_own() {
        let servers = RedisServers::new();
        let dir = tempfile::tempdir().unwrap();
        let (parent, child) = (dir.path().join("parent"), dir.path().join("child"));

        // Nothing there, nothing made.
        assert!(!servers.checkpoint(&parent, &child, None).await.unwrap());
        assert!(!child.exists());

        // A server a run holds is checkpointed as it runs...
        let hold = servers.acquire(parent.clone(), None).await.unwrap();
        set(hold.endpoint(), "k", "v").await;
        assert!(servers.checkpoint(&parent, &child, None).await.unwrap());
        // ...and can't be removed while it does.
        assert!(matches!(
            servers.remove(&parent).await,
            Err(RemoveError::InUse)
        ));
        set(hold.endpoint(), "k", "changed").await;
        hold.release().await;

        let copy = servers.acquire(child.clone(), None).await.unwrap();
        assert_eq!(get(&copy, "k").as_deref(), Some("v"));
        copy.release().await;

        // One no run holds is started for it, and stopped again.
        let again = dir.path().join("again");
        assert!(servers.checkpoint(&parent, &again, None).await.unwrap());
        assert!(servers.slot(&parent).lock().await.server.is_none());
        servers.remove(&child).await.unwrap();
        assert!(!child.exists());
    }

    #[tokio::test]
    async fn a_dropped_hold_is_released() {
        let servers = RedisServers::new();
        let dir = tempfile::tempdir().unwrap();
        drop(servers.acquire(dir.path().to_owned(), None).await.unwrap());

        // Released in the background: the server stops, and the directory is
        // free for the next.
        for _ in 0..100 {
            if servers.slot(dir.path()).lock().await.server.is_none() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the server was never stopped");
    }
}
