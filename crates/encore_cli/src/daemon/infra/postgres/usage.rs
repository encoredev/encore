//! Which local clusters are in use, so that one nothing uses can be stopped.
//!
//! A local Postgres cluster costs memory for as long as it runs, and an app
//! that is open is not necessarily an app whose database anything is talking
//! to. So a cluster is stopped once nothing has used it for a while, and
//! started again by whatever next needs it — the same lazy start that brought
//! it up the first time.
//!
//! "In use" has to cover everything that can have a connection open, and those
//! are several parts of the daemon that know nothing of each other: an app's
//! run (its services connect through the run's database proxy), `encore postgres
//! shell` and friends (the daemon-wide proxy), an `encore exec` session. Each
//! takes a [`Hold`] for as long as it has a connection, here, in one place; a
//! cluster with no hold on it is idle from the moment the last was released,
//! or from when it was last made sure of ([`ClusterUsage::used`]).
//!
//! A cluster is known here by its id and the kind of driver that runs it
//! ([`Driver::kind`]): an app whose driver is changed while a session of it is
//! open has a cluster of each kind under one id, the old one held by what still
//! uses it, and each is stopped with its own driver.
//!
//! Only a cluster backing a running app is ever stopped. Stopping keeps its
//! data — it is `docker stop`, not `docker rm` — and a driver that cannot stop
//! a cluster (an external Postgres is not the daemon's to stop) is left alone.
//!
//! Starting and stopping a cluster are serialized here too, one cluster at a
//! time. A driver looks at a cluster's state and then acts on it, so two at
//! once act on what has since changed: the connections that find a stopped
//! cluster together each start it, and two `docker run`s of one container
//! leave one failing on the name.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use tokio::sync::broadcast;

use super::{ClusterId, ClusterStatus, ClusterType, CreateParams, Driver, Error};

/// How long a cluster nothing has a connection to is left running.
/// Overridable (in seconds) with `ENCORE_POSTGRES_IDLE_SECS`.
pub const CLUSTER_IDLE: Duration = Duration::from_secs(30 * 60);

/// The idle time in effect: [`CLUSTER_IDLE`], or the override.
pub fn cluster_idle() -> Duration {
    std::env::var("ENCORE_POSTGRES_IDLE_SECS")
        .ok()
        .and_then(|secs| secs.parse().ok())
        .map_or(CLUSTER_IDLE, Duration::from_secs)
}

