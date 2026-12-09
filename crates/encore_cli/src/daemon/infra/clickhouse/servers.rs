//! The local ClickHouse servers the daemon runs, and which are in use.
//!
//! Every part of the daemon that needs a server comes here for it: a
//! session's proxy and its database units, `encore test` and `encore exec`
//! streams, the explorer. [`ClickHouseServers::ensure`] starts the server of
//! an app and namespace, or returns the one running; one start or stop of a
//! server at a time.
//!
//! A server is in use while something [holds](ClickHouseServers::hold) it, and
//! was used when it was last made sure of or [noted as used](ClickHouseServers::used)
//! (the proxy notes each request). One nothing has used for
//! [`idle_time`](super::idle_time) is stopped ([`reap`]), keeping its data,
//! and started again by whatever needs it next. Each server that is stopped
//! is announced ([`ClickHouseServers::stopped`]), so that whoever cached how to
//! reach it makes sure of it again.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use tokio::sync::broadcast;

use super::{Driver, Result, Server, Started};
use crate::daemon::infra::postgres::ClusterId;

struct Entry {
    started: Started,
    driver: Arc<dyn Driver>,
    holds: usize,
    last_used: Instant,
    /// Which start of the server it is: a hold counts only on the one it
    /// was taken on, not on one started after that one was forgotten.
    generation: u64,
}

/// Each entry's [`Entry::generation`], across the daemon.
fn next_generation() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// See the module docs.
pub struct ClickHouseServers {
    servers: Mutex<HashMap<ClusterId, Entry>>,
    /// Held while a server is started or stopped.
    lifecycle: Mutex<HashMap<ClusterId, Arc<tokio::sync::Mutex<()>>>>,
    /// Held, shared, while a database of the server is changed, and alone
    /// while the server is forked: see [`changing`](Self::changing).
    changes: Mutex<HashMap<ClusterId, Arc<tokio::sync::RwLock<()>>>>,
    stopped: broadcast::Sender<ClusterId>,
}

/// A claim on a server: while it lives, the server is in use.
pub struct Hold {
    servers: Arc<ClickHouseServers>,
    id: ClusterId,
    /// The [`Entry::generation`] it holds.
    generation: u64,
    /// Whether it is a use of the server: not when it was only looked at
    /// ([`ClickHouseServers::look`]).
    used: bool,
}

impl Drop for Hold {
    fn drop(&mut self) {
        let mut servers = self.servers.servers.lock().unwrap();
        if let Some(entry) = servers
            .get_mut(&self.id)
            .filter(|entry| entry.generation == self.generation)
        {
            entry.holds = entry.holds.saturating_sub(1);
            if self.used {
                entry.last_used = Instant::now();
            }
        }
    }
}

/// A server [`ClickHouseServers::stop_and_keep`] stopped: while it lives,
/// nothing starts the server again.
pub struct KeptStopped {
    _stopping: tokio::sync::OwnedMutexGuard<()>,
}

/// What became of a server [`ClickHouseServers::stop_now`] was asked to stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopOutcome {
    /// It is stopped, or was not running.
    Stopped,
    /// Something holds it: it was left running.
    InUse,
}

