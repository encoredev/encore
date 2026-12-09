//! A local Redis server for `encore run`, backed by the `encore-miniredis` crate.
//!
//! Cache clusters are provisioned by the platform in the cloud; locally there is
//! nothing to provision against, so the run hosts one in-process server and
//! points every declared cluster at it. This is the same arrangement the Go
//! daemon had — it started a `miniredis-encore` binary — and the same shape as
//! [`crate::gcs`] and [`crate::nsq`]: start it, hand out its address, shut it
//! down with the run.
//!
//! # Why the daemon hosts it rather than each service
//!
//! Both SDKs can fall back to an in-process Redis of their own, but a cache that
//! lives inside one service process is not the cache the application declared:
//! two services sharing a cluster would each get their own, and a restart would
//! empty it. One server per *run* is what makes a local cache behave like the
//! deployed one.
//!
//! # Kept, and bounded
//!
//! A run's server keeps its data on disk, in a directory of the daemon's
//! choosing ([`Server::start_kept`]): stopping the run, or the daemon, does not
//! empty the cache, as redeploying does not empty a deployed one. Changes reach
//! the disk within a second, and all of them on a clean shutdown.
//!
//! What the data takes up in memory is bounded, by [`DEFAULT_MAX_MEMORY`]
//! unless the server is started with a limit of its own (the daemon's
//! `redis.max-memory` setting); past it, the keys written least recently are
//! evicted, as a deployed cache's would be. A persistent database's keys are
//! storage rather than cache, and are never evicted: those written to disk are
//! dropped from memory instead, and read in again when next touched. A
//! database is read from disk as its keys are touched, never whole up front.
//!
//! # Databases, by name
//!
//! Each of an app's Redis databases is a logical database of the server,
//! [mounted](Handle::mount) by its name for the number a client selects it by.
//! The disk knows a database by its name, so the number is only this server's:
//! it is the same for as long as the server runs, and whatever databases an app
//! declares — however many are added or removed — each finds what it stored.
//!
//! # Namespaces
//!
//! `encore test` gives each test's instance of a Redis database a
//! [namespace](Server::create_namespace) of the server: a state of its own —
//! keys, channels, scripts — behind the one listener, which a client reaches
//! by authenticating as the user of that name. Nothing is evicted from one, nor
//! kept on disk: it lasts as long as its test, and what a test stored is not
//! the server's to drop.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use encore_miniredis::Miniredis;

/// What a server's data may take up, by miniredis's estimate, before keys are
/// evicted, unless it is given a limit of its own. A local cache is a
/// development convenience, so it is bounded rather than allowed to grow for
/// as long as the daemon runs.
pub const DEFAULT_MAX_MEMORY: u64 = 1 << 30;

/// Errors starting the local Redis server, or writing to it through a
/// [`Handle`].
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("failed to start the local Redis server: {0}")]
    Start(String),
    #[error("the local Redis server refused a write: {0}")]
    Write(#[from] ::redis::RedisError),
    #[error("failed to checkpoint the local Redis server: {0}")]
    Checkpoint(String),
}

/// A running local Redis server.
pub struct Server {
    server: Miniredis,
    addr: SocketAddr,
}

/// Written by hand because `Miniredis` is not `Debug`, and a server's address is
/// the only part of it worth printing anyway.
impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Server").field("addr", &self.addr).finish()
    }
}

impl Server {
    /// Starts a server on a port the OS chooses, kept in memory only, with
    /// the default memory limit.
    pub async fn start() -> Result<Self, Error> {
        Self::start_limited(Some(DEFAULT_MAX_MEMORY)).await
    }

    /// [`Self::start`], keeping what the data takes up within `max_memory`
    /// bytes — or without a limit, if `None`.
    pub async fn start_limited(max_memory: Option<u64>) -> Result<Self, Error> {
        Self::start_with(limited(Miniredis::builder(), max_memory)).await
    }