/// A cluster as the usage record knows it: see the module docs.
type Key = (ClusterId, &'static str);

fn key(id: &ClusterId, driver: &Arc<dyn Driver>) -> Key {
    (id.clone(), driver.kind())
}

struct Entry {
    /// How many holds are out.
    holds: usize,
    /// When the cluster was last made sure of, or a hold on it last released.
    last_used: Instant,
    /// What stops it.
    driver: Arc<dyn Driver>,
}

/// See the module docs.
pub struct ClusterUsage {
    clusters: Mutex<HashMap<Key, Entry>>,
    /// Announces each cluster that has been stopped, so that whoever cached
    /// how to reach it knows to make sure of it again.
    stopped: broadcast::Sender<ClusterId>,
    /// Held while a cluster is started or stopped: see the module docs.
    lifecycle: Mutex<HashMap<ClusterId, Arc<tokio::sync::Mutex<()>>>>,
}

/// A claim on a cluster: while it lives, the cluster is in use.
pub struct Hold {
    usage: Arc<ClusterUsage>,
    key: Key,
}

impl Drop for Hold {
    fn drop(&mut self) {
        let mut clusters = self.usage.clusters.lock().expect("cluster usage poisoned");
        if let Some(entry) = clusters.get_mut(&self.key) {
            entry.holds = entry.holds.saturating_sub(1);
            entry.last_used = Instant::now();
        }
    }
}

impl ClusterUsage {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            clusters: Mutex::new(HashMap::new()),
            stopped: broadcast::Sender::new(16),
            lifecycle: Mutex::new(HashMap::new()),
        })
    }

    /// Waits until nothing else is starting or stopping the cluster `id`,
    /// and keeps it that way for as long as the guard lives.
    async fn lifecycle(&self, id: &ClusterId) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = self
            .lifecycle
            .lock()
            .expect("cluster usage poisoned")
            .entry(id.clone())
            .or_default()
            .clone();
        lock.lock_owned().await
    }

    /// Makes sure the cluster exists and is running, creating or starting it
    /// with `driver` if it is not, and notes it as [`used`](Self::used). One
    /// start or stop of a cluster at a time: a caller that finds another
    /// starting it waits, and finds it running.
    pub async fn ensure(
        &self,
        params: &CreateParams,
        driver: &Arc<dyn Driver>,
    ) -> Result<ClusterStatus, Error> {
        let _starting = self.lifecycle(&params.cluster_id).await;
        let status = driver.create_cluster(params).await?;
        self.used(&params.cluster_id, driver);
        Ok(status)
    }

    /// The daemon's: every part of it that uses a cluster says so here.
    pub fn global() -> Arc<Self> {
        static GLOBAL: OnceLock<Arc<ClusterUsage>> = OnceLock::new();
        GLOBAL.get_or_init(Self::new).clone()
    }

    /// Notes that the cluster was just made sure of: it is not idle before
    /// the idle time has passed from now.
    pub fn used(&self, id: &ClusterId, driver: &Arc<dyn Driver>) {
        let mut clusters = self.clusters.lock().expect("cluster usage poisoned");
        let key = key(id, driver);
        match clusters.get_mut(&key) {
            Some(entry) => entry.last_used = Instant::now(),
            None => {
                clusters.insert(
                    key,
                    Entry {
                        holds: 0,
                        last_used: Instant::now(),
                        driver: driver.clone(),
                    },
                );
            }
        }
    }

    /// Claims the cluster for as long as the returned [`Hold`] lives.
    pub fn hold(self: &Arc<Self>, id: &ClusterId, driver: &Arc<dyn Driver>) -> Hold {
        let mut clusters = self.clusters.lock().expect("cluster usage poisoned");
        let key = key(id, driver);
        let entry = clusters.entry(key.clone()).or_insert_with(|| Entry {
            holds: 0,
            last_used: Instant::now(),
            driver: driver.clone(),
        });
        entry.holds += 1;
        entry.last_used = Instant::now();
        Hold {
            usage: self.clone(),
            key,
        }
    }

    /// Claims the cluster as [`hold`](Self::hold) does, if it has been made
    /// sure of since the daemon last stopped it; `None` if it may have been
    /// stopped. A cluster is forgotten here before the daemon stops it, so
    /// one that is still known is running as far as the daemon knows.
    pub fn hold_if_known(
        self: &Arc<Self>,
        id: &ClusterId,
        driver: &Arc<dyn Driver>,
    ) -> Option<Hold> {
        let mut clusters = self.clusters.lock().expect("cluster usage poisoned");
        let key = key(id, driver);
        let entry = clusters.get_mut(&key)?;
        entry.holds += 1;
        entry.last_used = Instant::now();
        Some(Hold {
            usage: self.clone(),
            key,
        })
    }

    /// Whether any cluster is held: something has a connection to it open.
    pub fn held(&self) -> bool {
        self.clusters
            .lock()
            .expect("cluster usage poisoned")
            .values()
            .any(|entry| entry.holds > 0)
    }

    /// Each cluster that is stopped, as it is.
    pub fn stopped(&self) -> broadcast::Receiver<ClusterId> {
        self.stopped.subscribe()
    }

    /// Says that a cluster was stopped, without stopping one: for a test of
    /// what hears of it.
    #[cfg(test)]
    pub fn announce_stopped(&self, id: &ClusterId) {
        let _ = self.stopped.send(id.clone());
    }

    /// Stops the clusters nothing has used for `idle`, returning the ones it
    /// stopped. A cluster of a kind that is not kept between uses (a test
    /// cluster has its own, shorter life) is not this function's to stop.
    pub async fn stop_idle(&self, idle: Duration) -> Vec<ClusterId> {
        let due: Vec<(Key, Arc<dyn Driver>)> = {
            let mut clusters = self.clusters.lock().expect("cluster usage poisoned");
            let due: Vec<Key> = clusters
                .iter()
                .filter(|((id, _), entry)| {
                    id.typ == ClusterType::Run
                        && entry.holds == 0
                        && entry.last_used.elapsed() >= idle
                })
                .map(|(key, _)| key.clone())
                .collect();
            // Forgotten before it is stopped: whatever uses it next starts
            // counting afresh, and is not mistaken for idle halfway through.
            due.into_iter()
                .filter_map(|key| {
                    let entry = clusters.remove(&key)?;
                    Some((key, entry.driver))
                })
                .collect()
        };

        let mut stopped = Vec::new();
        for (key, driver) in due {
            let id = key.0.clone();
            let _stopping = self.lifecycle(&id).await;
            // Used again in the moment since, or being started again until
            // the lock was ours: leave it be.
            if self
                .clusters
                .lock()
                .expect("cluster usage poisoned")
                .contains_key(&key)
            {
                continue;
            }
            match driver.stop_cluster(&id).await {
                Ok(()) => {
                    tracing::info!(app = %id.name, namespace = %id.namespace, "stopped idle postgres cluster");
                    // Nobody listening is not an error.
                    let _ = self.stopped.send(id.clone());
                    stopped.push(id);
                }
                // Not the daemon's to stop: it stays up, and is not asked
                // about again until something next uses it.
                Err(Error::Unsupported) => {}
                Err(err) => {
                    tracing::warn!(app = %id.name, error = %err, "could not stop idle postgres cluster")
                }
            }
        }
        stopped
    }
}

