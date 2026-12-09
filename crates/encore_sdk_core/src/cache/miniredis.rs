use std::net::SocketAddr;
use std::time::Duration;

use encore_miniredis::Miniredis;

/// An in-process miniredis server for the cache tests, with a background
/// cleanup task that prunes excess keys (matching the behavior of the old Go
/// miniredis-encore binary).
pub struct MiniredisServer {
    server: Miniredis,
    addr: SocketAddr,
    cleanup: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl MiniredisServer {
    /// Start a new in-process miniredis server on a random port.
    ///
    /// Also spawns a background cleanup task that prunes keys above 100
    /// every 15s.
    pub async fn start() -> anyhow::Result<Self> {
        let server = Miniredis::run()
            .await
            .map_err(|e| anyhow::anyhow!("failed to start miniredis: {}", e))?;
        let addr = server.addr();

        // Spawn the cleanup task on the current runtime.
        let cleanup = tokio::spawn(cleanup_task(server.clone()));

        Ok(Self {
            server,
            addr,
            cleanup: tokio::sync::Mutex::new(Some(cleanup)),
        })
    }

    pub async fn shutdown(&self) {
        let mut cleanup = self.cleanup.lock().await;
        if let Some(task) = cleanup.take() {
            task.abort();
            let _ = task.await;
        }
        self.server.close().await;
    }

    /// Returns the bound address of the miniredis server.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }
}

/// Background task that periodically prunes excess keys, matching the Go
/// binary's doCleanup behavior.
async fn cleanup_task(server: Miniredis) {
    let mut interval = tokio::time::interval(Duration::from_secs(15));
    // The first tick is at once.
    interval.tick().await;
    loop {
        interval.tick().await;
        // Prune to 100 keys.
        let keys = server.keys();
        if keys.len() > 100 {
            let to_delete = keys.len() - 100;
            for key in keys.iter().take(to_delete) {
                server.del(key);
            }
        }
    }
}

impl Drop for MiniredisServer {
    fn drop(&mut self) {
        if let Some(task) = self.cleanup.get_mut().take() {
            task.abort();
        }
    }
}