impl ClickHouseServers {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            servers: Mutex::new(HashMap::new()),
            lifecycle: Mutex::new(HashMap::new()),
            changes: Mutex::new(HashMap::new()),
            stopped: broadcast::Sender::new(16),
        })
    }

    /// The daemon's.
    pub fn global() -> Arc<Self> {
        static GLOBAL: OnceLock<Arc<ClickHouseServers>> = OnceLock::new();
        GLOBAL.get_or_init(Self::new).clone()
    }

    async fn lifecycle(&self, id: &ClusterId) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = self
            .lifecycle
            .lock()
            .unwrap()
            .entry(id.clone())
            .or_default()
            .clone();
        lock.lock_owned().await
    }

    fn changes(&self, id: &ClusterId) -> Arc<tokio::sync::RwLock<()>> {
        self.changes
            .lock()
            .unwrap()
            .entry(id.clone())
            .or_default()
            .clone()
    }

    /// Held while a database of the server of `id` is created, dropped or
    /// migrated, which a fork of the server waits for ([`quiesce`](Self::quiesce)):
    /// ClickHouse changes a database statement by statement, so a fork made
    /// in between would hold it half changed. Changes don't wait for each
    /// other here; each database's do in `setup::lock_database`.
    pub async fn changing(&self, id: &ClusterId) -> tokio::sync::OwnedRwLockReadGuard<()> {
        self.changes(id).read_owned().await
    }

    /// Waits for the changes to the databases of the server of `id` to
    /// finish, and keeps new ones from starting while the guard lives: for
    /// a fork of the server.
    pub async fn quiesce(&self, id: &ClusterId) -> tokio::sync::OwnedRwLockWriteGuard<()> {
        self.changes(id).write_owned().await
    }

    /// The server of `id`, started with `driver` unless it runs, and noted
    /// as used. One of another kind of driver (the setting was changed) is
    /// stopped first.
    pub async fn ensure(&self, id: &ClusterId, driver: &Arc<dyn Driver>) -> Result<Server> {
        let _starting = self.lifecycle(id).await;
        let stale = {
            let mut servers = self.servers.lock().unwrap();
            match servers.get_mut(id) {
                Some(entry) => {
                    let driver_of = entry.driver.clone();
                    if driver_of.kind() == driver.kind() && driver_of.alive(&mut entry.started) {
                        entry.last_used = Instant::now();
                        return Ok(entry.started.server.clone());
                    }
                    servers.remove(id)
                }
                None => None,
            }
        };
        if let Some(stale) = stale {
            let _ = stale.driver.stop(id, stale.started).await;
            let _ = self.stopped.send(id.clone());
        }
        let mut started = driver.start(id).await?;
        started.server.clones = super::supports_cloning(&started.server).await;
        let server = started.server.clone();
        self.servers.lock().unwrap().insert(
            id.clone(),
            Entry {
                started,
                driver: driver.clone(),
                holds: 0,
                last_used: Instant::now(),
                generation: next_generation(),
            },
        );
        Ok(server)
    }

    /// The server of `id`, if the daemon runs it.
    pub fn running(&self, id: &ClusterId) -> Option<Server> {
        let servers = self.servers.lock().unwrap();
        servers.get(id).map(|entry| entry.started.server.clone())
    }

    /// Notes that the server of `id` was just used.
    pub fn used(&self, id: &ClusterId) {
        if let Some(entry) = self.servers.lock().unwrap().get_mut(id) {
            entry.last_used = Instant::now();
        }
    }

    /// Claims the server of `id` for as long as the hold lives, if the daemon
    /// runs it.
    pub fn hold(self: &Arc<Self>, id: &ClusterId) -> Option<Hold> {
        let mut servers = self.servers.lock().unwrap();
        let entry = servers.get_mut(id)?;
        entry.holds += 1;
        entry.last_used = Instant::now();
        Some(Hold {
            servers: self.clone(),
            id: id.clone(),
            generation: entry.generation,
            used: true,
        })
    }

    /// The server of `id`, if the daemon runs it, held so that it isn't
    /// stopped while it is looked at, but not as a use of it: looking, as
    /// the explorer's listings do, keeps no server from being stopped once
    /// it is idle.
    pub fn look(self: &Arc<Self>, id: &ClusterId) -> Option<(Server, Hold)> {
        let mut servers = self.servers.lock().unwrap();
        let entry = servers.get_mut(id)?;
        entry.holds += 1;
        Some((
            entry.started.server.clone(),
            Hold {
                servers: self.clone(),
                id: id.clone(),
                generation: entry.generation,
                used: false,
            },
        ))
    }

    /// Forgets the server of `id` if it stopped of its own accord (a request
    /// to it failed): the next [`ensure`](Self::ensure) starts it again. One
    /// that still runs is left be: the request failed alone, and forgetting
    /// the server would stop it under everything else that uses it.
    pub fn forget(&self, id: &ClusterId) {
        let forgotten = {
            let mut servers = self.servers.lock().unwrap();
            match servers.get_mut(id) {
                Some(entry) => {
                    let driver = entry.driver.clone();
                    !driver.alive(&mut entry.started) && servers.remove(id).is_some()
                }
                None => false,
            }
        };
        if forgotten {
            let _ = self.stopped.send(id.clone());
        }
    }

    /// Each server that is stopped, as it is.
    pub fn stopped(&self) -> broadcast::Receiver<ClusterId> {
        self.stopped.subscribe()
    }

    /// Stops the servers nothing has used for `idle`, returning them.
    pub async fn stop_idle(&self, idle: Duration) -> Vec<ClusterId> {
        let due: Vec<ClusterId> = self
            .servers
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, entry)| entry.holds == 0 && entry.last_used.elapsed() >= idle)
            .map(|(id, _)| id.clone())
            .collect();
        let mut stopped = Vec::new();
        for id in due {
            let _stopping = self.lifecycle(&id).await;
            // Used again meanwhile: left be.
            let entry = {
                let mut servers = self.servers.lock().unwrap();
                match servers.get(&id) {
                    Some(entry) if entry.holds == 0 && entry.last_used.elapsed() >= idle => {
                        servers.remove(&id)
                    }
                    _ => None,
                }
            };
            let Some(entry) = entry else {
                continue;
            };
            match entry.driver.stop(&id, entry.started).await {
                Ok(()) => {
                    tracing::info!(app = %id.name, namespace = %id.namespace, "stopped idle ClickHouse server");
                }
                Err(err) => {
                    tracing::warn!(app = %id.name, error = %err, "could not stop idle ClickHouse server");
                }
            }
            let _ = self.stopped.send(id.clone());
            stopped.push(id);
        }
        stopped
    }

    /// Stops the server of `id` now, unless something holds it: to remove
    /// its data.
    pub async fn stop_now(&self, id: &ClusterId) -> Result<StopOutcome> {
        Ok(match self.stop_and_keep(id).await? {
            Some(_) => StopOutcome::Stopped,
            None => StopOutcome::InUse,
        })
    }

    /// Stops the server of `id` now, as [`stop_now`](Self::stop_now) does,
    /// and keeps it stopped for as long as what it returns lives: to copy
    /// its directory, which a server started meanwhile would change under
    /// the copy. `None`: something holds it, and it was left running.
    pub async fn stop_and_keep(&self, id: &ClusterId) -> Result<Option<KeptStopped>> {
        let stopping = self.lifecycle(id).await;
        let entry = {
            let mut servers = self.servers.lock().unwrap();
            if servers.get(id).is_some_and(|entry| entry.holds > 0) {
                return Ok(None);
            }
            servers.remove(id)
        };
        if let Some(entry) = entry {
            entry.driver.stop(id, entry.started).await?;
            let _ = self.stopped.send(id.clone());
        }
        Ok(Some(KeptStopped {
            _stopping: stopping,
        }))
    }

    /// Stops every server: the daemon is shutting down, and its servers are
    /// its children.
    pub async fn stop_all(&self) {
        let entries: Vec<(ClusterId, Entry)> = self.servers.lock().unwrap().drain().collect();
        for (id, entry) in entries {
            if let Err(err) = entry.driver.stop(&id, entry.started).await {
                tracing::warn!(app = %id.name, error = %err, "could not stop ClickHouse server");
            }
        }
    }

    /// Notes a server as running without starting it: for tests.
    #[cfg(test)]
    pub(crate) fn insert(&self, id: &ClusterId, driver: &Arc<dyn Driver>, started: Started) {
        self.servers.lock().unwrap().insert(
            id.clone(),
            Entry {
                started,
                driver: driver.clone(),
                holds: 0,
                last_used: Instant::now(),
                generation: next_generation(),
            },
        );
    }
}

