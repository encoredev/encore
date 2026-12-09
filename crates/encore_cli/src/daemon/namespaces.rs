//! The infra namespaces of each app, and forking one from another.
//!
//! An app's local data — its Postgres cluster, Redis store, objects and Pub/Sub
//! broker — is kept per infra namespace, and each checkout has a namespace of
//! its own (see [`app_registry`](super::app_registry)). A new namespace is a
//! **fork** of its **parent**, the app's `default` namespace: when it is first
//! used, its Postgres, Redis and objects begin as a copy of the parent's, taken
//! then, and are its own from then on (see
//! `workspace/docs/adr/0006-a-new-namespace-forks-its-parent.md`). Each store
//! copies in its own way, sharing files with the parent until either side
//! writes: Postgres branches the running cluster (`pg_branch`), Redis
//! checkpoints its store, and each bucket is forked. Pub/Sub messages are not
//! copied, nor is the telemetry store.
//!
//! # The gate
//!
//! [`ready`] is what everything that reaches a namespace's data asks first:
//! the session, and the API's database, Redis and object handlers. The first
//! time a namespace is asked for, it is recorded, and forked if it is new:
//!
//! - One that has data already — made before namespaces were recorded — is
//!   recorded as it is, with no parent. A namespace in use is never forked
//!   over.
//! - So is one that is not to be forked: `default` itself, one whose parent
//!   has no data, or any when the `namespaces.fork` setting is off or the
//!   Postgres driver can't fork a cluster.
//! - Otherwise it is forked from `default`.
//!
//! A fork that fails leaves the namespace empty and recorded with no parent,
//! rather than failing whatever asked: the developer is told, and can fork it
//! again with `encore namespace fork`. If what the fork made can't all be
//! removed, the record is left `seeding` instead, for the daemon to remove it
//! when it next starts, and the namespace is used as it is until then.
//!
//! The record is what tells a namespace that was emptied on purpose from one
//! that is new: without it, the next use would fork over it.
//!
//! # Serialized, one namespace at a time
//!
//! Everything done to a namespace — recording it, forking it, emptying and
//! deleting it — holds its lock, so two first uses at once fork it once. The
//! gate takes the lock too, even for a namespace that is ready, so that what
//! asks while a fork, empty or delete is under way waits for it to finish.
//!
//! A run holds a [`Use`] of its namespace, taken at the gate, until it ends,
//! and a namespace with one is not forked over, emptied or deleted: the
//! sessions the API stops to make way are those open when it looked, and one
//! that started since, or was still opening, uses the namespace all the same.
//!
//! A record left `seeding` by a daemon that died mid-fork, or by a failed fork
//! whose leftovers couldn't be removed, has what was made removed when the
//! daemon next starts ([`Namespaces::recover`]), so that the next use forks
//! again.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use encore_infra_emu::gcs::FileStore;
use encore_migrate::rusqlite;

use super::infra::InfraManager;
use super::infra::postgres::usage::StopOutcome;
use super::infra::postgres::{self, ClusterId, ClusterType, CreateParams, Driver, Status};
use super::infra::redis::{RedisServers, RemoveError};
use super::run::namespace::data_dir_name;
use super::store::{DaemonStore, StoreError};

/// The namespace a new one is forked from.
pub const PARENT: &str = postgres::DEFAULT_NAMESPACE;

/// Where a namespace's Redis store, objects and Pub/Sub broker are kept, and
/// the native Postgres driver's run clusters. One place for each, under which
/// each app and namespace has a directory (see [`data_dir_name`]).
#[derive(Debug, Clone)]
pub struct Places {
    redis: PathBuf,
    objects: PathBuf,
    pubsub: PathBuf,
    /// Where the native driver keeps run clusters: only listed here, to find
    /// the namespaces an app has. The driver says where a cluster is.
    postgres: PathBuf,
    /// Where run ClickHouse servers are kept, likewise.
    clickhouse: PathBuf,
}

impl Places {
    /// Where the daemon keeps them.
    pub fn standard() -> Self {
        let cache =
            encore_lib::paths::cache_dir().unwrap_or_else(|| std::env::temp_dir().join("encore"));
        let data =
            encore_lib::paths::data_dir().unwrap_or_else(|| std::env::temp_dir().join("encore"));
        Self {
            redis: cache.join("redis"),
            objects: cache.join("objects"),
            pubsub: cache.join("pubsub"),
            postgres: data.join("postgres"),
            clickhouse: data.join("clickhouse"),
        }
    }

    /// All of them under `root`, for tests.
    #[cfg(test)]
    pub fn under(root: &Path) -> Self {
        Self {
            redis: root.join("redis"),
            objects: root.join("objects"),
            pubsub: root.join("pubsub"),
            postgres: root.join("postgres"),
            clickhouse: root.join("clickhouse"),
        }
    }