/// What became of a cluster [`ClusterUsage::stop_now`] was asked to stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopOutcome {
    /// It is stopped, its data kept.
    Stopped,
    /// Something still holds it: it was left running.
    InUse,
    /// Not the daemon's to stop: an external Postgres.
    External,
}

impl ClusterUsage {
    /// Stops the cluster `id` now rather than once it is idle, unless
    /// something still holds it: for a session that was asked to stop, whose
    /// cluster would otherwise run on for the next one. Stopping keeps its
    /// data, and a cluster that is not running is stopped all the same.
    pub async fn stop_now(
        &self,
        id: &ClusterId,
        driver: &Arc<dyn Driver>,
    ) -> Result<StopOutcome, Error> {
        let _stopping = self.lifecycle(id).await;
        {
            let mut clusters = self.clusters.lock().expect("cluster usage poisoned");
            let key = key(id, driver);
            if clusters.get(&key).is_some_and(|entry| entry.holds > 0) {
                return Ok(StopOutcome::InUse);
            }
            // Forgotten before it is stopped, as an idle one is.
            clusters.remove(&key);
        }
        match driver.stop_cluster(id).await {
            Ok(()) => {
                tracing::info!(app = %id.name, namespace = %id.namespace, "stopped postgres cluster");
                let _ = self.stopped.send(id.clone());
                Ok(StopOutcome::Stopped)
            }
            Err(Error::Unsupported) => Ok(StopOutcome::External),
            Err(err) => Err(err),
        }
    }
}