/// Stops idle servers for as long as the daemon runs.
pub async fn reap(servers: Arc<ClickHouseServers>, cancel: tokio_util::sync::CancellationToken) {
    let idle = super::idle_time();
    let check = (idle / 4).clamp(Duration::from_millis(100), Duration::from_secs(60));
    let mut ticker = tokio::time::interval(check);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = ticker.tick() => {}
        }
        servers.stop_idle(idle).await;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::daemon::infra::postgres::ClusterType;
    use async_trait::async_trait;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// A driver that pretends to run servers, counting starts and stops.
    /// Its servers run until it is told they `died`.
    #[derive(Default)]
    pub(crate) struct Fake {
        pub starts: AtomicUsize,
        pub stops: AtomicUsize,
        pub died: AtomicBool,
    }

    #[async_trait]
    impl Driver for Fake {
        async fn start(&self, _id: &ClusterId) -> Result<Started> {
            self.starts.fetch_add(1, Ordering::SeqCst);
            Ok(Started {
                server: Server {
                    http_port: 1,
                    tcp_port: 2,
                    password: "pw".into(),
                    driver: "fake",
                    clones: false,
                },
                child: None,
                pid: None,
                dir: None,
            })
        }
        async fn stop(&self, _id: &ClusterId, _started: Started) -> Result<()> {
            self.stops.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        fn alive(&self, _started: &mut Started) -> bool {
            !self.died.load(Ordering::SeqCst)
        }
        fn dir(&self, _id: &ClusterId) -> PathBuf {
            PathBuf::new()
        }
        fn describe(&self, _id: &ClusterId) -> String {
            "fake".into()
        }
        fn version(&self) -> Option<String> {
            None
        }
        fn kind(&self) -> &'static str {
            "fake"
        }
    }

    #[tokio::test]
    async fn a_server_is_started_once_and_stopped_when_idle_unless_held() {
        let servers = ClickHouseServers::new();
        let fake = Arc::new(Fake::default());
        let driver: Arc<dyn Driver> = fake.clone();
        let id = ClusterId::new("shop", ClusterType::Run);
        let mut stopped = servers.stopped();

        servers.ensure(&id, &driver).await.unwrap();
        servers.ensure(&id, &driver).await.unwrap();
        assert_eq!(fake.starts.load(Ordering::SeqCst), 1);

        let hold = servers.hold(&id).unwrap();
        assert!(servers.stop_idle(Duration::ZERO).await.is_empty());
        assert_eq!(servers.stop_now(&id).await.unwrap(), StopOutcome::InUse);
        drop(hold);

        assert_eq!(servers.stop_idle(Duration::ZERO).await, vec![id.clone()]);
        assert_eq!(fake.stops.load(Ordering::SeqCst), 1);
        assert_eq!(stopped.recv().await.unwrap(), id);
        assert!(servers.running(&id).is_none());

        // Started again by whatever needs it next.
        servers.ensure(&id, &driver).await.unwrap();
        assert_eq!(fake.starts.load(Ordering::SeqCst), 2);
    }

    /// A fork waits for the changes under way to a server's databases, and
    /// new ones wait for it; changes don't wait for each other here.
    #[tokio::test]
    async fn a_fork_waits_for_changes_and_changes_for_a_fork() {
        let servers = ClickHouseServers::new();
        let id = ClusterId::new("shop", ClusterType::Run);
        let first = servers.changing(&id).await;
        let _second = servers.changing(&id).await;
        let fork = {
            let servers = servers.clone();
            let id = id.clone();
            tokio::spawn(async move { servers.quiesce(&id).await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!fork.is_finished(), "forked mid-change");
        drop(first);
        drop(_second);
        let quiet = tokio::time::timeout(Duration::from_secs(5), fork)
            .await
            .expect("the fork waited past the changes")
            .unwrap();
        let change = {
            let servers = servers.clone();
            let id = id.clone();
            tokio::spawn(async move { servers.changing(&id).await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!change.is_finished(), "changed mid-fork");
        drop(quiet);
        tokio::time::timeout(Duration::from_secs(5), change)
            .await
            .expect("the change waited past the fork")
            .unwrap();
    }

    /// A hold on a server that was forgotten, and started again, is not a
    /// hold on the one started after it.
    #[tokio::test]
    async fn a_hold_on_a_forgotten_server_does_not_release_its_successor() {
        let servers = ClickHouseServers::new();
        let fake = Arc::new(Fake::default());
        let driver: Arc<dyn Driver> = fake.clone();
        let id = ClusterId::new("shop", ClusterType::Run);
        servers.ensure(&id, &driver).await.unwrap();
        let stale = servers.hold(&id).unwrap();
        fake.died.store(true, Ordering::SeqCst);
        servers.forget(&id);
        fake.died.store(false, Ordering::SeqCst);
        servers.ensure(&id, &driver).await.unwrap();
        let current = servers.hold(&id).unwrap();
        drop(stale);
        assert_eq!(servers.stop_now(&id).await.unwrap(), StopOutcome::InUse);
        drop(current);
        assert_eq!(servers.stop_now(&id).await.unwrap(), StopOutcome::Stopped);
    }

    /// A server looked at isn't stopped while it is, but looking isn't a
    /// use: it is idle as long as before.
    #[tokio::test]
    async fn looking_at_a_server_holds_it_without_using_it() {
        let servers = ClickHouseServers::new();
        let driver: Arc<dyn Driver> = Arc::new(Fake::default());
        let id = ClusterId::new("shop", ClusterType::Run);
        assert!(servers.look(&id).is_none());
        servers.ensure(&id, &driver).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        let (_, look) = servers.look(&id).unwrap();
        assert!(
            servers
                .stop_idle(Duration::from_millis(20))
                .await
                .is_empty()
        );
        drop(look);
        assert_eq!(
            servers.stop_idle(Duration::from_millis(20)).await,
            vec![id.clone()]
        );
    }
}