    fn dir(root: &Path, ns: &ClusterId) -> PathBuf {
        root.join(data_dir_name(&ns.name))
            .join(data_dir_name(&ns.namespace))
    }

    /// The namespace's Redis store. See `run::resources::redis_data_dir`.
    pub fn redis(&self, ns: &ClusterId) -> PathBuf {
        Self::dir(&self.redis, ns)
    }

    /// The namespace's object store. See `run::resources::objects_data_dir`.
    pub fn objects(&self, ns: &ClusterId) -> PathBuf {
        Self::dir(&self.objects, ns)
    }

    /// The namespace's Pub/Sub broker. See `infra::pubsub::data_dir`.
    pub fn pubsub(&self, ns: &ClusterId) -> PathBuf {
        Self::dir(&self.pubsub, ns)
    }

    /// The namespace's ClickHouse server, whichever driver runs it. See
    /// `infra::clickhouse::Roots::dir`.
    pub fn clickhouse(&self, ns: &ClusterId) -> PathBuf {
        Self::dir(&self.clickhouse, ns)
    }

    /// The namespaces of the app `app_key` that have a directory in any of the
    /// places.
    fn on_disk(&self, app_key: &str) -> HashSet<String> {
        let app = data_dir_name(app_key);
        [
            &self.redis,
            &self.objects,
            &self.pubsub,
            &self.postgres,
            &self.clickhouse,
        ]
        .into_iter()
        .flat_map(|root| std::fs::read_dir(root.join(&app)).into_iter().flatten())
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter_map(|dir| namespace_of_dir(&dir))
        .collect()
    }
}

/// The namespace a directory named by [`data_dir_name`] is for.
fn namespace_of_dir(dir: &str) -> Option<String> {
    match dir.strip_prefix('%') {
        Some(escaped) => String::from_utf8(hex::decode(escaped).ok()?).ok(),
        None => Some(dir.to_string()),
    }
}

/// An error acting on a namespace.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("management database error: {0}")]
    Store(#[from] StoreError),
    #[error("namespace {0:?} already has data; replace it to overwrite it")]
    HasData(String),
    #[error("namespace {0:?} has no data to fork")]
    NothingToFork(String),
    #[error("cannot fork a namespace from itself")]
    Itself,
    #[error(
        "forking a namespace requires the native Postgres driver; this app's driver does \
         not support branching a running cluster"
    )]
    Unsupported,
    #[error("namespace {namespace:?} is in use: {what}")]
    InUse { namespace: String, what: String },
    #[error("{0}")]
    Failed(String),
    /// A fork failed, and so did removing what it made.
    #[error(
        "{error}; failed to clean up partial fork data ({cleanup}); run \
         `encore namespace empty` to remove it now, or it will be cleaned up when the \
         daemon next starts"
    )]
    NotRemoved {
        error: Box<Error>,
        cleanup: Box<Error>,
    },
}

/// A namespace that was forked: from what, what was copied, and how long it
/// took.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Forked {
    pub parent: String,
    /// Whether the parent had a Postgres cluster to copy.
    pub postgres: bool,
    /// Whether the parent had a ClickHouse server to copy.
    pub clickhouse: bool,
    /// Whether the parent had a Redis store to copy.
    pub redis: bool,
    /// The buckets copied.
    pub buckets: usize,
    pub took: Duration,
}

impl std::fmt::Display for Forked {
    /// "forked from `default`: Postgres, Redis and 3 buckets, in 140 ms".
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut parts: Vec<String> = Vec::new();
        if self.postgres {
            parts.push("Postgres".into());
        }
        if self.clickhouse {
            parts.push("ClickHouse".into());
        }
        if self.redis {
            parts.push("Redis".into());
        }
        match self.buckets {
            0 => {}
            1 => parts.push("1 bucket".into()),
            n => parts.push(format!("{n} buckets")),
        }
        let copied = match parts.split_last() {
            None => "nothing".to_string(),
            Some((last, [])) => last.clone(),
            Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
        };
        write!(
            f,
            "forked from `{}`: {copied}, in {} ms",
            self.parent,
            self.took.as_millis()
        )
    }
}

/// What a first use of a namespace did that whoever used it should say.
#[derive(Debug)]
pub enum FirstUse {
    Forked(Forked),
    /// The fork failed, and the namespace starts empty.
    ForkFailed {
        parent: String,
        error: Error,
    },
}