    /// Starts a server on a port the OS chooses, kept in `data_dir`: it starts
    /// from what is there, and writes its changes back. What the data takes
    /// up is kept within `max_memory` bytes, or not limited if `None`.
    ///
    /// Fails if another server has `data_dir`.
    pub async fn start_kept(data_dir: PathBuf, max_memory: Option<u64>) -> Result<Self, Error> {
        Self::start_with(limited(Miniredis::builder(), max_memory).data_dir(data_dir)).await
    }

    async fn start_with(builder: encore_miniredis::Builder) -> Result<Self, Error> {
        let server = builder
            .run()
            .await
            .map_err(|e| Error::Start(e.to_string()))?;
        let addr = server.addr();
        Ok(Self { server, addr })
    }

    /// The address to connect to, as `host:port`.
    ///
    /// This is what goes into a runtime config's `RedisServer.host`, which takes
    /// the host and port together.
    pub fn endpoint(&self) -> String {
        self.addr.to_string()
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Creates the empty namespace `name`, unless the server has it already.
    pub fn create_namespace(&self, name: &str) {
        self.server.namespace(name);
    }

    /// Makes the namespace `to` a copy of the namespace `from` as it is now:
    /// the two share nothing from then on. Fork one nothing is writing to.
    pub fn fork_namespace(&self, from: &str, to: &str) {
        self.server.namespace(from).fork(to);
    }

    /// Removes the namespace `name` and what it stores.
    pub fn drop_namespace(&self, name: &str) {
        self.server.drop_namespace(name);
    }

    /// A handle for looking at what the server holds, and deleting from it:
    /// for a developer, or an agent, inspecting what an app stored.
    pub fn handle(&self) -> Handle {
        Handle {
            server: self.server.clone(),
        }
    }

    /// Shuts the server down, writing what it has not yet to disk.
    pub async fn shutdown(self) {
        self.server.close().await;
    }
}

/// What a server holds, looked at from outside it. See [`Server::handle`].
#[derive(Clone)]
pub struct Handle {
    server: Miniredis,
}

impl std::fmt::Debug for Handle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Handle")
            .field("addr", &self.server.addr())
            .finish()
    }
}

/// A key, and what it holds.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyInfo {
    /// The key, without the prefix it was looked for under.
    pub key: String,
    /// "string", "list", "set", "hash", "zset" or "stream".
    pub kind: &'static str,
    /// How long until it expires, when it does.
    pub ttl: Option<Duration>,
}

/// What a key holds.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    String(String),
    List(Vec<String>),
    Set(Vec<String>),
    Hash(Vec<(String, String)>),
    /// Members and their scores, in score order.
    SortedSet(Vec<(String, f64)>),
    /// A kind this handle does not read, such as a stream.
    Unreadable(&'static str),
}

impl Handle {
    /// Mounts the database `name` and returns the logical database it is (see
    /// [Databases, by name](self#databases-by-name)). Nothing is read from
    /// disk until a command touches a key of it. A `persistent` database's
    /// keys are never evicted: only dropped from memory once on disk.
    pub fn mount(&self, name: &str, persistent: bool) -> usize {
        self.server.mount(name, persistent)
    }

    /// Makes `dest` a store of what the server holds now, for a server
    /// [started on it](Server::start_kept) to start from: a copy that shares
    /// the server's files on disk until either side changes them. `dest` must
    /// not exist.
    ///
    /// For a server kept on disk only.
    pub async fn checkpoint(&self, dest: &Path) -> Result<(), Error> {
        self.server
            .checkpoint(dest)
            .await
            .map_err(|e| Error::Checkpoint(e.to_string()))
    }

    /// The server's logical database `db`.
    fn db(&self, db: usize) -> Miniredis {
        let mut server = self.server.clone();
        server.select(db);
        server
    }

    /// The keys of logical database `db` that begin with `prefix` and, with
    /// the prefix taken off, match the Redis glob `pattern`; sorted.
    pub fn keys(&self, db: usize, prefix: &str, pattern: &str) -> Vec<KeyInfo> {
        let server = self.db(db);
        server
            .keys()
            .into_iter()
            .filter_map(|full| {
                let key = full.strip_prefix(prefix)?.to_string();
                encore_miniredis::keys::glob_match(pattern, &key).then(|| KeyInfo {
                    kind: server.key_type(&full),
                    ttl: server.ttl(&full),
                    key,
                })
            })
            .collect()
    }

