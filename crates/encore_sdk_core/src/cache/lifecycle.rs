use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::resource_lifecycle::{Lifecycle, Resource};
use bb8_redis::redis::{self, RedisFuture, Value, aio::ConnectionLike};

pub(super) fn closed() -> redis::RedisError {
    std::io::Error::other("cache manager is shut down").into()
}

pub(super) struct RedisConnectionManager {
    client: redis::Client,
    lifecycle: Lifecycle,
}
impl RedisConnectionManager {
    pub fn new(client: redis::Client, lifecycle: Lifecycle) -> Self {
        Self { client, lifecycle }
    }
}
impl bb8::ManageConnection for RedisConnectionManager {
    type Connection = Connection;
    type Error = redis::RedisError;
    async fn connect(&self) -> Result<Connection, Self::Error> {
        let client = self.client.clone();
        let lifecycle = self.lifecycle.clone();
        self.lifecycle
            .run(async move {
                let conn = client.get_multiplexed_async_connection().await?;
                Ok(Connection::new(conn, lifecycle))
            })
            .await
            .map_err(|_| closed())?
    }
    /// Checks a connection with a `PING` only if it was not checked out in
    /// the last [`CHECK_IDLE_AFTER`].
    async fn is_valid(&self, conn: &mut Connection) -> Result<(), Self::Error> {
        if conn.checked_out.elapsed() >= CHECK_IDLE_AFTER {
            redis::cmd("PING").query_async::<String>(conn).await?;
        }
        conn.checked_out = Instant::now();
        Ok(())
    }
    /// Broken once the manager closes, or once a command on it failed to
    /// reach the server: without a `PING` at each checkout, the pool would
    /// hand it out again.
    fn has_broken(&self, conn: &mut Connection) -> bool {
        self.lifecycle.is_closed() || conn.broken.load(Ordering::Relaxed)
    }
}

/// A connection checked out within this long of its last checkout is taken
/// to still work, without a round trip to check it.
const CHECK_IDLE_AFTER: Duration = Duration::from_secs(1);

/// Whether `err` means the connection no longer reaches the server.
fn breaks_connection(err: &redis::RedisError) -> bool {
    err.is_io_error() || err.is_connection_dropped() || err.is_unrecoverable_error()
}

/// Even checked-out pooled handles relinquish their physical connection when
/// the manager closes. Commands execute in tracked, cancellable tasks.
pub(super) struct Connection {
    inner: Resource<redis::aio::MultiplexedConnection>,
    lifecycle: Lifecycle,
    db: i64,
    /// When the connection was made or last checked out.
    checked_out: Instant,
    /// Whether a command failed to reach the server.
    broken: Arc<AtomicBool>,
}
impl Connection {
    pub fn new(conn: redis::aio::MultiplexedConnection, lifecycle: Lifecycle) -> Self {
        Self {
            db: conn.get_db(),
            inner: lifecycle.resource(conn),
            lifecycle,
            checked_out: Instant::now(),
            broken: Default::default(),
        }
    }
}
impl Connection {
    /// Marks the connection broken if `res` failed to reach the server.
    fn note<T>(&self, res: &redis::RedisResult<T>) {
        if res.as_ref().is_err_and(breaks_connection) {
            self.broken.store(true, Ordering::Relaxed);
        }
    }
}
impl ConnectionLike for Connection {
    fn req_packed_command<'a>(&'a mut self, cmd: &'a redis::Cmd) -> RedisFuture<'a, Value> {
        Box::pin(async move {
            let mut conn = self.inner.get().ok_or_else(closed)?;
            let cmd = cmd.clone();
            let res = self
                .lifecycle
                .run(async move { conn.req_packed_command(&cmd).await })
                .await
                .map_err(|_| closed())?;
            self.note(&res);
            res
        })
    }
    fn req_packed_commands<'a>(
        &'a mut self,
        cmd: &'a redis::Pipeline,
        offset: usize,
        count: usize,
    ) -> RedisFuture<'a, Vec<Value>> {
        Box::pin(async move {
            let mut conn = self.inner.get().ok_or_else(closed)?;
            let cmd = cmd.clone();
            let res = self
                .lifecycle
                .run(async move { conn.req_packed_commands(&cmd, offset, count).await })
                .await
                .map_err(|_| closed())?;
            self.note(&res);
            res
        })
    }
    fn get_db(&self) -> i64 {
        self.db
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bb8::ManageConnection;
    #[tokio::test]
    async fn shutdown_releases_socket_while_connection_handle_survives() {
        let server = crate::cache::miniredis::MiniredisServer::start()
            .await
            .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let upstream = server.addr();
        let proxy = tokio::spawn(async move {
            let (mut client, _) = listener.accept().await.unwrap();
            let mut backend = tokio::net::TcpStream::connect(upstream).await.unwrap();
            tokio::io::copy_bidirectional(&mut client, &mut backend)
                .await
                .unwrap();
        });
        let lifecycle = Lifecycle::new();
        let manager = RedisConnectionManager::new(
            redis::Client::open(format!("redis://{addr}")).unwrap(),
            lifecycle.clone(),
        );
        let mut conn = manager.connect().await.unwrap();
        let pong: String = redis::cmd("PING").query_async(&mut conn).await.unwrap();
        assert_eq!(pong, "PONG");
        lifecycle.shutdown().await;
        tokio::time::timeout(std::time::Duration::from_secs(1), proxy)
            .await
            .expect("socket remains open after shutdown")
            .unwrap();
        assert!(
            redis::cmd("PING")
                .query_async::<String>(&mut conn)
                .await
                .is_err()
        );
        server.shutdown().await;
    }
}