impl FirstUse {
    /// What to tell the developer, of the namespace `namespace`.
    pub fn notice(&self, namespace: &str) -> String {
        match self {
            FirstUse::Forked(forked) => format!("Infra namespace `{namespace}` {forked}"),
            FirstUse::ForkFailed {
                parent,
                error: Error::NotRemoved { error, cleanup },
            } => format!(
                "warning: infra namespace `{namespace}` could not be forked from `{parent}`: \
                 {error}. Partial fork data could not be removed ({cleanup}), so the \
                 namespace may contain incomplete data until the daemon next starts (which \
                 will remove it and anything written since). Run `encore namespace empty` to \
                 remove it now, or `encore namespace fork {parent} --replace` to retry."
            ),
            FirstUse::ForkFailed { parent, error } => format!(
                "warning: infra namespace `{namespace}` could not be forked from `{parent}`, \
                 so it starts empty: {error}. Run `encore namespace fork {parent} --replace` \
                 to retry."
            ),
        }
    }
}

/// A namespace as the daemon knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub name: String,
    /// What it was forked from, if it was.
    pub parent: Option<String>,
    /// When it was forked, in Unix milliseconds.
    pub forked_at_ms: Option<u64>,
    /// Whether it has been recorded: a namespace with data from before
    /// namespaces were, unused since, is not.
    pub recorded: bool,
}

/// See the module docs.
pub struct Namespaces {
    store: Arc<DaemonStore>,
    places: Places,
    redis: Arc<RedisServers>,
    /// By `(app key, namespace)`. See the module docs.
    locks: Mutex<HashMap<Key, Arc<tokio::sync::Mutex<()>>>>,
    /// The namespaces known to be recorded and ready, so that a use after the
    /// first doesn't ask the database.
    ready: Mutex<HashSet<Key>>,
    /// How many [`Use`]s each namespace has.
    uses: Arc<Mutex<HashMap<Key, usize>>>,
}

/// A run's use of its namespace, from the gate until it is dropped: while
/// there is one, the namespace isn't forked over, emptied or deleted. See
/// [serialized](self#serialized-one-namespace-at-a-time).
#[must_use = "the namespace is in use only while this is held"]
pub struct Use {
    uses: Arc<Mutex<HashMap<Key, usize>>>,
    key: Key,
}

impl Drop for Use {
    fn drop(&mut self) {
        let mut uses = self.uses.lock().expect("namespace uses poisoned");
        if let Some(count) = uses.get_mut(&self.key) {
            *count -= 1;
            if *count == 0 {
                uses.remove(&self.key);
            }
        }
    }
}

/// A namespace as the record names it: by its app's key and its name.
type Key = (String, String);

fn key(ns: &ClusterId) -> Key {
    (ns.name.clone(), ns.namespace.clone())
}