    /// The key `prefix` + `key` of logical database `db`, if it is there.
    pub fn info(&self, db: usize, prefix: &str, key: &str) -> Option<KeyInfo> {
        let server = self.db(db);
        let full = format!("{prefix}{key}");
        match server.key_type(&full) {
            "none" => None,
            kind => Some(KeyInfo {
                key: key.to_string(),
                kind,
                ttl: server.ttl(&full),
            }),
        }
    }

    /// What the key `prefix` + `key` of logical database `db` holds, if it
    /// is there.
    pub fn value(&self, db: usize, prefix: &str, key: &str) -> Option<Value> {
        let server = self.db(db);
        let full = format!("{prefix}{key}");
        Some(match server.key_type(&full) {
            "string" => Value::String(server.get(&full)?),
            "list" => Value::List(server.list(&full)?),
            "set" => Value::Set(server.members(&full)?),
            "hash" => Value::Hash(
                server
                    .hkeys(&full)?
                    .into_iter()
                    .map(|field| {
                        let value = server.hget(&full, &field).unwrap_or_default();
                        (field, value)
                    })
                    .collect(),
            ),
            "zset" => Value::SortedSet(
                server
                    .zmembers(&full)?
                    .into_iter()
                    .map(|member| {
                        let score = server.zscore(&full, &member).unwrap_or_default();
                        (member, score)
                    })
                    .collect(),
            ),
            "none" => return None,
            other => Value::Unreadable(other),
        })
    }

    /// Copies every key of logical database `db` that begins with `from` to
    /// the key with `to` in its place, replacing what is there: the value
    /// whatever its kind, and when it expires. Returns how many there were.
    /// How one part of a database starts as a copy of another.
    pub async fn copy_prefix(&self, db: usize, from: &str, to: &str) -> Result<usize, Error> {
        let keys: Vec<String> = self
            .db(db)
            .keys()
            .into_iter()
            .filter(|key| key.starts_with(from))
            .collect();
        if keys.is_empty() {
            return Ok(0);
        }
        let mut conn = self.connection(db).await?;
        let mut copied = 0;
        for key in &keys {
            let dest = format!("{to}{}", &key[from.len()..]);
            let done: i64 = ::redis::cmd("COPY")
                .arg(key)
                .arg(&dest)
                .arg("REPLACE")
                .query_async(&mut conn)
                .await?;
            copied += done as usize;
        }
        Ok(copied)
    }

    /// Deletes the keys `prefix` + each of `keys` from logical database
    /// `db`, returning how many there were.
    pub fn delete(&self, db: usize, prefix: &str, keys: &[String]) -> usize {
        let server = self.db(db);
        keys.iter()
            .filter(|key| server.del(&format!("{prefix}{key}")))
            .count()
    }

    /// A connection to the server, with logical database `db` selected. The
    /// writes go through one, as a client's commands would.
    async fn connection(&self, db: usize) -> Result<::redis::aio::MultiplexedConnection, Error> {
        let client = ::redis::Client::open(format!("redis://{}/{db}", self.server.addr()))?;
        Ok(client.get_multiplexed_async_connection().await?)
    }