/// Stops idle clusters for as long as the daemon runs.
pub async fn reap(usage: Arc<ClusterUsage>, cancel: tokio_util::sync::CancellationToken) {
    let idle = cluster_idle();
    let check = (idle / 4).clamp(Duration::from_millis(100), Duration::from_secs(60));
    let mut ticker = tokio::time::interval(check);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = ticker.tick() => {}
        }
        usage.stop_idle(idle).await;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::daemon::infra::postgres::{ClusterStatus, CreateParams, DriverMeta, Result, Status};
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A driver that counts the times it is asked to stop a cluster.
    #[derive(Default)]
    pub(crate) struct Counting {
        stops: AtomicUsize,
        can_stop: bool,
        /// "counting" if not set.
        kind: Option<&'static str>,
    }

    #[async_trait]
    impl Driver for Counting {
        async fn create_cluster(&self, _params: &CreateParams) -> Result<ClusterStatus> {
            unimplemented!()
        }
        async fn cluster_status(&self, _id: &ClusterId) -> Result<ClusterStatus> {
            Ok(ClusterStatus {
                status: Status::Running,
                config: None,
            })
        }
        async fn can_destroy_cluster(&self, _id: &ClusterId) -> Result<()> {
            Ok(())
        }
        async fn destroy_cluster(&self, _id: &ClusterId) -> Result<()> {
            Ok(())
        }
        async fn stop_cluster(&self, _id: &ClusterId) -> Result<()> {
            if !self.can_stop {
                return Err(Error::Unsupported);
            }
            self.stops.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn check_requirements(&self) -> Result<()> {
            Ok(())
        }
        fn meta(&self) -> DriverMeta {
            DriverMeta {
                cluster_isolation: true,
            }
        }
        fn kind(&self) -> &'static str {
            self.kind.unwrap_or("counting")
        }
    }

    pub(crate) fn driver(can_stop: bool) -> (Arc<Counting>, Arc<dyn Driver>) {
        let counting = Arc::new(Counting {
            can_stop,
            ..Default::default()
        });
        (counting.clone(), counting)
    }

    const NO_TIME: Duration = Duration::ZERO;

    #[tokio::test]
    async fn a_cluster_is_held_if_known_only_until_it_is_stopped() {
        let usage = ClusterUsage::new();
        let (_, stopper) = driver(true);
        let id = ClusterId::new("shop", ClusterType::Run);
        // Never made sure of: it may not be running.
        assert!(usage.hold_if_known(&id, &stopper).is_none());

        usage.used(&id, &stopper);
        let hold = usage.hold_if_known(&id, &stopper).expect("made sure of");
        // Held, it is not stopped as idle.
        assert!(usage.stop_idle(NO_TIME).await.is_empty());
        drop(hold);

        // Stopped, it is not known until it is made sure of again.
        assert_eq!(usage.stop_idle(NO_TIME).await, std::slice::from_ref(&id));
        assert!(usage.hold_if_known(&id, &stopper).is_none());
        usage.used(&id, &stopper);
        assert!(usage.hold_if_known(&id, &stopper).is_some());
    }

    #[tokio::test]
    async fn a_cluster_is_stopped_on_demand_unless_it_is_held() {
        let usage = ClusterUsage::new();
        let (counting, stopper) = driver(true);
        let id = ClusterId::new("shop", ClusterType::Run);
        let mut stopped = usage.stopped();

        let hold = usage.hold(&id, &stopper);
        assert_eq!(
            usage.stop_now(&id, &stopper).await.unwrap(),
            StopOutcome::InUse
        );
        assert_eq!(counting.stops.load(Ordering::SeqCst), 0);

        drop(hold);
        assert_eq!(
            usage.stop_now(&id, &stopper).await.unwrap(),
            StopOutcome::Stopped
        );
        assert_eq!(counting.stops.load(Ordering::SeqCst), 1);
        assert_eq!(stopped.recv().await.unwrap(), id);
        // Forgotten: idleness does not stop it again.
        assert!(usage.stop_idle(NO_TIME).await.is_empty());

        // One the daemon never saw is stopped too: a session's cluster may be
        // left from before the daemon started.
        let other = ClusterId::new("blog", ClusterType::Run);
        assert_eq!(
            usage.stop_now(&other, &stopper).await.unwrap(),
            StopOutcome::Stopped
        );

        // An external Postgres is not the daemon's to stop.
        let (_, external) = driver(false);
        assert_eq!(
            usage.stop_now(&id, &external).await.unwrap(),
            StopOutcome::External
        );
    }

    /// An app whose driver changed while a session of it was open has a
    /// cluster of each driver under one id: each is held, and stopped, as its
    /// own, with its own driver.
    #[tokio::test]
    async fn a_cluster_of_each_driver_is_kept_apart() {
        let usage = ClusterUsage::new();
        let kind = |kind| {
            let counting = Arc::new(Counting {
                can_stop: true,
                kind: Some(kind),
                ..Default::default()
            });
            (counting.clone(), counting as Arc<dyn Driver>)
        };
        let ((docker, old), (native, new)) = (kind("docker"), kind("native"));
        let id = ClusterId::new("shop", ClusterType::Run);

        // The session that is still open holds the old driver's.
        let hold = usage.hold(&id, &old);
        usage.used(&id, &new);
        assert!(usage.hold_if_known(&id, &new).is_some());
        assert_eq!(usage.stop_idle(NO_TIME).await, std::slice::from_ref(&id));
        assert_eq!(native.stops.load(Ordering::SeqCst), 1);
        assert_eq!(docker.stops.load(Ordering::SeqCst), 0);
        // The new one stopped, the old is still known, and in use.
        assert!(usage.hold_if_known(&id, &new).is_none());
        assert_eq!(usage.stop_now(&id, &old).await.unwrap(), StopOutcome::InUse);

        // Released, it is stopped with its own driver.
        drop(hold);
        assert_eq!(usage.stop_idle(NO_TIME).await, std::slice::from_ref(&id));
        assert_eq!(docker.stops.load(Ordering::SeqCst), 1);
        assert_eq!(native.stops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_cluster_nothing_uses_is_stopped_and_said_to_be() {
        let usage = ClusterUsage::new();
        let (counting, driver) = driver(true);
        let id = ClusterId::new("shop", ClusterType::Run);
        let mut stopped = usage.stopped();

        usage.used(&id, &driver);
        // Not yet idle for long enough.
        assert!(usage.stop_idle(Duration::from_secs(60)).await.is_empty());
        assert_eq!(usage.stop_idle(NO_TIME).await, std::slice::from_ref(&id));
        assert_eq!(counting.stops.load(Ordering::SeqCst), 1);
        assert_eq!(stopped.recv().await.unwrap(), id);
        // Stopped, it is not stopped again until something uses it.
        assert!(usage.stop_idle(NO_TIME).await.is_empty());
        assert_eq!(counting.stops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_cluster_with_a_connection_open_is_in_use() {
        let usage = ClusterUsage::new();
        let (counting, driver) = driver(true);
        let id = ClusterId::new("shop", ClusterType::Run);

        let first = usage.hold(&id, &driver);
        let second = usage.hold(&id, &driver);
        assert!(usage.stop_idle(NO_TIME).await.is_empty());
        drop(first);
        // One connection is as much use as two.
        assert!(usage.stop_idle(NO_TIME).await.is_empty());
        drop(second);
        // The idle time counts from when the last was released.
        assert!(usage.stop_idle(Duration::from_secs(60)).await.is_empty());
        assert_eq!(usage.stop_idle(NO_TIME).await.len(), 1);
        assert_eq!(counting.stops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_cluster_is_held_while_a_connection_to_it_is_open() {
        let usage = ClusterUsage::new();
        let (_, driver) = driver(true);
        let id = ClusterId::new("shop", ClusterType::Run);
        // Made sure of, but nothing has a connection open.
        usage.used(&id, &driver);
        assert!(!usage.held());
        let hold = usage.hold(&id, &driver);
        assert!(usage.held());
        drop(hold);
        assert!(!usage.held());
    }

    #[tokio::test]
    async fn only_a_running_apps_cluster_is_stopped() {
        let usage = ClusterUsage::new();
        let (counting, driver) = driver(true);
        usage.used(&ClusterId::new("shop", ClusterType::Test), &driver);
        usage.used(&ClusterId::new("shop", ClusterType::Shadow), &driver);
        assert!(usage.stop_idle(NO_TIME).await.is_empty());
        assert_eq!(counting.stops.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_cluster_the_driver_cannot_stop_is_left_alone() {
        let usage = ClusterUsage::new();
        let (_counting, driver) = driver(false);
        let id = ClusterId::new("shop", ClusterType::Run);
        let mut stopped = usage.stopped();
        usage.used(&id, &driver);
        assert!(usage.stop_idle(NO_TIME).await.is_empty());
        assert!(stopped.try_recv().is_err());
    }

    /// A driver that takes a while over each start and stop, and counts how
    /// many it was in at once.
    #[derive(Default)]
    struct Slow {
        in_flight: AtomicUsize,
        most_at_once: AtomicUsize,
        starts: AtomicUsize,
    }

    impl Slow {
        async fn act(&self) {
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.most_at_once.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(20)).await;
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
        }
    }

    #[async_trait]
    impl Driver for Slow {
        async fn create_cluster(&self, _params: &CreateParams) -> Result<ClusterStatus> {
            self.starts.fetch_add(1, Ordering::SeqCst);
            self.act().await;
            Ok(ClusterStatus {
                status: Status::Running,
                config: None,
            })
        }
        async fn cluster_status(&self, _id: &ClusterId) -> Result<ClusterStatus> {
            unimplemented!()
        }
        async fn can_destroy_cluster(&self, _id: &ClusterId) -> Result<()> {
            Ok(())
        }
        async fn destroy_cluster(&self, _id: &ClusterId) -> Result<()> {
            Ok(())
        }
        async fn stop_cluster(&self, _id: &ClusterId) -> Result<()> {
            self.act().await;
            Ok(())
        }
        async fn check_requirements(&self) -> Result<()> {
            Ok(())
        }
        fn meta(&self) -> DriverMeta {
            DriverMeta {
                cluster_isolation: true,
            }
        }
        fn kind(&self) -> &'static str {
            "slow"
        }
    }

    /// The connections that find a stopped cluster together each make sure
    /// of it, and the driver starts it one of them at a time.
    #[tokio::test]
    async fn a_cluster_is_started_by_one_caller_at_a_time() {
        let usage = ClusterUsage::new();
        let slow = Arc::new(Slow::default());
        let driver: Arc<dyn Driver> = slow.clone();
        let id = ClusterId::new("shop", ClusterType::Run);

        let mut starts = tokio::task::JoinSet::new();
        for _ in 0..4 {
            let (usage, driver, id) = (usage.clone(), driver.clone(), id.clone());
            starts.spawn(async move { usage.ensure(&CreateParams::new(id), &driver).await });
        }
        while let Some(started) = starts.join_next().await {
            started.unwrap().unwrap();
        }
        assert_eq!(slow.starts.load(Ordering::SeqCst), 4);
        assert_eq!(slow.most_at_once.load(Ordering::SeqCst), 1);
        assert!(usage.hold_if_known(&id, &driver).is_some());

        // Other clusters are no reason to wait.
        let shop = CreateParams::new(id.clone());
        let blog = CreateParams::new(ClusterId::new("blog", ClusterType::Run));
        let (shop, blog) = tokio::join!(usage.ensure(&shop, &driver), usage.ensure(&blog, &driver));
        shop.unwrap();
        blog.unwrap();
        assert_eq!(slow.most_at_once.load(Ordering::SeqCst), 2);
    }

    /// A cluster being stopped is not started until it has been, nor the
    /// other way round.
    #[tokio::test]
    async fn a_cluster_is_not_started_while_it_is_stopped() {
        let usage = ClusterUsage::new();
        let slow = Arc::new(Slow::default());
        let driver: Arc<dyn Driver> = slow.clone();
        let id = ClusterId::new("shop", ClusterType::Run);
        usage.used(&id, &driver);

        let params = CreateParams::new(id.clone());
        let (idle, started, stopped) = tokio::join!(
            usage.stop_idle(NO_TIME),
            usage.ensure(&params, &driver),
            usage.stop_now(&id, &driver),
        );
        assert_eq!(idle, std::slice::from_ref(&id));
        started.unwrap();
        assert_eq!(stopped.unwrap(), StopOutcome::Stopped);
        assert_eq!(slow.most_at_once.load(Ordering::SeqCst), 1);
    }
}