/// The run cluster of namespace `name` of the app `ns` is a namespace of.
fn sibling(ns: &ClusterId, name: &str) -> ClusterId {
    ClusterId::with_namespace(ns.name.clone(), name, ClusterType::Run)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

impl Namespaces {
    pub fn new(store: Arc<DaemonStore>, places: Places, redis: Arc<RedisServers>) -> Arc<Self> {
        Arc::new(Self {
            store,
            places,
            redis,
            locks: Mutex::new(HashMap::new()),
            ready: Mutex::new(HashSet::new()),
            uses: Arc::default(),
        })
    }

    /// Where the namespaces' data is kept.
    pub fn places(&self) -> &Places {
        &self.places
    }

    async fn lock(&self, key: &Key) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = self
            .locks
            .lock()
            .expect("namespace locks poisoned")
            .entry(key.clone())
            .or_default()
            .clone();
        lock.lock_owned().await
    }

    fn is_ready(&self, key: &Key) -> bool {
        self.ready
            .lock()
            .expect("namespaces poisoned")
            .contains(key)
    }

    /// A use of the namespace `key`, for a caller holding its lock.
    fn hold(&self, key: &Key) -> Use {
        *self
            .uses
            .lock()
            .expect("namespace uses poisoned")
            .entry(key.clone())
            .or_default() += 1;
        Use {
            uses: self.uses.clone(),
            key: key.clone(),
        }
    }

    /// Refuses, for a caller holding the namespace's lock, if a run uses it.
    fn check_unused(&self, ns: &ClusterId) -> Result<(), Error> {
        let used = self
            .uses
            .lock()
            .expect("namespace uses poisoned")
            .contains_key(&key(ns));
        if used {
            return Err(Error::InUse {
                namespace: ns.namespace.clone(),
                what: "a session started using it; stop it and try again".to_string(),
            });
        }
        Ok(())
    }

    fn set_ready(&self, key: &Key, ready: bool) {
        let mut set = self.ready.lock().expect("namespaces poisoned");
        if ready {
            set.insert(key.clone());
        } else {
            set.remove(key);
        }
    }

    /// Records the namespace `ns`, forking it if it is new: see [the
    /// gate](self#the-gate). `fork` is the `namespaces.fork` setting. Returns
    /// once the namespace is ready to use, with what the developer should be
    /// told about it, if anything.
    pub async fn ready(
        &self,
        ns: &ClusterId,
        infra: &InfraManager,
        fork: bool,
    ) -> Option<FirstUse> {
        let ns = &sibling(ns, &ns.namespace);
        let _locked = self.lock(&key(ns)).await;
        self.ready_locked(ns, infra, fork).await
    }

    /// [`ready`](Self::ready), and a [`Use`] of the namespace for the run that
    /// asks, taken before anything else can be done to it.
    pub async fn enter(
        &self,
        ns: &ClusterId,
        infra: &InfraManager,
        fork: bool,
    ) -> (Option<FirstUse>, Use) {
        let ns = &sibling(ns, &ns.namespace);
        let key = key(ns);
        let _locked = self.lock(&key).await;
        let first = self.ready_locked(ns, infra, fork).await;
        (first, self.hold(&key))
    }

    /// [`ready`](Self::ready), with the namespace's lock held.
    async fn ready_locked(
        &self,
        ns: &ClusterId,
        infra: &InfraManager,
        fork: bool,
    ) -> Option<FirstUse> {
        let key = key(ns);
        if self.is_ready(&key) {
            return None;
        }
        match self.state(&key) {
            Ok(Some(state)) if state == "ready" => {
                self.set_ready(&key, true);
                return None;
            }
            // A record left seeding is the daemon's at start to clean up; one
            // found now is another daemon's on the same database, mid-fork.
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(app = %ns.name, namespace = %ns.namespace, error = %err, "could not read the namespace's record; using it as it is");
                return None;
            }
        }

        let driver = infra.postgres();
        let parent = sibling(ns, PARENT);
        let forkable = fork
            && ns.namespace != PARENT
            && driver.forks_clusters()
            && !self.has_data(ns, driver).await
            && self.has_data(&parent, driver).await;
        if !forkable {
            if let Err(err) = self.record_unforked(&key) {
                tracing::warn!(app = %ns.name, namespace = %ns.namespace, error = %err, "could not record the namespace");
            }
            self.set_ready(&key, true);
            return None;
        }
        // An empty Redis store's directory would be in the way of the copy.
        // Nothing else of what may be there is: a Pub/Sub broker, which
        // isn't copied, is kept.
        let _ = std::fs::remove_dir(self.places.redis(ns));
        Some(match self.fork_locked(&parent, ns, infra).await {
            Ok(forked) => FirstUse::Forked(forked),
            Err(error) => FirstUse::ForkFailed {
                parent: PARENT.to_string(),
                error,
            },
        })
    }

    /// Makes the namespace `ns` a fork of `parent`, another namespace of the
    /// same app. One that has data is forked over only if `replace`: its data
    /// is removed first, and if the fork then fails, it is left empty.
    ///
    /// Whatever uses the namespace has to have stopped first: a session's
    /// Redis server, or a connection to its Postgres cluster, makes it in use.
    pub async fn fork(
        &self,
        parent: &str,
        ns: &ClusterId,
        infra: &InfraManager,
        replace: bool,
    ) -> Result<Forked, Error> {
        let ns = &sibling(ns, &ns.namespace);
        let key = key(ns);
        let _locked = self.lock(&key).await;
        self.check_unused(ns)?;
        self.check_fork(parent, ns, infra, replace).await?;
        self.remove_data(ns, infra).await?;
        self.fork_locked(&sibling(ns, parent), ns, infra).await
    }

    /// Says why [`fork`](Self::fork) would refuse, if it would, before
    /// anything is done to make way for it: before the sessions that use the
    /// namespace are stopped.
    pub async fn check_fork(
        &self,
        parent: &str,
        ns: &ClusterId,
        infra: &InfraManager,
        replace: bool,
    ) -> Result<(), Error> {
        let ns = &sibling(ns, &ns.namespace);
        if parent == ns.namespace {
            return Err(Error::Itself);
        }
        let driver = infra.postgres();
        if !driver.forks_clusters() {
            return Err(Error::Unsupported);
        }
        if !self.has_data(&sibling(ns, parent), driver).await {
            return Err(Error::NothingToFork(parent.to_string()));
        }
        if !replace && self.has_data(ns, driver).await {
            return Err(Error::HasData(ns.namespace.clone()));
        }
        Ok(())
    }

    /// Removes what the namespace `ns` holds, Pub/Sub messages included, and
    /// records it with no parent, so that it stays empty rather than being
    /// forked on its next use. As for [`fork`](Self::fork), whatever uses it
    /// has to have stopped first.
    pub async fn empty(&self, ns: &ClusterId, infra: &InfraManager) -> Result<(), Error> {
        let ns = &sibling(ns, &ns.namespace);
        let key = key(ns);
        let _locked = self.lock(&key).await;
        self.check_unused(ns)?;
        self.remove_data(ns, infra).await?;
        self.record_unforked(&key)?;
        self.set_ready(&key, true);
        Ok(())
    }

    /// Removes the namespace `ns`: what it holds and its record, so that it is
    /// a new namespace if it is used again. Forks of it keep their data. As for
    /// [`fork`](Self::fork), whatever uses it has to have stopped first.
    pub async fn delete(&self, ns: &ClusterId, infra: &InfraManager) -> Result<(), Error> {
        let ns = &sibling(ns, &ns.namespace);
        let key = key(ns);
        let _locked = self.lock(&key).await;
        self.check_unused(ns)?;
        self.remove_data(ns, infra).await?;
        self.store.query(|conn| {
            conn.execute(
                "DELETE FROM infra_namespace WHERE app_key = ?1 AND name = ?2",
                rusqlite::params![key.0, key.1],
            )?;
            Ok(())
        })?;
        self.set_ready(&key, false);
        Ok(())
    }

    /// The namespaces of the app `app_key`: those recorded, and those with
    /// data that aren't yet. Sorted by name.
    pub fn list(&self, app_key: &str) -> Result<Vec<Listed>, StoreError> {
        let mut listed: BTreeMap<String, Listed> = self.store.query(|conn| {
            let mut stmt = conn.prepare(
                "SELECT name, parent, forked_at FROM infra_namespace \
                 WHERE app_key = ?1 AND state = 'ready'",
            )?;
            let rows = stmt
                .query_map([app_key], |row| {
                    Ok(Listed {
                        name: row.get(0)?,
                        parent: row.get(1)?,
                        forked_at_ms: row.get::<_, Option<i64>>(2)?.map(|ms| ms as u64),
                        recorded: true,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows.into_iter().map(|l| (l.name.clone(), l)).collect())
        })?;
        for name in self.places.on_disk(app_key) {
            listed.entry(name.clone()).or_insert(Listed {
                name,
                parent: None,
                forked_at_ms: None,
                recorded: false,
            });
        }
        Ok(listed.into_values().collect())
    }

    /// Cleans up after forks a daemon didn't finish, or couldn't clean up
    /// after when they failed: what each made is removed with `driver`, the
    /// native driver forks are made with, and its record deleted, so that the
    /// next use forks again. One that can't be removed is left seeding, to be
    /// tried again at the next start. For the daemon to call as it starts,
    /// before anything uses a namespace.
    pub async fn recover(&self, driver: &dyn Driver) {
        let seeding: Vec<Key> = match self.store.query(|conn| {
            let mut stmt =
                conn.prepare("SELECT app_key, name FROM infra_namespace WHERE state = 'seeding'")?;
            let rows = stmt
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<Result<Vec<Key>, _>>()?;
            Ok(rows)
        }) {
            Ok(seeding) => seeding,
            Err(err) => {
                tracing::warn!(error = %err, "could not look for namespaces left mid-fork");
                return;
            }
        };
        for (app_key, name) in seeding {
            let ns = ClusterId::with_namespace(app_key.clone(), name.clone(), ClusterType::Run);
            tracing::info!(app = %app_key, namespace = %name, "removing a namespace fork that did not finish");
            let mut removed = driver.destroy_cluster(&ns).await.map_err(|e| e.to_string());
            // A fork's ClickHouse server isn't started until it is ready: a
            // branch or a copy made only its directory.
            for dir in [
                self.places.redis(&ns),
                self.places.objects(&ns),
                self.places.clickhouse(&ns),
            ] {
                if let Err(err) = std::fs::remove_dir_all(&dir)
                    && err.kind() != std::io::ErrorKind::NotFound
                {
                    removed = Err(format!("remove {}: {err}", dir.display()));
                }
            }
            if let Err(err) = removed {
                tracing::warn!(app = %app_key, namespace = %name, error = %err, "could not remove an unfinished namespace fork");
                continue;
            }
            let deleted = self.store.query(|conn| {
                conn.execute(
                    "DELETE FROM infra_namespace WHERE app_key = ?1 AND name = ?2 \
                     AND state = 'seeding'",
                    rusqlite::params![app_key, name],
                )?;
                Ok(())
            });
            if let Err(err) = deleted {
                tracing::warn!(app = %app_key, namespace = %name, error = %err, "could not delete the record of an unfinished namespace fork");
            }
        }
    }

    /// What the namespace `ns` was forked from, if it was.
    pub fn parent(&self, ns: &ClusterId) -> Option<String> {
        let key = key(ns);
        self.store
            .query(|conn| {
                super::store::opt(conn.query_row(
                    "SELECT parent FROM infra_namespace \
                     WHERE app_key = ?1 AND name = ?2 AND state = 'ready'",
                    rusqlite::params![key.0, key.1],
                    |row| row.get::<_, Option<String>>(0),
                ))
            })
            .ok()
            .flatten()
            .flatten()
    }

    /// The namespace's state as recorded, if it is.
    fn state(&self, key: &Key) -> Result<Option<String>, StoreError> {
        self.store.query(|conn| {
            super::store::opt(conn.query_row(
                "SELECT state FROM infra_namespace WHERE app_key = ?1 AND name = ?2",
                rusqlite::params![key.0, key.1],
                |row| row.get(0),
            ))
        })
    }

    /// Records the namespace as ready, forked from nothing.
    fn record_unforked(&self, key: &Key) -> Result<(), StoreError> {
        self.store.query(|conn| {
            conn.execute(
                "INSERT INTO infra_namespace (app_key, name, parent, state, created_at, forked_at) \
                 VALUES (?1, ?2, NULL, 'ready', ?3, NULL) \
                 ON CONFLICT (app_key, name) DO UPDATE \
                 SET parent = NULL, state = 'ready', forked_at = NULL",
                rusqlite::params![key.0, key.1, now_ms() as i64],
            )?;
            Ok(())
        })
    }

    /// Whether the namespace has data a fork copies: a Postgres cluster, a
    /// Redis store with something in it, or a bucket. An answer that can't be
    /// had is yes, so that a namespace is never forked over.
    async fn has_data(&self, ns: &ClusterId, driver: &Arc<dyn Driver>) -> bool {
        let postgres = driver.has_data(ns).await.unwrap_or(true);
        let redis =
            std::fs::read_dir(self.places.redis(ns)).is_ok_and(|mut dir| dir.next().is_some());
        let objects = FileStore::new(self.places.objects(ns))
            .buckets()
            .await
            .map_or(true, |buckets| !buckets.is_empty());
        let clickhouse = std::fs::read_dir(
            self.places
                .clickhouse
                .join(data_dir_name(&ns.name))
                .join(data_dir_name(&ns.namespace)),
        )
        .is_ok_and(|mut dir| dir.next().is_some());
        postgres || redis || objects || clickhouse
    }

    /// Forks `ns` from `parent`, with `ns`'s lock held and nothing of its data
    /// in the way. See the module docs.
    async fn fork_locked(
        &self,
        parent: &ClusterId,
        ns: &ClusterId,
        infra: &InfraManager,
    ) -> Result<Forked, Error> {
        let key = key(ns);
        let started = Instant::now();
        self.store.query(|conn| {
            conn.execute(
                "INSERT INTO infra_namespace (app_key, name, parent, state, created_at, forked_at) \
                 VALUES (?1, ?2, ?3, 'seeding', ?4, NULL) \
                 ON CONFLICT (app_key, name) DO UPDATE \
                 SET parent = excluded.parent, state = 'seeding', forked_at = NULL",
                rusqlite::params![key.0, key.1, parent.namespace, now_ms() as i64],
            )?;
            Ok(())
        })?;
        self.set_ready(&key, false);

        match self.copy(parent, ns, infra).await {
            Ok((postgres, clickhouse, redis, buckets)) => {
                self.store.query(|conn| {
                    conn.execute(
                        "UPDATE infra_namespace SET state = 'ready', forked_at = ?3 \
                         WHERE app_key = ?1 AND name = ?2",
                        rusqlite::params![key.0, key.1, now_ms() as i64],
                    )?;
                    Ok(())
                })?;
                self.set_ready(&key, true);
                let forked = Forked {
                    parent: parent.namespace.clone(),
                    postgres,
                    clickhouse,
                    redis,
                    buckets,
                    took: started.elapsed(),
                };
                tracing::info!(app = %ns.name, namespace = %ns.namespace, "{forked}");
                Ok(forked)
            }
            Err(err) => {
                tracing::warn!(app = %ns.name, namespace = %ns.namespace, parent = %parent.namespace, error = %err, "forking the namespace failed");
                // Not left half forked: what was made goes, and the namespace
                // starts empty, without a parent, rather than being forked
                // again at every use.
                if let Err(cleanup) = self.remove_data(ns, infra).await {
                    tracing::warn!(app = %ns.name, namespace = %ns.namespace, error = %cleanup, "could not remove what the failed fork made");
                    // Still seeding, so that the daemon's next start removes
                    // it. Until then it is used as it is, rather than
                    // blocking whatever asked.
                    self.set_ready(&key, true);
                    return Err(Error::NotRemoved {
                        error: Box::new(err),
                        cleanup: Box::new(cleanup),
                    });
                }
                self.record_unforked(&key)?;
                self.set_ready(&key, true);
                Err(err)
            }
        }
    }

    /// Copies the parent's data into `ns`: Postgres first, as the slowest and
    /// the likeliest to fail, then ClickHouse, Redis, and the buckets.
    /// Reports what was copied.
    async fn copy(
        &self,
        parent: &ClusterId,
        ns: &ClusterId,
        infra: &InfraManager,
    ) -> Result<(bool, bool, bool, usize), Error> {
        let driver = infra.postgres();
        let failed =
            |what: &str, err: &dyn std::fmt::Display| Error::Failed(format!("{what}: {err}"));

        let has_cluster = driver
            .cluster_status(parent)
            .await
            .map_err(|e| failed("look at the parent's Postgres cluster", &e))?
            .status
            != Status::NotFound;
        if has_cluster {
            // Held, so that it isn't stopped for being idle mid-branch.
            let _held = infra.hold_postgres_cluster(parent);
            let status = infra
                .ensure_postgres_cluster(&CreateParams::new(parent.clone()))
                .await
                .map_err(|e| failed("start the parent's Postgres cluster", &e))?;
            let conn = status.config.ok_or_else(|| {
                Error::Failed("the parent's Postgres cluster isn't running".into())
            })?;
            driver
                .fork_cluster(&conn, ns)
                .await
                .map_err(|e| failed("fork the Postgres cluster", &e))?;
        }

        // ClickHouse: the parent's server, branched while it runs where it
        // can (`SYSTEM BRANCH`, Encore's build of ClickHouse), else its
        // directory copied while it is stopped. Whatever uses either next
        // starts it again.
        let clickhouse_driver = infra.clickhouse();
        let from = clickhouse_driver.dir(parent);
        let clickhouse = clickhouse_driver.has_data(parent);
        if clickhouse {
            use crate::daemon::infra::clickhouse::{self, servers::ClickHouseServers};
            let servers = ClickHouseServers::global();
            // Not mid-change: a database half migrated would be forked so.
            let _quiet = servers.quiesce(parent).await;
            let to = clickhouse_driver.dir(ns);
            let branchable = servers
                .running(parent)
                .filter(|server| server.clones && clickhouse_driver.kind() == "native");
            let mut branched = false;
            if let Some(server) = branchable {
                // Held, so that it isn't stopped for being idle mid-branch.
                let _held = servers.hold(parent);
                match clickhouse::branch_server(&server, &to).await {
                    Ok(took) => {
                        tracing::info!(app = %ns.name, namespace = %ns.namespace, took_ms = took.as_millis() as u64, "branched the ClickHouse server");
                        branched = true;
                    }
                    Err(err) => {
                        tracing::warn!(app = %ns.name, error = %err, "could not branch the ClickHouse server; copying it stopped instead");
                        let _ = std::fs::remove_dir_all(&to);
                    }
                }
            }
            if !branched {
                // Kept stopped until it is copied: a query from the parent's
                // session meanwhile waits, rather than starting it again in
                // the directory being copied.
                let Some(_stopped) = servers
                    .stop_and_keep(parent)
                    .await
                    .map_err(|e| failed("stop the parent's ClickHouse server", &e))?
                else {
                    return Err(Error::InUse {
                        namespace: parent.namespace.clone(),
                        what: "its ClickHouse server is in use".into(),
                    });
                };
                tokio::task::spawn_blocking(move || clickhouse::copy_server_dir(&from, &to))
                    .await
                    .map_err(|e| failed("fork the ClickHouse server", &e))?
                    .map_err(|e| failed("fork the ClickHouse server", &e))?;
            }
        }

        let redis = self
            .redis
            .checkpoint(
                &self.places.redis(parent),
                &self.places.redis(ns),
                infra.redis_max_memory(),
            )
            .await
            .map_err(|e| failed("fork the Redis store", &e))?;

        let from = FileStore::new(self.places.objects(parent));
        let into = FileStore::new(self.places.objects(ns));
        let buckets = from
            .buckets()
            .await
            .map_err(|e| failed("list the parent's buckets", &e))?;
        for bucket in &buckets {
            from.fork_bucket(bucket, &into, bucket)
                .await
                .map_err(|e| failed(&format!("fork bucket {bucket}"), &e))?;
        }
        Ok((has_cluster, clickhouse, redis, buckets.len()))
    }

    /// Removes what the namespace holds: its Postgres cluster, Redis store,
    /// objects and Pub/Sub broker. Its telemetry store is the checkout's
    /// history, and is kept.
    async fn remove_data(&self, ns: &ClusterId, infra: &InfraManager) -> Result<(), Error> {
        let in_use = |what: &str| Error::InUse {
            namespace: ns.namespace.clone(),
            what: what.to_string(),
        };
        let failed =
            |what: &str, err: &dyn std::fmt::Display| Error::Failed(format!("{what}: {err}"));

        let driver = infra.postgres();
        let has_cluster = driver
            .has_data(ns)
            .await
            .map_err(|e| failed("look at the Postgres cluster", &e))?;
        if has_cluster {
            match infra
                .stop_postgres_cluster(ns)
                .await
                .map_err(|e| failed("stop the Postgres cluster", &e))?
            {
                StopOutcome::InUse => {
                    return Err(in_use("something has a connection to its Postgres cluster"));
                }
                StopOutcome::External => {
                    return Err(failed(
                        "remove the Postgres cluster",
                        &"it is an external one, not Encore's to remove",
                    ));
                }
                StopOutcome::Stopped => {}
            }
            driver
                .destroy_cluster(ns)
                .await
                .map_err(|e| failed("remove the Postgres cluster", &e))?;
        }

        {
            use crate::daemon::infra::clickhouse::servers::{ClickHouseServers, StopOutcome};
            match ClickHouseServers::global()
                .stop_now(ns)
                .await
                .map_err(|e| failed("stop the ClickHouse server", &e))?
            {
                StopOutcome::InUse => {
                    return Err(in_use("something is using its ClickHouse server"));
                }
                StopOutcome::Stopped => {}
            }
            infra
                .clickhouse()
                .destroy(ns)
                .await
                .map_err(|e| failed("remove the ClickHouse server", &e))?;
        }

        self.redis
            .remove(&self.places.redis(ns))
            .await
            .map_err(|err| match err {
                RemoveError::InUse => in_use("its Redis server is running"),
                RemoveError::Io(err) => failed("remove the Redis store", &err),
            })?;

        let remove = |dir: PathBuf| match std::fs::remove_dir_all(&dir) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                Err(failed(&format!("remove {}", dir.display()), &err))
            }
            _ => Ok(()),
        };
        remove(self.places.objects(ns))?;
        let pubsub = self.places.pubsub(ns);
        super::infra::pubsub::close(&pubsub).await;
        remove(pubsub)?;
        Ok(())
    }
}