    /// Sets the key `prefix` + `key` of logical database `db` to `value`,
    /// replacing whatever it held, of whatever kind, in one transaction, and
    /// expiring it as `expiry` says. An empty list or set is no key at all,
    /// as in Redis, so writing one deletes the key.
    pub async fn write(
        &self,
        db: usize,
        prefix: &str,
        key: &str,
        value: NewValue,
        expiry: Expiry,
    ) -> Result<(), Error> {
        let full = format!("{prefix}{key}");
        let mut conn = self.connection(db).await?;
        let ttl = match expiry {
            Expiry::Keep => remaining(&mut conn, &full).await?,
            Expiry::Never => None,
            Expiry::In(ttl) => Some(ttl),
        };
        let mut pipe = ::redis::pipe();
        pipe.atomic().del(&full).ignore();
        match value {
            NewValue::String(text) => {
                pipe.set(&full, text).ignore();
            }
            NewValue::List(items) if !items.is_empty() => {
                pipe.rpush(&full, items).ignore();
            }
            NewValue::Set(members) if !members.is_empty() => {
                pipe.sadd(&full, members).ignore();
            }
            NewValue::List(_) | NewValue::Set(_) => {}
        }
        if let Some(ttl) = ttl {
            pipe.pexpire(&full, millis(ttl) as i64).ignore();
        }
        let () = pipe.query_async(&mut conn).await?;
        Ok(())
    }

    /// Changes when the key `prefix` + `key` of logical database `db`
    /// expires: in `ttl`, or never. Returns whether there was the key.
    pub async fn expire(
        &self,
        db: usize,
        prefix: &str,
        key: &str,
        ttl: Option<Duration>,
    ) -> Result<bool, Error> {
        let full = format!("{prefix}{key}");
        let mut conn = self.connection(db).await?;
        let exists: bool = ::redis::cmd("EXISTS")
            .arg(&full)
            .query_async(&mut conn)
            .await?;
        if !exists {
            return Ok(false);
        }
        let _: i64 = match ttl {
            Some(ttl) => {
                ::redis::cmd("PEXPIRE")
                    .arg(&full)
                    .arg(millis(ttl))
                    .query_async(&mut conn)
                    .await?
            }
            None => {
                ::redis::cmd("PERSIST")
                    .arg(&full)
                    .query_async(&mut conn)
                    .await?
            }
        };
        Ok(true)
    }

    /// Adds `by` to the number the key `prefix` + `key` of logical database
    /// `db` holds — a missing key holding 0 — keeping when it expires, and
    /// returns the number it holds then. Whole numbers stay whole.
    pub async fn increment(
        &self,
        db: usize,
        prefix: &str,
        key: &str,
        by: f64,
    ) -> Result<String, Error> {
        let full = format!("{prefix}{key}");
        let mut conn = self.connection(db).await?;
        let current: Option<String> = ::redis::cmd("GET")
            .arg(&full)
            .query_async(&mut conn)
            .await?;
        // `by as i64` saturates outside the range, so a whole number past it
        // is added as a float.
        let whole = by.fract() == 0.0
            && by >= i64::MIN as f64
            && by < i64::MAX as f64
            && current
                .as_deref()
                .is_none_or(|text| text.trim().parse::<i64>().is_ok());
        let value = if whole {
            let n: i64 = ::redis::cmd("INCRBY")
                .arg(&full)
                .arg(by as i64)
                .query_async(&mut conn)
                .await?;
            n.to_string()
        } else {
            ::redis::cmd("INCRBYFLOAT")
                .arg(&full)
                .arg(by)
                .query_async(&mut conn)
                .await?
        };
        Ok(value)
    }
}

/// What [`Handle::write`] puts in a key.
#[derive(Debug, Clone, PartialEq)]
pub enum NewValue {
    String(String),
    /// Items, in order.
    List(Vec<String>),
    Set(Vec<String>),
}

/// When a key [written](Handle::write) expires.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Expiry {
    /// When it did before: as much time as it had left, or never.
    Keep,
    Never,
    In(Duration),
}

/// How long the key `full` has left to live, if it expires.
async fn remaining(
    conn: &mut ::redis::aio::MultiplexedConnection,
    full: &str,
) -> Result<Option<Duration>, Error> {
    let ms: i64 = ::redis::cmd("PTTL").arg(full).query_async(conn).await?;
    // -1 for a key that doesn't expire, -2 for one that isn't there, and 0
    // for one with under a millisecond left, which still expires.
    Ok((ms >= 0).then(|| Duration::from_millis(ms as u64)))
}

/// A TTL in whole milliseconds, at least one: a zero TTL would delete the key.
fn millis(ttl: Duration) -> u64 {
    (ttl.as_millis() as u64).max(1)
}