static INSTALLED: OnceLock<Arc<Namespaces>> = OnceLock::new();

/// Makes `namespaces` the process's: the one [`ready`] asks. Once.
pub fn install(namespaces: Arc<Namespaces>) {
    let _ = INSTALLED.set(namespaces);
}

/// The process's namespaces, if it has installed them: the daemon's.
pub fn installed() -> Option<&'static Arc<Namespaces>> {
    INSTALLED.get()
}

/// Makes sure the namespace `ns` of the app at `app_root` is ready to use —
/// recorded, and forked if it is new — before its data is reached: see [the
/// gate](self#the-gate). Returns what the developer should be told, if
/// anything (see [`FirstUse::notice`]). Does nothing in a process that has
/// installed no namespaces.
pub async fn ready(app_root: &Path, ns: &ClusterId) -> Option<FirstUse> {
    gate(app_root, ns, false).await.0
}

/// [`ready`], for a run: with a [`Use`] of the namespace, which the run holds
/// for as long as it runs. `None` for the use in a process that has installed
/// no namespaces.
pub async fn enter(app_root: &Path, ns: &ClusterId) -> (Option<FirstUse>, Option<Use>) {
    gate(app_root, ns, true).await
}

async fn gate(app_root: &Path, ns: &ClusterId, hold: bool) -> (Option<FirstUse>, Option<Use>) {
    let Some(namespaces) = installed() else {
        return (None, None);
    };
    let ns = &sibling(ns, &ns.namespace);
    let key = key(ns);
    // Waits out a fork, empty or delete under way.
    let _locked = namespaces.lock(&key).await;
    let mut first = None;
    if !namespaces.is_ready(&key) {
        match infra_for(app_root) {
            Ok((infra, fork)) => first = namespaces.ready_locked(ns, &infra, fork).await,
            Err(err) => {
                tracing::warn!(app_root = %app_root.display(), error = %err, "could not load the app's settings; using its namespace as it is");
            }
        }
    }
    (first, hold.then(|| namespaces.hold(&key)))
}