/// `builder`, with `max_memory` as its memory limit if there is one.
fn limited(
    builder: encore_miniredis::Builder,
    max_memory: Option<u64>,
) -> encore_miniredis::Builder {
    match max_memory {
        Some(bytes) => builder.max_memory(bytes),
        None => builder,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_started_server_serves_redis() {
        let server = Server::start().await.expect("start");
        let client = redis::Client::open(format!("redis://{}", server.endpoint())).expect("client");
        let mut conn = client
            .get_multiplexed_async_connection()
            .await
            .expect("connect");

        redis::cmd("SET")
            .arg("k")
            .arg("v")
            .query_async::<()>(&mut conn)
            .await
            .expect("set");
        let got: String = redis::cmd("GET")
            .arg("k")
            .query_async(&mut conn)
            .await
            .expect("get");
        assert_eq!(got, "v");

        server.shutdown().await;
    }

    /// A cache may drop entries; what is declared to be storage may not.
    #[tokio::test]
    async fn eviction_leaves_persistent_databases_alone() {
        const MIB: u64 = 1024 * 1024;
        let dir = tempfile::tempdir().expect("tempdir");
        let server = Server::start_kept(dir.path().to_owned(), Some(16 * MIB))
            .await
            .expect("start");
        let handle = server.handle();
        let ledger = handle.db(handle.mount("ledger", true));
        let cache = handle.db(handle.mount("cache", false));
        let value = "v".repeat(MIB as usize);
        let mib = 16;
        for i in 0..mib {
            ledger.set(&i.to_string(), &value);
        }
        for i in 0..10 {
            cache.set(&i.to_string(), &value);
        }

        assert_eq!(ledger.keys().len() as u64, mib);
        assert!(cache.keys().is_empty());
        server.shutdown().await;
    }

    /// Without a limit, nothing is evicted however much is stored.
    #[tokio::test]
    async fn a_server_without_a_limit_evicts_nothing() {
        let server = Server::start_limited(None).await.expect("start");
        let handle = server.handle();
        let cache = handle.db(handle.mount("cache", false));
        for i in 0..100 {
            cache.set(&i.to_string(), &"v".repeat(1024));
        }
        assert_eq!(cache.keys().len(), 100);
        server.shutdown().await;
    }

    /// A database's number is the server's to give; what it stored is found
    /// by its name.
    #[tokio::test]
    async fn a_database_finds_its_keys_under_a_new_number() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = Server::start_kept(dir.path().to_owned(), None)
            .await
            .expect("start");
        let handle = server.handle();
        handle.db(handle.mount("sessions", false)).set("k", "v");
        server.shutdown().await;

        let server = Server::start_kept(dir.path().to_owned(), None)
            .await
            .expect("start again");
        let handle = server.handle();
        let added = handle.mount("audit", false);
        let sessions = handle.mount("sessions", false);
        assert_ne!(added, sessions);
        assert_eq!(handle.db(sessions).get("k").as_deref(), Some("v"));
        server.shutdown().await;
    }

    /// What a run's server stored is there for the next run's.
    #[tokio::test]
    async fn a_kept_server_starts_from_what_the_last_one_stored() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = Server::start_kept(dir.path().to_owned(), None)
            .await
            .expect("start");
        server.server.set("k", "v");
        server.shutdown().await;

        let server = Server::start_kept(dir.path().to_owned(), None)
            .await
            .expect("start again");
        assert_eq!(server.server.get("k").as_deref(), Some("v"));
        server.shutdown().await;
    }

    /// A checkpoint is a store of its own, from the moment it was made.
    #[tokio::test]
    async fn a_checkpoint_starts_a_server_of_its_own() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (parent, child) = (dir.path().join("parent"), dir.path().join("child"));
        let server = Server::start_kept(parent.clone(), None)
            .await
            .expect("start");
        server.server.set("k", "v");
        server
            .handle()
            .checkpoint(&child)
            .await
            .expect("checkpoint");
        server.server.set("k", "changed");
        assert!(server.handle().checkpoint(&child).await.is_err());

        let copy = Server::start_kept(child, None).await.expect("start copy");
        assert_eq!(copy.server.get("k").as_deref(), Some("v"));
        copy.server.set("only", "here");
        copy.shutdown().await;
        assert_eq!(server.server.get("only"), None);
        server.shutdown().await;
    }

    /// A namespace is reached by its name as the user, and is its own.
    #[tokio::test]
    async fn a_namespace_keeps_its_keys_to_itself() {
        let server = Server::start().await.expect("start");
        server.create_namespace("test-1.visits");
        let connect = |user: &str| {
            let url = format!("redis://{user}{}", server.endpoint());
            async move {
                redis::Client::open(url)
                    .expect("client")
                    .get_multiplexed_async_connection()
                    .await
                    .expect("connect")
            }
        };
        let mut inside = connect("test-1.visits:x@").await;
        let mut outside = connect("").await;

        redis::cmd("SET")
            .arg("k")
            .arg("v")
            .query_async::<()>(&mut inside)
            .await
            .expect("set");
        let got: Option<String> = redis::cmd("GET")
            .arg("k")
            .query_async(&mut outside)
            .await
            .expect("get");
        assert_eq!(got, None);

        // Dropped, there is nothing left of it to come back to.
        server.drop_namespace("test-1.visits");
        server.create_namespace("test-1.visits");
        let mut again = connect("test-1.visits:x@").await;
        let got: Option<String> = redis::cmd("GET")
            .arg("k")
            .query_async(&mut again)
            .await
            .expect("get");
        assert_eq!(got, None);

        server.shutdown().await;
    }

    /// The scripts an app runs on a Redis database need it.
    #[tokio::test]
    async fn runs_lua_scripts() {
        let server = Server::start().await.expect("start");
        let client = redis::Client::open(format!("redis://{}", server.endpoint())).expect("client");
        let mut conn = client
            .get_multiplexed_async_connection()
            .await
            .expect("connect");
        let sum: i64 = redis::cmd("EVAL")
            .arg("return ARGV[1] + ARGV[2]")
            .arg(0)
            .arg(2)
            .arg(3)
            .query_async(&mut conn)
            .await
            .expect("eval");
        assert_eq!(sum, 5);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn a_handle_writes_keys_as_a_client_would() {
        let server = Server::start().await.expect("start");
        let handle = server.handle();
        let p = "sessions/";

        // A string, which expires.
        handle
            .write(
                1,
                p,
                "cart/1",
                NewValue::String("{}".into()),
                Expiry::In(Duration::from_secs(60)),
            )
            .await
            .expect("write");
        assert_eq!(
            handle.value(1, p, "cart/1"),
            Some(Value::String("{}".into()))
        );
        let ttl = handle
            .info(1, p, "cart/1")
            .and_then(|k| k.ttl)
            .expect("ttl");
        assert!(ttl > Duration::from_secs(50) && ttl <= Duration::from_secs(60));

        // Replaced by a list of another kind, keeping its time to live.
        handle
            .write(
                1,
                p,
                "cart/1",
                NewValue::List(vec!["b".into(), "a".into()]),
                Expiry::Keep,
            )
            .await
            .expect("replace");
        assert_eq!(
            handle.value(1, p, "cart/1"),
            Some(Value::List(vec!["b".into(), "a".into()]))
        );
        assert!(handle.info(1, p, "cart/1").and_then(|k| k.ttl).is_some());

        // Never expiring, then expiring again.
        assert!(handle.expire(1, p, "cart/1", None).await.expect("persist"));
        assert_eq!(handle.info(1, p, "cart/1").and_then(|k| k.ttl), None);
        assert!(
            handle
                .expire(1, p, "cart/1", Some(Duration::from_secs(5)))
                .await
                .expect("expire")
        );
        assert!(handle.info(1, p, "cart/1").and_then(|k| k.ttl).is_some());
        assert!(
            !handle
                .expire(1, p, "nope", None)
                .await
                .expect("expire nothing")
        );

        // An empty set is no key.
        handle
            .write(1, p, "cart/1", NewValue::Set(vec![]), Expiry::Never)
            .await
            .expect("empty");
        assert_eq!(handle.info(1, p, "cart/1"), None);

        // Counted up from nothing, by whole numbers and then not.
        assert_eq!(
            handle.increment(1, p, "hits", 2.0).await.expect("incr"),
            "2"
        );
        assert_eq!(
            handle.increment(1, p, "hits", -1.0).await.expect("decr"),
            "1"
        );
        assert_eq!(
            handle.increment(1, p, "hits", 0.5).await.expect("float"),
            "1.5"
        );

        // Nothing leaks into another database.
        assert!(handle.keys(0, p, "*").is_empty());
        server.shutdown().await;
    }

    #[tokio::test]
    async fn a_handle_reads_one_database_under_its_prefix() {
        let server = Server::start().await.expect("start");
        let client =
            redis::Client::open(format!("redis://{}/1", server.endpoint())).expect("client");
        let mut conn = client
            .get_multiplexed_async_connection()
            .await
            .expect("connect");
        let run = |args: &[&str]| {
            let mut cmd = redis::cmd(args[0]);
            for arg in &args[1..] {
                cmd.arg(*arg);
            }
            cmd
        };
        for args in [
            &["SET", "sessions/token/1", "a"][..],
            &["SET", "sessions/token/2", "b", "EX", "60"],
            &["RPUSH", "sessions/queue", "x", "y"],
            &["HSET", "sessions/user", "name", "ada"],
            &["ZADD", "sessions/rank", "2", "b", "1", "a"],
            &["SET", "other/token/1", "not ours"],
        ] {
            let () = run(args).query_async(&mut conn).await.expect("write");
        }
        let handle = server.handle();

        let keys = handle.keys(1, "sessions/", "token/*");
        let names: Vec<&str> = keys.iter().map(|k| k.key.as_str()).collect();
        assert_eq!(names, ["token/1", "token/2"]);
        assert_eq!(keys[0].kind, "string");
        assert!(keys[0].ttl.is_none() && keys[1].ttl.is_some());
        assert_eq!(handle.keys(1, "sessions/", "*").len(), 5);
        // Another database holds nothing of it.
        assert!(handle.keys(0, "sessions/", "*").is_empty());

        assert_eq!(
            handle.value(1, "sessions/", "token/1"),
            Some(Value::String("a".into()))
        );
        assert_eq!(
            handle.value(1, "sessions/", "queue"),
            Some(Value::List(vec!["x".into(), "y".into()]))
        );
        assert_eq!(
            handle.value(1, "sessions/", "user"),
            Some(Value::Hash(vec![("name".into(), "ada".into())]))
        );
        assert_eq!(
            handle.value(1, "sessions/", "rank"),
            Some(Value::SortedSet(vec![("a".into(), 1.0), ("b".into(), 2.0)]))
        );
        assert_eq!(handle.value(1, "sessions/", "nope"), None);
        let token = handle.info(1, "sessions/", "token/2").expect("token/2");
        assert_eq!(token.kind, "string");
        assert!(token.ttl.is_some());
        assert_eq!(
            handle.info(1, "sessions/", "rank").map(|k| k.kind),
            Some("zset")
        );
        assert_eq!(handle.info(1, "sessions/", "nope"), None);

        let gone = ["token/1".to_string(), "nope".to_string()];
        assert_eq!(handle.delete(1, "sessions/", &gone), 1);
        assert_eq!(handle.value(1, "sessions/", "token/1"), None);
        assert_eq!(
            handle.value(1, "other/", "token/1"),
            Some(Value::String("not ours".into()))
        );
        server.shutdown().await;
    }

    #[tokio::test]
    async fn the_endpoint_is_host_and_port() {
        // It goes into a runtime config verbatim, where the two are one field.
        let server = Server::start().await.expect("start");
        let endpoint = server.endpoint();
        assert!(endpoint.contains(':'), "{endpoint}");
        assert_eq!(endpoint, server.addr().to_string());
        server.shutdown().await;
    }
}