/// The infrastructure the app at `app_root` is set to use, and whether its
/// namespaces are to be forked (`namespaces.fork`), from its settings.
pub fn infra_for(app_root: &Path) -> Result<(InfraManager, bool), String> {
    let settings = encore_lib::settings::ResolvedSettings::for_app(app_root)
        .map_err(|e| format!("load app config: {e}"))?;
    let driver = settings
        .postgres_driver()
        .map_err(|e| format!("postgres driver config: {e}"))?;
    let redis_max_memory = settings.redis_max_memory().map_err(|e| e.to_string())?;
    let fork = settings
        .namespaces_fork()
        .map_err(|e| format!("namespaces.fork: {e}"))?;
    let clickhouse = settings.clickhouse_driver().map_err(|e| e.to_string())?;
    let infra = InfraManager::from_config(&driver)
        .with_redis_max_memory(redis_max_memory)
        .with_clickhouse_driver(clickhouse);
    Ok((infra, fork))
}

/// [`ready`], for a caller with no one to tell what it did but the log.
pub async fn ready_quietly(app_root: &Path, ns: &ClusterId) {
    if let Some(first) = ready(app_root, ns).await {
        tracing::info!(app_root = %app_root.display(), "{}", first.notice(&ns.namespace));
    }
}

#[cfg(test)]
mod tests;
