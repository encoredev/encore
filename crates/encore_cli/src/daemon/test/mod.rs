//! The `encore test` test-mode orchestrator.
//!
//! Backs the [`TestOrchestration`](crate::daemon::pb) bidi-stream RPC. A test
//! process (the SDK core, embedded in `go test`/`vitest`/`pytest`) opens the
//! stream, sends a [`TestInit`](crate::daemon::pb::TestInit) carrying the app
//! ref, then lazily requests infrastructure resource *instances* as its tests
//! touch them. The daemon provisions each instance and returns how to reach it (a
//! `RuntimeConfig` delta), and tears it down when released or when the stream
//! ends.
//!
//! ## Test runs and instances
//!
//! All streams that observe the same parsed source (the same content
//! fingerprint, see [`SessionOutput::content_identity`]) form one **test run**,
//! tracked ref-counted in the [`TestRunRegistry`]. A run owns shared resources —
//! the databases it clones and the in-process GCS/NSQ/Redis emulators — created
//! once and reused across streams.
//!
//! ## The test cluster outlives its runs
//!
//! An app has one Postgres test cluster, which every run of it uses and which
//! is kept running for a while after the last one ends ([`CLUSTER_IDLE`]). What
//! is expensive to make is kept in it, named for what it was made from, so a
//! run only makes what changed:
//!
//! - a database's migrated **template**, named by a hash of its migration
//!   files: reused until they change;
//! - what a **fixture** saved, for the source fingerprint it was built from:
//!   reused by a run of the same source. Its databases are in the cluster; its
//!   buckets' objects are on disk beside the object-storage emulator's data,
//!   with a manifest of the whole fixture, written last, that makes it one.
//!
//! Each database carries a [`TestMark`] saying which of these it is — or which
//! run's it is, if it is a clone. A run starts by dropping the clones of runs
//! that are gone and the fixtures of sources nobody is testing; a template is
//! dropped when a newer one replaces it. A cluster shared with others (the
//! external driver) is not the daemon's to tidy: there a run makes its own
//! template and drops everything it made when it ends, as it always did.
//!
//! Each test gets its own **instance** of a logical resource, isolated cheaply:
//! a SQL database is cloned from the template (see [`ClonePool`]); a
//! bucket gets a per-instance key prefix; a pubsub topic/subscription gets a
//! per-instance name suffix; a cache cluster or Redis database gets a namespace
//! of the shared Redis server — its own keys and channels behind the one
//! listener. The test process holds the instance and routes its
//! own queries to it, so concurrent tests never collide.
//!
//! ## Warm database clones
//!
//! Nothing is provisioned until a test asks. The first request for a database
//! starts the cluster and migrates the template; from then on the run keeps a
//! few spare clones of it ready (a [`ClonePool`]), so a test that asks for the
//! database is handed one at once and the pool is topped up behind it. A
//! released instance is dropped, never reused: it holds a test's data.
//!
//! ## Fixtures
//!
//! A **fixture** is a saved state for tests to start from, in place of a
//! resource's initial one: the rows a setup inserted, say. A test runtime
//! acquires it by name; the first to ask is told to build it — it runs the
//! setup against instances of its own, then has them saved — while the others
//! wait for the outcome. From then on an instance created with the fixture's
//! name starts from what the fixture saved for that resource, cloned like any
//! other. A fixture outlives its run where the cluster does: see above — but
//! not one that saved a Redis namespace, which ends with the run's Redis
//! server: the next run builds that fixture again.
//!
//! [`SessionOutput::content_identity`]: encore_parser::SessionOutput::content_identity

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use encore_lib::runtimepb::RuntimeConfig;
use encore_lib::settings::ResolvedSettings;
use encore_parser::AppProto;
use encore_parser::ir::Severity;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, OnceCell};
use tokio_util::sync::CancellationToken;

use encore_infra_emu::{gcs, nsq, redis};

use super::infra::InfraManager;
use super::infra::postgres::claims::{AccessClaim, AccessClaims};
use super::infra::postgres::roles::{self, AppAccess, DatabaseRoles, role_password};
use super::infra::postgres::setup::ensure_app_roles;
use super::infra::postgres::setup::{
    DatabaseSetup, TestMark, clone_database_from_template, connect_maintenance,
    create_template_database, drop_database_force, drop_database_on, freeze_database,
    mark_databases, marked_databases, migrations_hash,
};
use super::infra::postgres::{
    ClusterId, ConnConfig, CreateParams, MAX_DB_IDENT, base32_u64, cloud_database_name, shorten,
};
use super::run::namespace::test_cluster_id;
use super::run::resources::{
    bucket_settings, objects_data_dir_for, start_objects_emulator, start_pubsub_server,
};
use super::run::runtime_config::{
    EnvDesc, RedisPlace, RuntimeConfigGenerator, SqlDatabaseConn, bucket_delta,
    cache_cluster_delta, pubsub_subscription_delta, pubsub_topic_delta, redis_names, test_nsq_name,
};
use super::workspace::Registry;

pub(crate) mod browser;
/// Where a test process's service calls go: an endpoint answering each with
/// an error.
pub mod calls;
pub(crate) mod system;

/// Per-service test strategies (`go test` / `cargo test` / custom), used to
/// derive `encore test`'s command from each service's config.
pub(crate) mod strategy;

/// An error provisioning or tearing down a test resource instance. Surfaced to
/// the test runtime as an `OrchestrationError` over the stream.
#[derive(Debug, thiserror::Error)]
pub enum ProvisionError {
    #[error("failed to start test database cluster: {0}")]
    Cluster(String),
    #[error("test database cluster is not running")]
    ClusterNotRunning,
    #[error(transparent)]
    Setup(#[from] super::infra::postgres::setup::SetupError),
    #[error("failed to start object storage emulator: {0}")]
    Objects(#[from] gcs::Error),
    #[error("failed to start pub/sub server: {0}")]
    PubSub(#[from] nsq::Error),
    #[error("failed to start Redis server: {0}")]
    Cache(#[from] redis::Error),
    #[error("unknown bucket {0:?}")]
    UnknownBucket(String),
    #[error("unknown Redis database or cache cluster {0:?}")]
    UnknownCacheCluster(String),
    #[error("unknown topic {0:?}")]
    UnknownTopic(String),
    #[error("unknown subscription {1:?} on topic {0:?}")]
    UnknownSubscription(String, String),
    #[error("unsupported resource kind")]
    UnknownKind,
    #[error("fixture {0:?} has not been built yet; acquire it before starting an instance from it")]
    FixtureNotReady(String),
    #[error("fixture {0:?} is not being built by this test process")]
    NotFixtureBuilder(String),
    #[error("could not read migrations for database {0:?}: {1}")]
    Migrations(String, std::io::Error),
    #[error("could not store fixture {0:?}: {1}")]
    FixtureStore(String, std::io::Error),
    #[error("invalid instance id {0:?}")]
    InvalidInstanceId(String),
    #[error("{0}")]
    ClickHouse(String),
}

/// How long an app's test cluster is kept running after its last run ended, for
/// the next run to find its templates and fixtures in.
const CLUSTER_IDLE: Duration = Duration::from_secs(10 * 60);

/// Overrides [`CLUSTER_IDLE`], in seconds.
const CLUSTER_IDLE_ENV: &str = "ENCORE_TEST_CLUSTER_IDLE_SECS";

fn cluster_idle() -> Duration {
    std::env::var(CLUSTER_IDLE_ENV)
        .ok()
        .and_then(|secs| secs.parse().ok())
        .map_or(CLUSTER_IDLE, Duration::from_secs)
}

/// A test cluster, as the runs that share it see it.
#[derive(Default)]
struct ClusterState {
    /// Held while the cluster is started or destroyed, and while a template in
    /// it is built or dropped: by one run at a time.
    lifecycle: Mutex<()>,
    /// Held while a ClickHouse template on the app's test server is built or
    /// dropped: by one run at a time.
    clickhouse_templates: Mutex<()>,
    /// The runs using the cluster, by owner id.
    active: std::sync::Mutex<HashMap<String, ActiveRun>>,
    /// Counts the runs that have started using the cluster. An idle timer set
    /// before the latest of them is void.
    uses: AtomicU64,
}

/// What a run using a cluster needs kept in it.
#[derive(Default)]
struct ActiveRun {
    fingerprint: String,
    /// The templates it clones from.
    templates: HashSet<String>,
}

impl ClusterState {
    fn active(&self) -> std::sync::MutexGuard<'_, HashMap<String, ActiveRun>> {
        self.active.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// A daemon-wide registry of active test runs, keyed by `(app root, content
/// fingerprint)` and ref-counted by the streams that joined them.
#[derive(Default)]
pub struct TestRunRegistry {
    /// The tests under way in each test session, by the session's id.
    session_tests: std::sync::Mutex<HashMap<String, Arc<system::Tests>>>,
    runs: Mutex<HashMap<TestRunKey, Arc<TestRun>>>,
    /// The test clusters runs have used, by [`cluster_key`].
    clusters: std::sync::Mutex<HashMap<String, Arc<ClusterState>>>,
    /// Monotonic counter feeding per-stream ids (paired with the test pid).
    next_stream: AtomicU64,
}

pub(crate) type TestRunKey = (PathBuf, u64);

/// Identifies a cluster among the daemon's.
fn cluster_key(id: &ClusterId) -> String {
    format!("{}/{}/{}", id.name, id.namespace, id.typ.as_str())
}

impl TestRunRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Joins the test run for `key`, creating it via `make` on first use, and
    /// increments its lease count.
    pub(crate) async fn acquire(
        &self,
        key: TestRunKey,
        make: impl FnOnce() -> Arc<TestRun>,
    ) -> Arc<TestRun> {
        let mut runs = self.runs.lock().await;
        let created = !runs.contains_key(&key);
        let fingerprint = key.1;
        let run = runs.entry(key).or_insert_with(make).clone();
        let leases = run.leases.fetch_add(1, Ordering::SeqCst) + 1;
        if created {
            // The run takes its place among its cluster's.
            let cluster = self
                .clusters
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entry(cluster_key(&run.cluster_id))
                .or_default()
                .clone();
            cluster.active().insert(
                run.owner.clone(),
                ActiveRun {
                    fingerprint: run.fingerprint.clone(),
                    templates: HashSet::new(),
                },
            );
            let _ = run.cluster.set(cluster);
            tracing::info!(
                fingerprint = base32_u64(fingerprint),
                cluster = ?run.cluster_id,
                "test run: created (shared infra provisioned on demand)"
            );
        } else {
            tracing::debug!(
                fingerprint = base32_u64(fingerprint),
                leases,
                "test run: stream joined existing run"
            );
        }
        run
    }

    /// The tests under way in the test session `session`: one list for
    /// every process of the session, the tests' and the services'.
    pub(crate) fn tests_of(&self, session: &str) -> Arc<system::Tests> {
        let mut sessions = self.session_tests.lock().unwrap_or_else(|e| e.into_inner());
        // The lists of sessions that are gone: nothing holds them.
        sessions.retain(|id, tests| id == session || Arc::strong_count(tests) > 1);
        sessions.entry(session.to_string()).or_default().clone()
    }

    /// Releases one lease on `key`. Returns the run for teardown when this was
    /// the last lease (also removing it from the registry), else `None`.
    pub(crate) async fn release(&self, key: &TestRunKey) -> Option<Arc<TestRun>> {
        let mut runs = self.runs.lock().await;
        let last = match runs.get(key) {
            Some(run) => run.leases.fetch_sub(1, Ordering::SeqCst) == 1,
            None => false,
        };
        if last { runs.remove(key) } else { None }
    }

    /// Holds the test cluster `id` for a test session, `session`: the
    /// cluster then has a user for as long as the hold lasts, and no run
    /// that leaves it destroys it. A session starts and uses the cluster as
    /// a run of the app does, with units of its own; this only keeps it
    /// there. Dropping the hold leaves the cluster as a test run's end does:
    /// destroyed once it has stood idle, unless something uses it first.
    pub(crate) async fn hold_cluster(
        &self,
        id: &ClusterId,
        session: &str,
        driver: Arc<dyn crate::daemon::infra::postgres::Driver>,
        shutdown: &CancellationToken,
    ) -> ClusterHold {
        let cluster = self
            .clusters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(cluster_key(id))
            .or_default()
            .clone();
        let owner = format!("session-{session}");
        {
            // Under the lifecycle lock, so that a destruction under way is
            // over before the session starts the cluster.
            let _lifecycle = cluster.lifecycle.lock().await;
            cluster.uses.fetch_add(1, Ordering::SeqCst);
            cluster.active().insert(owner.clone(), ActiveRun::default());
        }
        ClusterHold {
            cluster,
            owner,
            id: id.clone(),
            driver,
            shutdown: shutdown.clone(),
        }
    }

    /// Destroys the app's test cluster `id` now, rather than once it has
    /// stood idle: for a checkout that was asked to stop, whose test cluster
    /// would otherwise run on for the next `encore test`. Left running while
    /// a run or a test session uses it; its user's end destroys it once idle,
    /// as ever. The next run makes its templates and fixtures again.
    pub(crate) async fn destroy_now(
        &self,
        id: &ClusterId,
        driver: &Arc<dyn crate::daemon::infra::postgres::Driver>,
    ) -> Result<TestClusterDestroyed, String> {
        let cluster = self
            .clusters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(cluster_key(id))
            .or_default()
            .clone();
        let _lifecycle = cluster.lifecycle.lock().await;
        if !cluster.active().is_empty() {
            return Ok(TestClusterDestroyed::InUse);
        }
        // An idle timer set before now finds nothing left to destroy.
        cluster.uses.fetch_add(1, Ordering::SeqCst);
        use crate::daemon::infra::postgres::{Error, Status};
        let running = match driver.cluster_status(id).await {
            Ok(status) => status.status == Status::Running,
            Err(Error::Unsupported) => return Ok(TestClusterDestroyed::None),
            Err(e) => return Err(e.to_string()),
        };
        match driver.destroy_cluster(id).await {
            Ok(()) if running => {
                tracing::info!(cluster = ?id, "test cluster: destroyed, its checkout stopped");
                Ok(TestClusterDestroyed::Destroyed)
            }
            // Not running: only what it left on disk went.
            Ok(()) => Ok(TestClusterDestroyed::None),
            // Not the daemon's: a cluster shared with others.
            Err(Error::Unsupported) => Ok(TestClusterDestroyed::None),
            Err(e) => Err(e.to_string()),
        }
    }

    pub(crate) fn next_stream_id(&self, pid: i32) -> String {
        let n = self.next_stream.fetch_add(1, Ordering::Relaxed);
        format!("{pid}-{n}")
    }
}

/// What became of an app's test cluster [`TestRunRegistry::destroy_now`] was
/// asked to destroy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestClusterDestroyed {
    /// Nothing of the daemon's was running: no test has run since it was
    /// last destroyed, or its Postgres is external.
    None,
    /// It was running, and is gone.
    Destroyed,
    /// Left running: an `encore test` run, or another checkout's test
    /// session, is using it.
    InUse,
}

/// A test session's hold on its app's test cluster: see
/// [`TestRunRegistry::hold_cluster`].
pub(crate) struct ClusterHold {
    cluster: Arc<ClusterState>,
    owner: String,
    id: ClusterId,
    driver: Arc<dyn crate::daemon::infra::postgres::Driver>,
    shutdown: CancellationToken,
}

impl Drop for ClusterHold {
    fn drop(&mut self) {
        let idle = {
            let mut active = self.cluster.active();
            active.remove(&self.owner);
            active.is_empty()
        };
        // Outside a runtime there is nothing to destroy it later with, and
        // nothing running that the daemon would leave behind.
        if idle && tokio::runtime::Handle::try_current().is_ok() {
            destroy_when_idle(
                self.cluster.clone(),
                self.driver.clone(),
                self.id.clone(),
                self.shutdown.clone(),
            );
        }
    }
}

/// Destroys the test cluster `id` once it has stood idle for [`CLUSTER_IDLE`]
/// — or at once if the daemon is shutting down — unless a run or a session
/// starts using it first. A cluster the driver cannot destroy stays.
fn destroy_when_idle(
    cluster: Arc<ClusterState>,
    driver: Arc<dyn crate::daemon::infra::postgres::Driver>,
    id: ClusterId,
    shutdown: CancellationToken,
) {
    let seen = cluster.uses.load(Ordering::SeqCst);
    tokio::spawn(async move {
        tokio::select! {
            _ = tokio::time::sleep(cluster_idle()) => {}
            _ = shutdown.cancelled() => {}
        }
        let _lifecycle = cluster.lifecycle.lock().await;
        if cluster.uses.load(Ordering::SeqCst) != seen || !cluster.active().is_empty() {
            return;
        }
        match driver.destroy_cluster(&id).await {
            Ok(()) => {
                tracing::info!(cluster = ?id, "test cluster: destroyed after standing idle")
            }
            Err(e) => tracing::debug!(cluster = ?id, error = %e, "test cluster: left running"),
        }
    });
}

/// Even a clone that shares its template's blocks costs a database creation
/// and a checkpoint on drop. Keep enough to overlap provisioning with use.
const WARM_CLONES_REFLINK: usize = 2;

/// How many when a clone is a copy of the template, in time and in space.
const WARM_CLONES_COPY: usize = 1;

/// Bound the number of connections a stream can use for background drops.
const MAX_PENDING_DROPS: usize = 2;

/// Keep idle maintenance sessions bounded even for highly parallel runs.
const MAX_IDLE_MAINTENANCE: usize = 8;

/// The spare clones of one template — a database's migrated one, or one a
/// fixture saved — ready to hand to a test.
struct ClonePool {
    /// The template's physical name, and the base of the clones' names.
    template: String,
    base: String,
    /// The roles of the database the template is of, which its clones are
    /// given to as it is.
    roles: Option<DatabaseRoles>,
    /// How many spares to keep.
    target: usize,
    ready: Mutex<VecDeque<String>>,
    /// Held by the task topping the pool up, so there is one at a time and
    /// teardown can wait for it.
    filling: Mutex<()>,
}

/// Where a test runtime's responses go: its stream.
type ResponseTx = tokio::sync::mpsc::Sender<Result<pb::TestOrchestrationResponse, tonic::Status>>;

/// A fixture of a run.
enum Fixture {
    /// One stream is running its setup; the others that asked wait to be told
    /// how it went.
    Building {
        builder: u64,
        waiters: Vec<ResponseTx>,
    },
    Ready(SavedFixture),
}

/// What a fixture saved, per kind of resource.
#[derive(Default)]
struct SavedFixture {
    /// The databases its setup touched (encore name -> the physical database
    /// the setup ran against, now a template).
    databases: HashMap<String, String>,
    /// The buckets its setup touched (encore name -> the directory holding a
    /// copy of the objects it left there, as the emulator stores them).
    buckets: HashMap<String, PathBuf>,
    /// The Redis databases and cache clusters its setup touched (encore name
    /// -> the namespace of the run's Redis server the setup ran against, which
    /// nothing writes to any more).
    redis: HashMap<String, String>,
    /// The ClickHouse databases its setup touched (encore name -> the
    /// instance the setup ran against, now cloned from), on a server that
    /// clones databases. Empty on one that doesn't: there a fixture saves
    /// nothing of ClickHouse.
    clickhouse: HashMap<String, String>,
    /// The fixture it was built on, which it defers to for what its own setup
    /// did not touch. Empty for none.
    parent: String,
}

/// What a fixture kept across runs consists of: written beside its buckets'
/// objects once all of it is saved, so a fixture with a manifest is whole.
#[derive(Serialize, Deserialize)]
struct FixtureManifest {
    name: String,
    /// Encore name -> the physical database, and the hash of the migrations
    /// it was built on.
    databases: HashMap<String, (String, String)>,
    buckets: Vec<String>,
    /// The Redis databases and cache clusters it saved. The run's Redis server
    /// ends with the run and what they held with it, so a fixture that names
    /// any is not one a later run can start from: it is built again.
    #[serde(default)]
    redis: Vec<String>,
    /// The ClickHouse databases it saved: encore name -> the database on the
    /// test server, and the hash of the migrations it was built on.
    #[serde(default)]
    clickhouse: HashMap<String, (String, String)>,
    #[serde(default)]
    parent: String,
}

const MANIFEST_FILE: &str = "manifest.json";

/// The directory name a fixture is stored under: its name need not be one.
fn fixture_id(name: &str) -> String {
    Sha256::digest(name.as_bytes())
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Runs blocking file work off the async threads.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> std::io::Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .unwrap_or_else(|e| Err(std::io::Error::other(e)))
}

/// What a fixture an earlier run saved left in the cluster (encore name ->
/// (physical database, the hash of the migrations it was built on)).
type PersistedFixture = HashMap<String, (String, String)>;

/// The reply to a request for a fixture.
enum FixtureReply {
    Ready,
    Build,
    /// Another stream is building it: the reply follows when that ends.
    Wait,
}

/// A single test run's shared infrastructure. Created once per `(app, content
/// fingerprint)` and reused by every stream that joins the run.
pub(crate) struct TestRun {
    cluster_id: ClusterId,
    /// Identifies the run among all that use, or have used, its cluster: what
    /// its databases are named and marked with.
    owner: String,
    /// The fingerprint of the source the run tests.
    fingerprint: String,
    /// The cluster's state across runs. Set when the run is registered.
    cluster: std::sync::OnceLock<Arc<ClusterState>>,
    infra: InfraManager,
    /// Streams currently joined to this run.
    leases: AtomicUsize,
    /// The running test cluster's connection details, ensured once.
    conn: OnceCell<ConnConfig>,
    /// The run's claim on its cluster's roles, once the roles of the app's
    /// services, and of the process hosting them, are made: runs of other
    /// revisions of the source may share the cluster.
    service_roles: OnceCell<AccessClaim>,
    /// Per-database migrated templates (encore name -> the template's physical
    /// name), each ensured once. Per-instance databases are cloned from these.
    templates: Mutex<HashMap<String, Arc<OnceCell<String>>>>,
    /// The hash of each database's migration files (encore name -> hash).
    hashes: Mutex<HashMap<String, String>>,
    /// The fixtures an earlier run of this source left in the cluster, until
    /// asked for (fixture name -> what it saved).
    persisted: Mutex<HashMap<String, PersistedFixture>>,
    /// The manifests of the fixtures an earlier run of this source saved, until
    /// asked for (fixture name -> manifest). Read once.
    manifests: OnceCell<Mutex<HashMap<String, FixtureManifest>>>,
    /// The directory the cluster's object-storage data lives under: each run's
    /// emulator data, and the fixtures kept across runs.
    objects_base: PathBuf,
    /// Pools of spare clones (template's physical name -> pool).
    pools: Mutex<HashMap<String, Arc<ClonePool>>>,
    /// Idle superuser connections to this run's maintenance database.
    /// Each operation takes one exclusively, across all of its statements.
    maintenance: Mutex<Vec<tokio_postgres::Client>>,
    /// Numbers the run's clones.
    next_clone: AtomicU64,
    /// The run's fixtures, by name.
    fixtures: Mutex<HashMap<String, Fixture>>,
    /// Whether the cluster clones by reflink, asked of the driver once.
    reflink: OnceCell<bool>,
    /// Set when the run is being torn down: no more clones are made.
    closed: AtomicBool,
    /// The shared object-storage emulator, started on first bucket use.
    gcs: Mutex<Option<gcs::Server>>,
    /// The shared NSQ server, started on first pubsub use.
    nsq: Mutex<Option<nsq::Server>>,
    /// The shared Redis server, started on first cache use.
    redis: Mutex<Option<redis::Server>>,
    /// On-disk dir backing the object-storage emulator (removed at run end).
    objects_dir: PathBuf,
    /// Every physical database the run created and has not handed on: dropped
    /// when it ends.
    created_dbs: Mutex<Vec<String>>,
    /// What the run has of the app's test ClickHouse server.
    clickhouse: Mutex<ClickHouseUse>,
}

/// A test run's use of the app's test ClickHouse server: its claim on the
/// server's roles, its hold on the server, and the databases it made and
/// hasn't dropped or handed on.
#[derive(Default)]
struct ClickHouseUse {
    claim: Option<AccessClaim>,
    hold: Option<super::infra::clickhouse::servers::Hold>,
    server: Option<super::infra::clickhouse::Server>,
    created: Vec<String>,
    /// The hash of each database's migration files, read once.
    hashes: HashMap<String, String>,
    /// Each database's migrated template, made sure of once (on a server
    /// that clones).
    templates: HashMap<String, String>,
    /// Numbers the run's instances.
    next: u64,
    /// Whether the run has said that its fixtures save nothing of
    /// ClickHouse, on a server that doesn't clone.
    said_no_fixtures: bool,
}

impl TestRun {
    /// The cluster's state across runs.
    fn cluster(&self) -> &Arc<ClusterState> {
        self.cluster.get_or_init(Arc::default)
    }

    /// Whether the cluster is the daemon's to keep things in between runs, and
    /// to tidy: one of the app's own, not a server shared with others.
    fn keeps_cluster(&self) -> bool {
        self.infra.postgres().meta().cluster_isolation
    }

    fn setup<'a>(
        conn: &'a ConnConfig,
        cloud_name: &'a str,
        migrations: Option<&'a super::infra::postgres::setup::Migrations>,
    ) -> DatabaseSetup<'a> {
        DatabaseSetup {
            host: &conn.host,
            superuser_username: &conn.superuser.username,
            superuser_password: &conn.superuser.password,
            root_database: &conn.root_database,
            tls: conn.tls,
            cloud_name,
            migrations,
            roles: None,
        }
    }

    /// The roles of the database `encore_name` in the run's cluster, if the
    /// daemon keeps roles there.
    fn db_roles(&self, encore_name: &str) -> Option<DatabaseRoles> {
        DatabaseRoles::for_driver(self.infra.postgres().meta(), encore_name)
    }

    /// Makes the roles of the app's services, and of the test process that
    /// hosts them all, once per run: what this run's source says, and what
    /// any other run on the cluster still needs.
    async fn ensure_service_roles(
        &self,
        meta: &AppProto,
        conn: &ConnConfig,
    ) -> Result<(), ProvisionError> {
        if !roles::manages_roles(self.infra.postgres().meta()) {
            return Ok(());
        }
        self.service_roles
            .get_or_try_init(|| async {
                let setup = Self::setup(conn, "", None);
                let claim =
                    AccessClaims::global().claim(&self.cluster_id, AppAccess::from_meta(meta));
                let grant = claim.union().await;
                ensure_app_roles(&setup, &grant.access).await?;
                drop(grant);
                Ok::<_, ProvisionError>(claim)
            })
            .await?;
        Ok(())
    }

    /// Ensures the Postgres test cluster is running and returns its connection
    /// details. Runs at most once per test run.
    async fn ensure_conn(&self) -> Result<ConnConfig, ProvisionError> {
        self.conn
            .get_or_try_init(|| async {
                let cluster = self.cluster();
                let _lifecycle = cluster.lifecycle.lock().await;
                cluster.uses.fetch_add(1, Ordering::SeqCst);
                let status = self
                    .infra
                    .ensure_postgres_cluster(&CreateParams::new(self.cluster_id.clone()))
                    .await
                    .map_err(|e| ProvisionError::Cluster(e.to_string()))?;
                let conn = status.config.ok_or(ProvisionError::ClusterNotRunning)?;
                if self.keeps_cluster() {
                    // Not worth failing the run over: what cannot be tidied or
                    // reused is made again.
                    if let Err(e) = self.adopt_cluster(&conn).await {
                        tracing::warn!(error = %e, "test cluster: could not take stock of its databases");
                    }
                }
                Ok(conn)
            })
            .await
            .cloned()
    }

    /// Takes stock of a cluster earlier runs used: drops the databases of runs
    /// that are gone and the fixtures of sources no run is testing, and notes
    /// the fixtures of this run's source, to reuse.
    async fn adopt_cluster(&self, conn: &ConnConfig) -> Result<(), ProvisionError> {
        let marked = marked_databases(&Self::setup(conn, "", None)).await?;
        let (owners, fingerprints): (HashSet<String>, HashSet<String>) = {
            let active = self.cluster().active();
            (
                active.keys().cloned().collect(),
                active.values().map(|run| run.fingerprint.clone()).collect(),
            )
        };
        // A fixture of this source is whole only if its manifest got written.
        let whole: HashSet<String> = self
            .manifests()
            .await
            .lock()
            .await
            .keys()
            .cloned()
            .collect();
        let mut persisted: HashMap<String, PersistedFixture> = HashMap::new();
        for (database, mark) in marked {
            let stale = match mark {
                TestMark::Run { owner } => !owners.contains(&owner),
                TestMark::Fixture {
                    fingerprint,
                    name,
                    database: encore_name,
                    migrations,
                } => {
                    let mine = fingerprint == self.fingerprint;
                    if mine && whole.contains(&name) {
                        persisted
                            .entry(name)
                            .or_default()
                            .insert(encore_name, (database.clone(), migrations));
                        false
                    } else {
                        mine || !fingerprints.contains(&fingerprint)
                    }
                }
                // A template is dropped when a newer one replaces it.
                TestMark::Template { .. } => false,
            };
            if stale {
                tracing::debug!(database = %database, "test cluster: dropping a database nothing uses");
                if let Err(e) = drop_database_force(&Self::setup(conn, &database, None)).await {
                    tracing::warn!(database = %database, error = %e, "failed to drop a stale test database");
                }
            }
        }
        if !persisted.is_empty() {
            tracing::debug!(
                fixtures = persisted.len(),
                "test cluster: found fixtures of this source"
            );
        }
        *self.persisted.lock().await = persisted;
        Ok(())
    }

    /// The hash of `encore_name`'s migration files, read once per run.
    async fn migrations_hash(
        &self,
        meta: &AppProto,
        encore_name: &str,
    ) -> Result<String, ProvisionError> {
        let mut hashes = self.hashes.lock().await;
        if let Some(hash) = hashes.get(encore_name) {
            return Ok(hash.clone());
        }
        let dir = super::infra::postgres::setup::migrations_for(meta, encore_name);
        let hash = migrations_hash(dir.as_ref().map(|m| m.dir.as_path()))
            .map_err(|e| ProvisionError::Migrations(encore_name.to_string(), e))?;
        hashes.insert(encore_name.to_string(), hash.clone());
        Ok(hash)
    }

    /// Ensures the migrated template database for `encore_name` exists, returning
    /// its physical name.
    ///
    /// In a cluster the daemon keeps, the template is named by the hash of the
    /// migration files and marked once it is complete, so it is built only when
    /// they change — and what an interrupted build left under the name, lacking
    /// the mark, is built over. A template of the same database that this one
    /// replaces is dropped, unless a run still clones from it.
    async fn ensure_template(
        &self,
        meta: &AppProto,
        encore_name: &str,
        conn: &ConnConfig,
    ) -> Result<String, ProvisionError> {
        let cell = {
            let mut templates = self.templates.lock().await;
            templates
                .entry(encore_name.to_string())
                .or_default()
                .clone()
        };
        let hash = self.migrations_hash(meta, encore_name).await?;
        let migrations = super::infra::postgres::setup::migrations_for(meta, encore_name);
        let base = cloud_database_name(self.infra.postgres().meta(), &self.cluster_id, encore_name);
        cell.get_or_try_init(|| async {
            if !self.keeps_cluster() {
                // A template of the run's own, dropped with it.
                let template = shorten(&format!("{base}__tmpl_{}", self.owner), MAX_DB_IDENT);
                tracing::info!(
                    encore_name,
                    database = %template,
                    migrations = migrations.is_some(),
                    "test db: creating and migrating template database"
                );
                create_template_database(&DatabaseSetup {
                    roles: self.db_roles(encore_name),
                    ..Self::setup(conn, &template, migrations.as_ref())
                })
                .await?;
                self.created_dbs.lock().await.push(template.clone());
                return Ok::<String, ProvisionError>(template);
            }

            let template = shorten(&format!("{base}__tmpl_{}", &hash[..12]), MAX_DB_IDENT);
            let setup = DatabaseSetup {
                roles: self.db_roles(encore_name),
                ..Self::setup(conn, &template, migrations.as_ref())
            };
            let cluster = self.cluster();
            let _lifecycle = cluster.lifecycle.lock().await;
            let marked = marked_databases(&setup).await?;
            let mark = TestMark::Template {
                database: encore_name.to_string(),
                migrations: hash.clone(),
            };
            if marked.iter().any(|(db, m)| *db == template && *m == mark) {
                tracing::info!(
                    encore_name,
                    database = %template,
                    "test db: reusing the template: its migrations are unchanged"
                );
            } else {
                tracing::info!(
                    encore_name,
                    database = %template,
                    migrations = migrations.is_some(),
                    "test db: creating and migrating template database"
                );
                // Whatever has the name without the mark was left unfinished.
                drop_database_force(&setup).await?;
                create_template_database(&setup).await?;
                mark_databases(&setup, &[(template.as_str(), mark)]).await?;
            }

            // This run clones from it now; no run clones from what it replaces.
            let in_use: HashSet<String> = {
                let mut active = cluster.active();
                if let Some(run) = active.get_mut(&self.owner) {
                    run.templates.insert(template.clone());
                }
                active
                    .values()
                    .flat_map(|run| run.templates.iter().cloned())
                    .collect()
            };
            for (database, mark) in &marked {
                let replaced = matches!(mark, TestMark::Template { database: of, .. } if of == encore_name)
                    && *database != template
                    && !in_use.contains(database);
                if replaced {
                    tracing::info!(database = %database, "test db: dropping the template of older migrations");
                    if let Err(e) = drop_database_force(&Self::setup(conn, database, None)).await {
                        tracing::warn!(database = %database, error = %e, "failed to drop a replaced template");
                    }
                }
            }
            Ok(template)
        })
        .await
        .cloned()
    }

    /// The pool of spare clones of `template`, a ready template of the
    /// database `encore_name`.
    async fn clone_pool(&self, encore_name: &str, template: &str) -> Arc<ClonePool> {
        let mut pools = self.pools.lock().await;
        if let Some(pool) = pools.get(template) {
            return pool.clone();
        }
        let reflink = *self
            .reflink
            .get_or_init(|| self.infra.postgres().clones_by_reflink(&self.cluster_id))
            .await;
        let target = if reflink {
            WARM_CLONES_REFLINK
        } else {
            WARM_CLONES_COPY
        };
        tracing::debug!(
            encore_name,
            template,
            reflink,
            target,
            "test db: keeping warm clones"
        );
        let pool = Arc::new(ClonePool {
            template: template.to_string(),
            base: cloud_database_name(self.infra.postgres().meta(), &self.cluster_id, encore_name),
            roles: self.db_roles(encore_name),
            target,
            ready: Mutex::new(VecDeque::new()),
            filling: Mutex::new(()),
        });
        pools.insert(template.to_string(), pool.clone());
        pool
    }

    /// Reuse the maintenance sessions (and their page store indexes) across
    /// tests. Never pool connections from a test or across cluster lifetimes.
    async fn maintenance_client(
        &self,
        conn: &ConnConfig,
    ) -> Result<tokio_postgres::Client, ProvisionError> {
        if let Some(client) = self
            .maintenance
            .lock()
            .await
            .pop()
            .filter(|c| !c.is_closed())
        {
            return Ok(client);
        }
        Ok(connect_maintenance(&Self::setup(conn, "", None)).await?)
    }

    async fn recycle_client(&self, client: tokio_postgres::Client) {
        let mut idle = self.maintenance.lock().await;
        if idle.len() < MAX_IDLE_MAINTENANCE {
            idle.push(client);
        }
    }

    async fn drop_clone(&self, conn: &ConnConfig, database: &str) -> Result<(), ProvisionError> {
        let client = self.maintenance_client(conn).await?;
        drop_database_on(&client, database).await?;
        self.recycle_client(client).await;
        Ok(())
    }

    /// Clones `pool`'s template into a new physical database, returning its name.
    async fn create_clone(
        &self,
        conn: &ConnConfig,
        pool: &ClonePool,
    ) -> Result<String, ProvisionError> {
        // Named for the run, as other runs clone in the same cluster, and
        // marked its, so a later run can tell if this one never dropped it.
        let n = self.next_clone.fetch_add(1, Ordering::Relaxed);
        let clone = shorten(&format!("{}__{}c{n}", pool.base, self.owner), MAX_DB_IDENT);
        let mark = TestMark::Run {
            owner: self.owner.clone(),
        };
        let client = self.maintenance_client(conn).await?;
        clone_database_from_template(
            &client,
            &clone,
            &pool.template,
            pool.roles.as_ref(),
            self.keeps_cluster().then_some(&mark),
        )
        .await?;
        self.recycle_client(client).await;
        self.created_dbs.lock().await.push(clone.clone());
        Ok(clone)
    }

    /// Tops `pool` up to its target, unless another task already is.
    async fn fill_pool(&self, conn: &ConnConfig, pool: &ClonePool) {
        let Ok(_filling) = pool.filling.try_lock() else {
            return;
        };
        while !self.closed.load(Ordering::SeqCst) && pool.ready.lock().await.len() < pool.target {
            match self.create_clone(conn, pool).await {
                Ok(clone) => pool.ready.lock().await.push_back(clone),
                Err(e) => {
                    // The next request clones for itself, and tries again.
                    tracing::warn!(template = %pool.template, error = %e, "test db: could not make a warm clone");
                    return;
                }
            }
        }
    }

    /// What the fixture `fixture` saved for a resource, as `saved` picks it
    /// out: its own, or failing that the nearest of the fixtures it was built
    /// on. `None` if none of them touched the resource.
    async fn fixture_source<T>(
        &self,
        fixture: &str,
        saved: impl Fn(&SavedFixture) -> Option<T>,
    ) -> Result<Option<T>, ProvisionError> {
        let fixtures = self.fixtures.lock().await;
        let mut name = fixture;
        while !name.is_empty() {
            let Some(Fixture::Ready(fixture)) = fixtures.get(name) else {
                return Err(ProvisionError::FixtureNotReady(name.to_string()));
            };
            if let Some(found) = saved(fixture) {
                return Ok(Some(found));
            }
            name = &fixture.parent;
        }
        Ok(None)
    }

    /// Where the fixture `name` keeps its buckets' objects and its manifest:
    /// with the cluster's, for this source, if the daemon keeps the cluster;
    /// with the run's own otherwise, removed with it.
    fn fixture_dir(&self, name: &str) -> PathBuf {
        if self.keeps_cluster() {
            self.objects_base
                .join("fixtures")
                .join(&self.fingerprint)
                .join(fixture_id(name))
        } else {
            self.run_fixtures_dir().join(fixture_id(name))
        }
    }

    /// Where a run that keeps no fixtures stores its own.
    fn run_fixtures_dir(&self) -> PathBuf {
        self.objects_base.join(format!("{}-fixtures", self.owner))
    }

    /// The manifests of the fixtures an earlier run of this source saved. Read
    /// once per run, when the fixtures of sources no run is testing — and what
    /// an interrupted save left — are removed.
    async fn manifests(&self) -> &Mutex<HashMap<String, FixtureManifest>> {
        self.manifests
            .get_or_init(|| async {
                let mut manifests = HashMap::new();
                if !self.keeps_cluster() {
                    return Mutex::new(manifests);
                }
                let fingerprints: HashSet<String> = self
                    .cluster()
                    .active()
                    .values()
                    .map(|run| run.fingerprint.clone())
                    .collect();
                let root = self.objects_base.join("fixtures");
                for source in std::fs::read_dir(&root).into_iter().flatten().flatten() {
                    let fingerprint = source.file_name().to_string_lossy().into_owned();
                    if fingerprint != self.fingerprint {
                        if !fingerprints.contains(&fingerprint) {
                            let _ = std::fs::remove_dir_all(source.path());
                        }
                        continue;
                    }
                    for fixture in std::fs::read_dir(source.path())
                        .into_iter()
                        .flatten()
                        .flatten()
                    {
                        let manifest = std::fs::read(fixture.path().join(MANIFEST_FILE))
                            .ok()
                            .and_then(|bytes| {
                                serde_json::from_slice::<FixtureManifest>(&bytes).ok()
                            });
                        match manifest {
                            Some(manifest) => {
                                manifests.insert(manifest.name.clone(), manifest);
                            }
                            None => {
                                let _ = std::fs::remove_dir_all(fixture.path());
                            }
                        }
                    }
                }
                Mutex::new(manifests)
            })
            .await
    }

    /// The fixture `name` as an earlier run of this source saved it, if it did
    /// and it still stands: every database it saved is still in the cluster,
    /// built on the migrations that database has now. One that does not is
    /// removed, to be built again.
    async fn persisted_fixture(&self, meta: &AppProto, name: &str) -> Option<SavedFixture> {
        if !self.keeps_cluster() {
            return None;
        }
        let manifests = self.manifests().await;
        let has_databases = manifests
            .lock()
            .await
            .get(name)
            .is_some_and(|manifest| !manifest.databases.is_empty());
        // Taking stock of the cluster is what finds its databases — and it
        // goes by the manifests, so before this one is taken.
        let conn = match has_databases {
            true => Some(self.ensure_conn().await),
            false => None,
        };
        let manifest = manifests.lock().await.remove(name)?;
        let dir = self.fixture_dir(name);
        // What it saved of Redis went with the run that saved it.
        let mut stands = manifest.redis.is_empty();
        if let Some(conn) = conn {
            match conn {
                Ok(conn) => {
                    let found = self.persisted.lock().await.remove(name).unwrap_or_default();
                    for (encore_name, saved) in &manifest.databases {
                        let current = self.migrations_hash(meta, encore_name).await.ok();
                        stands &= found.get(encore_name) == Some(saved)
                            && current.as_ref() == Some(&saved.1);
                    }
                    if !stands {
                        for (database, _) in found.values() {
                            if let Err(e) =
                                drop_database_force(&Self::setup(&conn, database, None)).await
                            {
                                tracing::warn!(database = %database, error = %e, "failed to drop a stale fixture database");
                            }
                        }
                    }
                }
                Err(_) => stands = false,
            }
        }
        if stands && !manifest.clickhouse.is_empty() {
            stands = self
                .clickhouse_fixture_stands(meta, name, &manifest.clickhouse)
                .await;
        }
        if !stands {
            let _ = std::fs::remove_dir_all(&dir);
            return None;
        }
        tracing::info!(
            fixture = name,
            "test fixture: reusing it: the source is unchanged"
        );
        Some(SavedFixture {
            databases: manifest
                .databases
                .into_iter()
                .map(|(encore_name, (database, _))| (encore_name, database))
                .collect(),
            buckets: manifest
                .buckets
                .into_iter()
                .map(|bucket| {
                    let objects = dir.join("buckets").join(&bucket);
                    (bucket, objects)
                })
                .collect(),
            redis: HashMap::new(),
            clickhouse: manifest
                .clickhouse
                .into_iter()
                .map(|(encore_name, (database, _))| (encore_name, database))
                .collect(),
            parent: manifest.parent,
        })
    }

    /// Answers a stream's request for the fixture `name`.
    async fn acquire_fixture(
        &self,
        meta: &AppProto,
        name: &str,
        stream: u64,
        tx: &ResponseTx,
    ) -> FixtureReply {
        let mut fixtures = self.fixtures.lock().await;
        if !fixtures.contains_key(name)
            && let Some(saved) = self.persisted_fixture(meta, name).await
        {
            fixtures.insert(name.to_string(), Fixture::Ready(saved));
        }
        match fixtures.get_mut(name) {
            Some(Fixture::Ready(_)) => FixtureReply::Ready,
            Some(Fixture::Building { waiters, .. }) => {
                waiters.push(tx.clone());
                FixtureReply::Wait
            }
            None => {
                tracing::info!(fixture = name, stream, "test fixture: building");
                fixtures.insert(
                    name.to_string(),
                    Fixture::Building {
                        builder: stream,
                        waiters: Vec::new(),
                    },
                );
                FixtureReply::Build
            }
        }
    }

    /// Saves what the stream `stream` built as the fixture `name`: its
    /// databases are closed to connections and become templates, with spare
    /// clones kept of each. In a cluster the daemon keeps they are marked the
    /// fixture's and outlive the run, for the next run of this source. Returns
    /// the streams waiting for the fixture.
    #[allow(clippy::too_many_arguments)]
    async fn save_fixture(
        self: &Arc<Self>,
        name: &str,
        stream: u64,
        parent: &str,
        databases: HashMap<String, String>,
        buckets: Vec<(String, PathBuf)>,
        redis: HashMap<String, String>,
        clickhouse: HashMap<String, String>,
        meta: Option<&AppProto>,
    ) -> Result<(Vec<ResponseTx>, String), ProvisionError> {
        let building = matches!(
            self.fixtures.lock().await.get(name),
            Some(Fixture::Building { builder, .. }) if *builder == stream
        );
        if !building {
            return Err(ProvisionError::NotFixtureBuilder(name.to_string()));
        }
        let store = |e| ProvisionError::FixtureStore(name.to_string(), e);

        // The buckets' objects, copied aside (by links to their files, which
        // the store never writes again): into a directory that takes the
        // fixture's place only once the whole fixture is saved.
        let dir = self.fixture_dir(name);
        let staging = dir.with_extension("tmp");
        blocking({
            let (staging, buckets) = (staging.clone(), buckets.clone());
            move || {
                let _ = std::fs::remove_dir_all(&staging);
                std::fs::create_dir_all(staging.join("buckets"))?;
                for (bucket, objects) in &buckets {
                    gcs::clone_tree(objects, &staging.join("buckets").join(bucket))?;
                    // The setup's instance has served its purpose.
                    let _ = std::fs::remove_dir_all(objects);
                }
                Ok(())
            }
        })
        .await
        .map_err(store)?;

        let mut manifest = FixtureManifest {
            name: name.to_string(),
            databases: HashMap::new(),
            buckets: buckets.iter().map(|(bucket, _)| bucket.clone()).collect(),
            redis: redis.keys().cloned().collect(),
            clickhouse: HashMap::new(),
            parent: parent.to_string(),
        };
        let (clickhouse, kept, note) = self
            .save_clickhouse_fixture(meta, name, &clickhouse)
            .await?;
        manifest.clickhouse = kept;
        if let Some(conn) = self.conn.get() {
            for database in databases.values() {
                freeze_database(&Self::setup(conn, database, None)).await?;
            }
            if self.keeps_cluster() && !databases.is_empty() {
                let hashes = self.hashes.lock().await;
                let marks: Vec<(&str, TestMark)> = databases
                    .iter()
                    .map(|(encore_name, database)| {
                        let migrations = hashes.get(encore_name).cloned().unwrap_or_default();
                        manifest
                            .databases
                            .insert(encore_name.clone(), (database.clone(), migrations.clone()));
                        let mark = TestMark::Fixture {
                            fingerprint: self.fingerprint.clone(),
                            name: name.to_string(),
                            database: encore_name.clone(),
                            migrations,
                        };
                        (database.as_str(), mark)
                    })
                    .collect();
                // All of them or none: half a fixture must not pass for one.
                mark_databases(&Self::setup(conn, "", None), &marks).await?;
                drop(hashes);
                self.created_dbs
                    .lock()
                    .await
                    .retain(|db| !databases.values().any(|saved| saved == db));
            }
            for (encore_name, database) in &databases {
                let pool = self.clone_pool(encore_name, database).await;
                tokio::spawn({
                    let (run, conn) = (self.clone(), conn.clone());
                    async move { run.fill_pool(&conn, &pool).await }
                });
            }
        }

        // The manifest last, then the fixture into place: it is whole now.
        blocking({
            let (staging, dir) = (staging, dir.clone());
            let manifest = serde_json::to_vec_pretty(&manifest).map_err(std::io::Error::other);
            move || {
                std::fs::write(staging.join(MANIFEST_FILE), manifest?)?;
                let _ = std::fs::remove_dir_all(&dir);
                std::fs::rename(&staging, &dir)
            }
        })
        .await
        .map_err(store)?;

        let saved = SavedFixture {
            databases,
            buckets: buckets
                .into_iter()
                .map(|(bucket, _)| {
                    let objects = dir.join("buckets").join(&bucket);
                    (bucket, objects)
                })
                .collect(),
            redis,
            clickhouse,
            parent: parent.to_string(),
        };
        tracing::info!(
            fixture = name,
            databases = saved.databases.len(),
            buckets = saved.buckets.len(),
            redis = saved.redis.len(),
            clickhouse = saved.clickhouse.len(),
            "test fixture: saved"
        );
        match self
            .fixtures
            .lock()
            .await
            .insert(name.to_string(), Fixture::Ready(saved))
        {
            Some(Fixture::Building { waiters, .. }) => Ok((waiters, note)),
            _ => Ok((Vec::new(), note)),
        }
    }

    /// Gives up on the fixture `name`, if the stream `stream` is building it,
    /// returning the streams waiting for it. The next to ask starts over.
    async fn fail_fixture(&self, name: &str, stream: u64) -> Vec<ResponseTx> {
        let mut fixtures = self.fixtures.lock().await;
        let building = matches!(
            fixtures.get(name),
            Some(Fixture::Building { builder, .. }) if *builder == stream
        );
        match building.then(|| fixtures.remove(name)).flatten() {
            Some(Fixture::Building { waiters, .. }) => waiters,
            _ => Vec::new(),
        }
    }

    /// The fixtures the stream `stream` was still building.
    async fn fixtures_built_by(&self, stream: u64) -> Vec<String> {
        self.fixtures
            .lock()
            .await
            .iter()
            .filter(|(_, fixture)| {
                matches!(fixture, Fixture::Building { builder, .. } if *builder == stream)
            })
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// Provisions a SQL database instance: hands over a clone of a template —
    /// what the fixture `fixture` saved for the database, if it is named and
    /// saved any, else the migrated one — and returns the connecting
    /// `RuntimeConfig` delta plus the clone's physical name (for teardown). The
    /// clone is a spare one if there is one, else a fresh one, and the pool of
    /// spares is topped up in the background.
    async fn provision_sql(
        self: &Arc<Self>,
        meta: &AppProto,
        env: &EnvDesc,
        deploy_id: &str,
        encore_name: &str,
        instance_id: &str,
        fixture: &str,
    ) -> Result<(RuntimeConfig, String), ProvisionError> {
        let conn = self.ensure_conn().await?;
        // Whatever the instance starts from, a fixture saved from it records
        // the migrations it stands on.
        self.migrations_hash(meta, encore_name).await?;
        let saved = match fixture {
            "" => None,
            fixture => {
                self.fixture_source(fixture, |saved| saved.databases.get(encore_name).cloned())
                    .await?
            }
        };
        let template = match saved {
            Some(template) => template,
            None => self.ensure_template(meta, encore_name, &conn).await?,
        };
        let pool = self.clone_pool(encore_name, &template).await;
        let spare = pool.ready.lock().await.pop_front();
        let warm = spare.is_some();
        let clone = match spare {
            Some(clone) => clone,
            None => self.create_clone(&conn, &pool).await?,
        };
        tracing::info!(
            encore_name,
            instance = instance_id,
            fixture,
            template = %template,
            database = %clone,
            warm,
            "test db: handing over a clone of the template"
        );
        tokio::spawn({
            let (run, conn, pool) = (self.clone(), conn.clone(), pool.clone());
            async move { run.fill_pool(&conn, &pool).await }
        });

        // Direct connection: the SDK's own Postgres proxy dials the real test
        // cluster, using the cloned physical database, as the role of the
        // process hosting every service (the superuser where the daemon keeps
        // no roles). The generator emits exactly this one database (the
        // others have no conn).
        self.ensure_service_roles(meta, &conn).await?;
        let (username, password) = match roles::manages_roles(self.infra.postgres().meta()) {
            true => (
                roles::APP.to_string(),
                role_password(&conn.superuser.password, roles::APP),
            ),
            false => (
                conn.superuser.username.clone(),
                conn.superuser.password.clone(),
            ),
        };
        let delta = RuntimeConfigGenerator::new(meta, env.clone(), deploy_id)
            .sql_tls(conn.tls)
            .sql_cluster(
                conn.host.clone(),
                [SqlDatabaseConn {
                    encore_name: encore_name.to_string(),
                    cloud_name: clone.clone(),
                    username,
                    password,
                }],
            )
            .for_tests();
        Ok((delta, clone))
    }

    /// Forget a clone only after a successful drop so teardown can retry.
    async fn drop_sql_clone(&self, clone: &str) {
        let conn = match self.conn.get() {
            Some(conn) => conn.clone(),
            None => return,
        };
        tracing::info!(database = clone, "test db: dropping instance database");
        if let Err(e) = self.drop_clone(&conn, clone).await {
            tracing::warn!(database = clone, error = %e, "failed to drop test database");
            return;
        }
        self.created_dbs.lock().await.retain(|d| d != clone);
    }

    /// The app's test ClickHouse server, started, its roles granted what this
    /// run's source and every other claim on it need, held for the run, and
    /// taken stock of: what runs that are gone left there is dropped. Once
    /// per run.
    async fn clickhouse_server(
        &self,
        meta: &AppProto,
        using: &mut ClickHouseUse,
    ) -> Result<super::infra::clickhouse::Server, ProvisionError> {
        use super::infra::clickhouse::{self, servers::ClickHouseServers, setup};
        if let Some(server) = &using.server {
            return Ok(server.clone());
        }
        let ch = |e: &dyn std::fmt::Display| ProvisionError::ClickHouse(e.to_string());
        let server = ClickHouseServers::global()
            .ensure(&self.cluster_id, self.infra.clickhouse())
            .await
            .map_err(|e| ch(&format!("failed to start ClickHouse server: {e}")))?;
        let claim = using.claim.get_or_insert_with(|| {
            clickhouse::claims().claim(&self.cluster_id, clickhouse::roles::app_access(meta))
        });
        let grant = claim.union().await;
        setup::grant_services(&server, &grant.access)
            .await
            .map_err(|e| ch(&e))?;
        drop(grant);
        using.hold = ClickHouseServers::global().hold(&self.cluster_id);
        if let Err(e) = self.adopt_clickhouse(&server).await {
            tracing::warn!(error = %e, "test clickhouse: could not take stock of the server's databases");
        }
        tracing::info!(clones = server.clones, "test clickhouse: the server is up");
        using.server = Some(server.clone());
        Ok(server)
    }

    /// Drops what runs that are gone left on the test server: their
    /// instances, and the fixtures of sources no run is testing. A fixture of
    /// this run's source is [`persisted_fixture`](Self::persisted_fixture)'s
    /// to judge, and a template is dropped when a newer one replaces it.
    async fn adopt_clickhouse(
        &self,
        server: &super::infra::clickhouse::Server,
    ) -> Result<(), encore_clickhouse::Error> {
        use super::infra::clickhouse::setup;
        let (owners, fingerprints): (HashSet<String>, HashSet<String>) = {
            let active = self.cluster().active();
            (
                active.keys().cloned().collect(),
                active.values().map(|run| run.fingerprint.clone()).collect(),
            )
        };
        for (database, mark) in setup::marked_databases(server).await? {
            let stale = match mark {
                TestMark::Run { owner } => !owners.contains(&owner),
                TestMark::Fixture { fingerprint, .. } => {
                    fingerprint != self.fingerprint && !fingerprints.contains(&fingerprint)
                }
                TestMark::Template { .. } => false,
            };
            if stale {
                tracing::debug!(database = %database, "test clickhouse: dropping a database nothing uses");
                if let Err(e) = setup::drop_database(server, &database).await {
                    tracing::warn!(database = %database, error = %e, "failed to drop a stale test ClickHouse database");
                }
            }
        }
        Ok(())
    }

    /// The hash of ClickHouse database `encore_name`'s migration files.
    fn clickhouse_hash(
        meta: &AppProto,
        encore_name: &str,
        using: &mut ClickHouseUse,
    ) -> Result<String, ProvisionError> {
        if let Some(hash) = using.hashes.get(encore_name) {
            return Ok(hash.clone());
        }
        let migrations = super::infra::clickhouse::setup::migrations_for(meta, encore_name);
        let hash = migrations_hash(migrations.as_ref().map(|m| m.dir.as_path()))
            .map_err(|e| ProvisionError::Migrations(encore_name.to_string(), e))?;
        using.hashes.insert(encore_name.to_string(), hash.clone());
        Ok(hash)
    }

    /// The migrated template of ClickHouse database `encore_name` on a server
    /// that clones: `<name>__tmpl_<hash>`, named by the hash of its
    /// migration files and marked once complete, so it is built only when
    /// they change, by one run at a time. A template of the database it
    /// replaces is dropped, unless a run still clones from it.
    async fn clickhouse_template(
        &self,
        meta: &AppProto,
        encore_name: &str,
        server: &super::infra::clickhouse::Server,
        using: &mut ClickHouseUse,
    ) -> Result<String, ProvisionError> {
        use super::infra::clickhouse::{self, setup};
        if let Some(template) = using.templates.get(encore_name) {
            return Ok(template.clone());
        }
        let ch = |e: &dyn std::fmt::Display| ProvisionError::ClickHouse(e.to_string());
        let hash = Self::clickhouse_hash(meta, encore_name, using)?;
        let template = clickhouse::instance_name(encore_name, &format!("tmpl_{}", &hash[..12]));
        let mark = TestMark::Template {
            database: encore_name.to_string(),
            migrations: hash.clone(),
        };
        let cluster = self.cluster();
        let _building = cluster.clickhouse_templates.lock().await;
        let marked = setup::marked_databases(server).await.map_err(|e| ch(&e))?;
        if marked.iter().any(|(db, m)| *db == template && *m == mark) {
            tracing::info!(encore_name, database = %template, "test clickhouse: reusing the template: its migrations are unchanged");
        } else {
            let started = std::time::Instant::now();
            let migrations = setup::migrations_for(meta, encore_name);
            setup::create_template(
                &setup::Database {
                    server,
                    encore_name,
                    cloud_name: &template,
                    migrations: migrations.as_ref(),
                },
                Some(&mark),
            )
            .await
            .map_err(|e| ch(&e))?;
            tracing::info!(encore_name, database = %template, took_ms = started.elapsed().as_millis() as u64, "test clickhouse: made the migrated template");
        }
        // This run clones from it now; no run clones from what it replaces.
        let in_use: HashSet<String> = {
            let mut active = cluster.active();
            if let Some(run) = active.get_mut(&self.owner) {
                run.templates.insert(template.clone());
            }
            active
                .values()
                .flat_map(|run| run.templates.iter().cloned())
                .collect()
        };
        for (database, mark) in &marked {
            let replaced = matches!(mark, TestMark::Template { database: of, .. } if of == encore_name)
                && *database != template
                && !in_use.contains(database);
            if replaced {
                tracing::info!(database = %database, "test clickhouse: dropping the template of older migrations");
                if let Err(e) = setup::drop_database(server, database).await {
                    tracing::warn!(database = %database, error = %e, "failed to drop a replaced template");
                }
            }
        }
        using
            .templates
            .insert(encore_name.to_string(), template.clone());
        Ok(template)
    }

    /// Makes a test instance of ClickHouse database `encore_name` for
    /// `instance_id` on the app's test server, granted to the database's
    /// roles, and returns the delta that reaches it as `encore_app`, and its
    /// name, to drop it by. On a server that clones databases, the instance is
    /// a clone of what the fixture `fixture` saved of the database, if it is
    /// named and saved any, else of the migrated template; on one that
    /// doesn't, it is made and migrated afresh.
    pub(crate) async fn provision_clickhouse(
        &self,
        meta: &AppProto,
        env: &EnvDesc,
        deploy_id: &str,
        encore_name: &str,
        instance_id: &str,
        fixture: &str,
    ) -> Result<(RuntimeConfig, String), ProvisionError> {
        use super::infra::clickhouse::{self, setup};
        if !clickhouse::database_names(meta)
            .iter()
            .any(|n| n == encore_name)
        {
            return Err(ProvisionError::ClickHouse(format!(
                "ClickHouse database {encore_name:?} is not declared by this app"
            )));
        }
        let ch = |e: &dyn std::fmt::Display| ProvisionError::ClickHouse(e.to_string());
        let saved = match fixture {
            "" => None,
            fixture => {
                self.fixture_source(fixture, |saved| saved.clickhouse.get(encore_name).cloned())
                    .await?
            }
        };
        let mut using = self.clickhouse.lock().await;
        let server = self.clickhouse_server(meta, &mut using).await?;
        // Named for the run, as other runs make theirs on the same server,
        // and marked its, so a later run can tell if this one never dropped
        // it.
        using.next += 1;
        let physical = clickhouse::instance_name(
            encore_name,
            &format!(
                "{}_{}_{}",
                self.owner,
                using.next,
                clickhouse::instance_suffix(instance_id)
            ),
        );
        let made = if server.clones {
            let source = match saved {
                Some(saved) => saved,
                None => {
                    self.clickhouse_template(meta, encore_name, &server, &mut using)
                        .await?
                }
            };
            let took = setup::clone_database(&server, encore_name, &source, &physical)
                .await
                .map_err(|e| ch(&e))?;
            format!("cloned {source} in {} ms", took.as_millis())
        } else {
            let migrations = setup::migrations_for(meta, encore_name);
            let started = std::time::Instant::now();
            setup::provision(&setup::Database {
                server: &server,
                encore_name,
                cloud_name: &physical,
                migrations: migrations.as_ref(),
            })
            .await
            .map_err(|e| ch(&e))?;
            format!("migrated in {} ms", started.elapsed().as_millis())
        };
        setup::mark_database(
            &server,
            &physical,
            &TestMark::Run {
                owner: self.owner.clone(),
            },
        )
        .await
        .map_err(|e| ch(&e))?;
        using.created.push(physical.clone());
        drop(using);
        tracing::info!(encore_name, instance = instance_id, fixture, database = %physical, "test clickhouse: made an instance: {made}");
        let delta = RuntimeConfigGenerator::new(meta, env.clone(), deploy_id)
            .clickhouse(
                server.url(),
                [super::run::runtime_config::ClickHouseDatabaseConn::for_app(
                    encore_name,
                    &physical,
                )],
            )
            .for_tests();
        Ok((delta, physical))
    }

    /// Drops a test instance of a ClickHouse database (best-effort).
    pub(crate) async fn drop_clickhouse(&self, physical: &str) {
        let mut using = self.clickhouse.lock().await;
        using.created.retain(|d| d != physical);
        let Some(server) = using.server.clone() else {
            return;
        };
        drop(using);
        if let Err(e) = super::infra::clickhouse::setup::drop_database(&server, physical).await {
            tracing::warn!(database = physical, error = %e, "failed to drop test ClickHouse database");
        }
    }

    /// Saves the ClickHouse instances `databases` (encore name -> instance)
    /// a fixture's setup ran against as the fixture's: merged, and, where the
    /// daemon keeps the test server between runs, marked the fixture's for
    /// the next run of this source. Returns what the manifest records of
    /// them, and what the fixture's status should say: on a server that
    /// doesn't clone, a fixture saves nothing of ClickHouse.
    async fn save_clickhouse_fixture(
        &self,
        meta: Option<&AppProto>,
        name: &str,
        databases: &HashMap<String, String>,
    ) -> Result<
        (
            HashMap<String, String>,
            HashMap<String, (String, String)>,
            String,
        ),
        ProvisionError,
    > {
        use super::infra::clickhouse::setup;
        let mut using = self.clickhouse.lock().await;
        let Some(server) = using.server.clone().filter(|_| !databases.is_empty()) else {
            return Ok(Default::default());
        };
        if !server.clones {
            let note = format!(
                "ClickHouse databases ({}) are not saved with the fixture: this ClickHouse build can't clone databases, so their instances start freshly migrated",
                databases.keys().cloned().collect::<Vec<_>>().join(", ")
            );
            if !std::mem::replace(&mut using.said_no_fixtures, true) {
                tracing::info!(fixture = name, "test fixture: {note}");
            }
            return Ok((HashMap::new(), HashMap::new(), note));
        }
        let ch = |e: &dyn std::fmt::Display| ProvisionError::ClickHouse(e.to_string());
        let mut manifest = HashMap::new();
        for (encore_name, database) in databases {
            setup::optimize(&server, database)
                .await
                .map_err(|e| ch(&e))?;
            if self.keeps_cluster() {
                let migrations = match meta {
                    Some(meta) => Self::clickhouse_hash(meta, encore_name, &mut using)?,
                    None => using.hashes.get(encore_name).cloned().unwrap_or_default(),
                };
                setup::mark_database(
                    &server,
                    database,
                    &TestMark::Fixture {
                        fingerprint: self.fingerprint.clone(),
                        name: name.to_string(),
                        database: encore_name.clone(),
                        migrations: migrations.clone(),
                    },
                )
                .await
                .map_err(|e| ch(&e))?;
                manifest.insert(encore_name.clone(), (database.clone(), migrations));
                // It outlives the run, for the next run of this source.
                using.created.retain(|db| db != database);
            }
        }
        Ok((databases.clone(), manifest, String::new()))
    }

    /// Whether the ClickHouse databases a fixture an earlier run saved
    /// (`saved`: encore name -> database and migrations hash) still stand:
    /// each is on the test server, marked the fixture's, and built on the
    /// migrations the database has now. Those that are there are dropped if
    /// not.
    async fn clickhouse_fixture_stands(
        &self,
        meta: &AppProto,
        name: &str,
        saved: &HashMap<String, (String, String)>,
    ) -> bool {
        use super::infra::clickhouse::setup;
        let mut using = self.clickhouse.lock().await;
        let Ok(server) = self.clickhouse_server(meta, &mut using).await else {
            return false;
        };
        let Ok(marked) = setup::marked_databases(&server).await else {
            return false;
        };
        let mut stands = server.clones;
        for (encore_name, (database, migrations)) in saved {
            let mark = TestMark::Fixture {
                fingerprint: self.fingerprint.clone(),
                name: name.to_string(),
                database: encore_name.clone(),
                migrations: migrations.clone(),
            };
            let current = Self::clickhouse_hash(meta, encore_name, &mut using).ok();
            stands &= marked.iter().any(|(db, m)| db == database && *m == mark)
                && current.as_ref() == Some(migrations);
        }
        if !stands {
            for (database, _) in saved.values() {
                let _ = setup::drop_database(&server, database).await;
            }
        }
        stands
    }

    /// Ensures the object-storage emulator is running and returns its endpoint.
    async fn ensure_gcs(&self) -> Result<String, ProvisionError> {
        let mut guard = self.gcs.lock().await;
        if guard.is_none() {
            // Test buckets are not swept.
            *guard = Some(start_objects_emulator(self.objects_dir.clone(), false).await?);
        }
        Ok(guard.as_ref().expect("just initialized").endpoint())
    }

    /// Provisions a bucket instance (a per-instance key prefix on the shared
    /// emulator) and returns its `RuntimeConfig` delta, with the directory the
    /// emulator keeps the instance's objects in. If the fixture `fixture` is
    /// named and saved objects for the bucket, the instance starts with a copy
    /// of them; else it starts empty.
    async fn provision_bucket(
        &self,
        meta: &AppProto,
        encore_name: &str,
        instance_id: &str,
        fixture: &str,
    ) -> Result<(RuntimeConfig, PathBuf), ProvisionError> {
        let bucket = meta
            .data
            .resources
            .as_ref()
            .and_then(|r| r.buckets.get(encore_name))
            .ok_or_else(|| ProvisionError::UnknownBucket(encore_name.to_string()))?;
        // The id becomes a directory of the emulator's.
        let plain = !instance_id.is_empty()
            && instance_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if !plain {
            return Err(ProvisionError::InvalidInstanceId(instance_id.to_string()));
        }
        let endpoint = self.ensure_gcs().await?;
        // The bucket itself, which every instance is a prefix of: without it
        // an instance nothing was uploaded to cannot even be listed.
        if let Some(server) = self.gcs.lock().await.as_ref() {
            server.emu().init_bucket(encore_name).await?;
            server
                .emu()
                .store()
                .set_bucket_settings(encore_name, bucket_settings(bucket))
                .await?;
        }
        let objects = self.objects_dir.join(encore_name).join(instance_id);
        if !fixture.is_empty() {
            let saved = self
                .fixture_source(fixture, |saved| saved.buckets.get(encore_name).cloned())
                .await?;
            if let Some(saved) = saved {
                let to = objects.clone();
                blocking(move || gcs::clone_tree(&saved, &to))
                    .await
                    .map_err(|e| ProvisionError::FixtureStore(fixture.to_string(), e))?;
            }
        }
        let delta = bucket_delta(
            bucket,
            &endpoint,
            &endpoint,
            Some(format!("{instance_id}/")),
            &format!("test:{instance_id}"),
        );
        Ok((delta, objects))
    }

    /// Ensures the NSQ server is running and returns its host (`host:port`).
    async fn ensure_nsq(&self) -> Result<String, ProvisionError> {
        let mut guard = self.nsq.lock().await;
        if guard.is_none() {
            *guard = Some(start_pubsub_server(&[]).await?);
        }
        Ok(guard.as_ref().expect("just initialized").endpoint())
    }

    /// Provisions a pubsub topic instance and returns its `RuntimeConfig` delta.
    async fn provision_topic(
        &self,
        meta: &AppProto,
        encore_name: &str,
        instance_id: &str,
    ) -> Result<RuntimeConfig, ProvisionError> {
        let topic = meta
            .data
            .resources
            .as_ref()
            .and_then(|r| r.pubsub_topics.get(encore_name))
            .ok_or_else(|| ProvisionError::UnknownTopic(encore_name.to_string()))?;
        let host = self.ensure_nsq().await?;
        Ok(pubsub_topic_delta(
            topic,
            test_nsq_name(encore_name, instance_id),
            &host,
            &format!("test:{instance_id}"),
        ))
    }

    /// Provisions a pubsub subscription instance (pre-creating its NSQ channel so
    /// messages are retained) and returns its `RuntimeConfig` delta.
    async fn provision_subscription(
        &self,
        meta: &AppProto,
        topic_encore_name: &str,
        subscription_name: &str,
        instance_id: &str,
    ) -> Result<RuntimeConfig, ProvisionError> {
        // The delta carries the subscription's delivery parameters, read from
        // the parsed metadata.
        let sub = meta
            .data
            .resources
            .as_ref()
            .and_then(|r| {
                r.pubsub_subscriptions
                    .values()
                    .find(|s| s.topic == topic_encore_name && s.name == subscription_name)
            })
            .ok_or_else(|| {
                ProvisionError::UnknownSubscription(
                    topic_encore_name.to_string(),
                    subscription_name.to_string(),
                )
            })?;

        let topic = meta
            .data
            .resources
            .as_ref()
            .and_then(|r| r.pubsub_topics.get(topic_encore_name))
            .ok_or_else(|| ProvisionError::UnknownTopic(topic_encore_name.to_string()))?;
        let host = self.ensure_nsq().await?;
        let topic_cloud = test_nsq_name(topic_encore_name, instance_id);
        let sub_cloud = test_nsq_name(subscription_name, instance_id);
        if let Some(server) = self.nsq.lock().await.as_ref() {
            server.nsqd().create_channel(&topic_cloud, &sub_cloud);
        }
        Ok(pubsub_subscription_delta(
            sub,
            topic,
            test_nsq_name(&sub.topic, instance_id),
            test_nsq_name(&sub.name, instance_id),
            &host,
            &format!("test:{instance_id}"),
        ))
    }

    /// Provisions a cache cluster instance (a namespace of the shared Redis
    /// server, started if it is not running) and returns its `RuntimeConfig`
    /// delta and the namespace, to drop when the instance is released. If the
    /// fixture `fixture` is named and saved a namespace for the cluster, the
    /// instance starts as a copy of it; else it starts empty.
    ///
    /// The namespace is named for the cluster as well as the instance: one
    /// process's instance id is shared by all of its clusters, and each is to
    /// have keys and channels of its own.
    async fn provision_cache(
        &self,
        meta: &AppProto,
        encore_name: &str,
        instance_id: &str,
        fixture: &str,
    ) -> Result<(RuntimeConfig, String), ProvisionError> {
        if !meta
            .data
            .resources
            .as_ref()
            .is_some_and(|r| redis_names(r).contains(&encore_name))
        {
            return Err(ProvisionError::UnknownCacheCluster(encore_name.to_string()));
        }
        let namespace = format!("{instance_id}.{encore_name}");
        let saved = match fixture {
            "" => None,
            fixture => {
                self.fixture_source(fixture, |saved| saved.redis.get(encore_name).cloned())
                    .await?
            }
        };
        let mut guard = self.redis.lock().await;
        if guard.is_none() {
            *guard = Some(redis::Server::start().await?);
        }
        let server = guard.as_ref().expect("just initialized");
        match saved {
            Some(saved) => server.fork_namespace(&saved, &namespace),
            None => server.create_namespace(&namespace),
        }
        let delta = cache_cluster_delta(
            encore_name,
            &server.endpoint(),
            RedisPlace::Namespace(&namespace),
            &format!("test:{instance_id}"),
        );
        Ok((delta, namespace))
    }

    /// Drops a cache cluster instance's namespace, and what it stores.
    async fn drop_cache_namespace(&self, namespace: &str) {
        if let Some(server) = self.redis.lock().await.as_ref() {
            server.drop_namespace(namespace);
        }
    }

    /// Takes the run off its cluster's list. If that leaves the cluster with
    /// no run, it is destroyed once it has stood idle for [`CLUSTER_IDLE`] — or
    /// at once if the daemon is shutting down — unless a run starts using it
    /// first. A cluster the driver cannot destroy stays.
    fn leave_cluster(&self, shutdown: &CancellationToken) {
        let cluster = self.cluster().clone();
        let idle = {
            let mut active = cluster.active();
            active.remove(&self.owner);
            active.is_empty()
        };
        if !idle || self.conn.get().is_none() {
            return;
        }
        destroy_when_idle(
            cluster,
            self.infra.postgres().clone(),
            self.cluster_id.clone(),
            shutdown.clone(),
        );
    }

    /// Tears down the run's shared infrastructure once its last stream ends.
    pub(crate) async fn teardown(&self, shutdown: &CancellationToken) {
        tracing::info!(cluster = ?self.cluster_id, "test run: tearing down shared infrastructure");
        // Stop making warm clones, and wait out the ones being made: what is
        // dropped below must be everything the run created.
        self.closed.store(true, Ordering::SeqCst);
        let pools: Vec<Arc<ClonePool>> = self.pools.lock().await.values().cloned().collect();
        for pool in pools {
            drop(pool.filling.lock().await);
        }
        // The run's own databases go with it: its spare clones, and whatever
        // its streams did not release. What it leaves is for the next run —
        // the templates, and the fixtures it saved.
        if let Some(conn) = self.conn.get().cloned() {
            let dbs = std::mem::take(&mut *self.created_dbs.lock().await);
            tracing::debug!(count = dbs.len(), "test run: dropping the run's databases");
            for db in dbs {
                if let Err(e) = self.drop_clone(&conn, &db).await {
                    tracing::warn!(database = db, error = %e, "failed to drop test database");
                }
            }
        }
        self.maintenance.lock().await.clear();
        self.leave_cluster(shutdown);
        // Its ClickHouse instances go too, and its hold on the server.
        let using = std::mem::take(&mut *self.clickhouse.lock().await);
        if let Some(server) = &using.server {
            for db in &using.created {
                if let Err(e) = super::infra::clickhouse::setup::drop_database(server, db).await {
                    tracing::warn!(database = db, error = %e, "failed to drop test ClickHouse database");
                }
            }
        }
        drop(using);
        if let Some(server) = self.gcs.lock().await.take() {
            tracing::debug!("test run: shutting down object-storage emulator");
            server.shutdown().await;
        }
        if let Some(server) = self.nsq.lock().await.take() {
            tracing::debug!("test run: shutting down pubsub (NSQ) server");
            server.shutdown().await;
        }
        if let Some(server) = self.redis.lock().await.take() {
            tracing::debug!("test run: shutting down cache (Redis) server");
            server.shutdown().await;
        }
        // A run that keeps no fixtures past itself stored its own beside it.
        let _ = std::fs::remove_dir_all(self.run_fixtures_dir());
        if self.objects_dir.exists()
            && let Err(e) = std::fs::remove_dir_all(&self.objects_dir)
        {
            tracing::warn!(dir = %self.objects_dir.display(), error = %e, "failed to remove test objects dir");
        }
    }
}

/// A resource instance created on a stream, with what is needed to tear it down.
struct InstanceRecord {
    delta: RuntimeConfig,
    /// The cloned physical database to drop when the instance is released (SQL).
    sql_clone: Option<String>,
    /// The directory holding the instance's objects, to remove when it is
    /// released (bucket).
    objects: Option<PathBuf>,
    /// The namespace of the Redis server to drop when the instance is
    /// released (cache cluster).
    cache_namespace: Option<String>,
    /// The ClickHouse instance database to drop when the instance is
    /// released.
    clickhouse_db: Option<String>,
}

impl InstanceRecord {
    /// Tears down what the instance holds.
    async fn release(self, run: &TestRun) {
        if let Some(clone) = self.sql_clone {
            run.drop_sql_clone(&clone).await;
        }
        if let Some(objects) = self.objects {
            let _ = blocking(move || match std::fs::remove_dir_all(objects) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            })
            .await;
        }
        if let Some(namespace) = self.cache_namespace {
            run.drop_cache_namespace(&namespace).await;
        }
        if let Some(db) = self.clickhouse_db {
            run.drop_clickhouse(&db).await;
        }
    }
}

/// Per-stream state: the joined run, the parsed metadata/env, and the instances
/// this stream created.
struct StreamState {
    /// Identifies the stream among its run's.
    id: u64,
    run: Arc<TestRun>,
    key: TestRunKey,
    meta: Arc<AppProto>,
    env: EnvDesc,
    deploy_id: String,
    /// Behind a lock because instances are provisioned concurrently (see
    /// [`drive_stream`]). Never held across an await.
    instances: std::sync::Mutex<HashMap<InstanceKey, InstanceRecord>>,
}

type InstanceKey = (i32, String, String, String);

impl StreamState {
    fn instances(&self) -> std::sync::MutexGuard<'_, HashMap<InstanceKey, InstanceRecord>> {
        self.instances.lock().unwrap()
    }

    fn instance_key(req: &pb::CreateInstanceRequest, instance_id: &str) -> InstanceKey {
        (
            req.kind,
            req.encore_name.clone(),
            req.subscription_name.clone(),
            instance_id.to_string(),
        )
    }

    /// Provisions (or returns the cached) instance for a `CreateInstanceRequest`.
    async fn create_instance(
        &self,
        req: &pb::CreateInstanceRequest,
    ) -> Result<(InstanceKey, RuntimeConfig), ProvisionError> {
        // Every instance is uniquely identified by the runtime; there is no
        // shared "default" instance.
        let instance_id = req.instance_id.as_str();
        let key = Self::instance_key(req, instance_id);
        let existing = self.instances().get(&key).map(|rec| rec.delta.clone());
        if let Some(delta) = existing {
            tracing::debug!(
                kind = ?req.kind(),
                encore_name = %req.encore_name,
                instance = instance_id,
                "test orchestration: reusing existing resource instance"
            );
            return Ok((key, delta));
        }
        tracing::info!(
            kind = ?pb::ResourceKind::try_from(req.kind).unwrap_or_default(),
            encore_name = %req.encore_name,
            instance = instance_id,
            "test orchestration: provisioning resource instance"
        );

        let mut objects = None;
        let mut cache_namespace = None;
        let mut clickhouse_db = None;
        let (delta, sql_clone) = match pb::ResourceKind::try_from(req.kind) {
            Ok(pb::ResourceKind::SqlDatabase) => {
                let (delta, clone) = self
                    .run
                    .provision_sql(
                        &self.meta,
                        &self.env,
                        &self.deploy_id,
                        &req.encore_name,
                        instance_id,
                        &req.fixture,
                    )
                    .await?;
                (delta, Some(clone))
            }
            Ok(pb::ResourceKind::Bucket) => {
                let (delta, dir) = self
                    .run
                    .provision_bucket(&self.meta, &req.encore_name, instance_id, &req.fixture)
                    .await?;
                objects = Some(dir);
                (delta, None)
            }
            Ok(pb::ResourceKind::PubsubTopic) => (
                self.run
                    .provision_topic(&self.meta, &req.encore_name, instance_id)
                    .await?,
                None,
            ),
            Ok(pb::ResourceKind::PubsubSubscription) => (
                self.run
                    .provision_subscription(
                        &self.meta,
                        &req.encore_name,
                        &req.subscription_name,
                        instance_id,
                    )
                    .await?,
                None,
            ),
            Ok(pb::ResourceKind::CacheCluster) => {
                let (delta, namespace) = self
                    .run
                    .provision_cache(&self.meta, &req.encore_name, instance_id, &req.fixture)
                    .await?;
                cache_namespace = Some(namespace);
                (delta, None)
            }
            Ok(pb::ResourceKind::ClickhouseDatabase) => {
                let (delta, db) = self
                    .run
                    .provision_clickhouse(
                        &self.meta,
                        &self.env,
                        &self.deploy_id,
                        &req.encore_name,
                        instance_id,
                        &req.fixture,
                    )
                    .await?;
                clickhouse_db = Some(db);
                (delta, None)
            }
            _ => return Err(ProvisionError::UnknownKind),
        };

        self.instances().insert(
            key.clone(),
            InstanceRecord {
                delta: delta.clone(),
                sql_clone,
                objects,
                cache_namespace,
                clickhouse_db,
            },
        );
        Ok((key, delta))
    }

    /// Releases a single instance (e.g. at the end of a test), tearing down its
    /// per-instance resources.
    async fn release_instance(
        &self,
        req: &pb::ReleaseInstanceRequest,
        drops: &mut tokio::task::JoinSet<()>,
    ) {
        let instance_id = req.instance_id.as_str();
        let key = (
            req.kind,
            req.encore_name.clone(),
            String::new(),
            instance_id.to_string(),
        );
        // Subscriptions carry their name in the third key slot; try both.
        let rec = {
            let mut instances = self.instances();
            instances.remove(&key).or_else(|| {
                let alt = instances
                    .keys()
                    .find(|(k, n, _, i)| {
                        *k == req.kind && n == &req.encore_name && i == instance_id
                    })
                    .cloned();
                alt.and_then(|k| instances.remove(&k))
            })
        };
        if let Some(rec) = rec {
            tracing::debug!(
                encore_name = %req.encore_name,
                instance = instance_id,
                "test orchestration: releasing resource instance"
            );
            // The mapping is gone and the physical name is never reused.
            // Let the next request take a ready clone during DROP DATABASE.
            // Other resources may reuse names and must be released in order.
            if rec.sql_clone.is_some() {
                if drops.len() >= MAX_PENDING_DROPS {
                    drops.join_next().await;
                }
                let run = self.run.clone();
                drops.spawn(async move { rec.release(&run).await });
            } else {
                rec.release(&self.run).await;
            }
        }
    }

    /// Saves the instances created under `req.instance_id` as a fixture. They
    /// leave the stream's hands: the run keeps them until it ends.
    async fn save_fixture(
        &self,
        req: &pb::SaveFixtureRequest,
    ) -> Result<(Vec<ResponseTx>, String), ProvisionError> {
        // Databases, buckets and Redis have state a fixture saves; a fork
        // starts the other kinds from their initial state.
        let mut databases = HashMap::new();
        let mut buckets = Vec::new();
        let mut redis = HashMap::new();
        let mut clickhouse = HashMap::new();
        let mut keys = Vec::new();
        for (key, rec) in self.instances().iter() {
            if key.3 != req.instance_id {
                continue;
            }
            keys.push(key.clone());
            if let Some(clone) = &rec.sql_clone {
                databases.insert(key.1.clone(), clone.clone());
            }
            if let Some(objects) = &rec.objects {
                buckets.push((key.1.clone(), objects.clone()));
            }
            if let Some(namespace) = &rec.cache_namespace {
                redis.insert(key.1.clone(), namespace.clone());
            }
            if let Some(database) = &rec.clickhouse_db {
                clickhouse.insert(key.1.clone(), database.clone());
            }
        }
        let saved = self
            .run
            .save_fixture(
                &req.name,
                self.id,
                &req.parent,
                databases,
                buckets,
                redis,
                clickhouse,
                Some(self.meta.as_ref()),
            )
            .await?;
        // What was saved is the fixture's now, and the run's to tear down.
        let mut instances = self.instances();
        for key in keys {
            instances.remove(&key);
        }
        Ok(saved)
    }

    /// Tears down every instance this stream still holds (called at stream end).
    async fn teardown_instances(&self) {
        let instances: Vec<InstanceRecord> = self.instances().drain().map(|(_, rec)| rec).collect();
        for rec in instances {
            rec.release(&self.run).await;
        }
    }
}

use super::pb;

/// Resolves an orchestration init's app reference to the app's filesystem
/// root, preferring the app registry (an `<app-id>#<workspace>` ref) and
/// falling back to the client process's working directory. Shared by the test
/// and exec orchestration streams.
// `tonic::Status` is the RPC surface's error type; it is large, but this runs
// once per stream — boxing it would only add noise at every `map_err` site.
pub(crate) fn resolve_app_root(app_ref: &str, working_dir: &str) -> Result<PathBuf, tonic::Status> {
    // A test process its test runner started names no app: it is the one the
    // process runs in, as `encore test` would find it.
    if app_ref.is_empty() {
        return encore_lib::paths::find_app_root(Path::new(working_dir))
            .map(|(root, _)| root)
            .map_err(|err| {
                tonic::Status::not_found(format!(
                    "this test uses Encore infrastructure, but {working_dir} is not inside an \
                     Encore app: {err}"
                ))
            });
    }
    if let Some(registry) = super::app_registry::installed()
        && let Ok(parsed) = super::appref::parse(app_ref)
        && let Ok(Some(workspace)) = registry.find(&parsed.app_id, &parsed.worktree)
    {
        return Ok(PathBuf::from(workspace.root));
    }
    // Fallback: the client process's working directory, if it is a valid app root.
    let cwd = PathBuf::from(working_dir);
    if !working_dir.is_empty() && encore_lib::paths::is_app_root(&cwd) {
        return Ok(cwd);
    }
    Err(tonic::Status::not_found(format!(
        "could not resolve app for {app_ref:?}; run via `encore test` / `encore exec`"
    )))
}

/// The filters of the app's subscriptions, for a test process to hand each
/// subscription only the messages it would receive.
pub(crate) fn subscription_filters(meta: &AppProto) -> Vec<crate::daemon::pb::SubscriptionFilter> {
    let Some(resources) = meta.data.resources.as_ref() else {
        return Vec::new();
    };
    let mut filters: Vec<_> = resources
        .pubsub_subscriptions
        .values()
        .filter_map(|sub| {
            Some(crate::daemon::pb::SubscriptionFilter {
                topic: sub.topic.clone(),
                subscription: sub.name.clone(),
                source: sub.filter.as_ref()?.source.clone(),
                filter: sub.filter.clone(),
            })
        })
        .collect();
    filters.sort_by(|a, b| (&a.topic, &a.subscription).cmp(&(&b.topic, &b.subscription)));
    filters
}

/// An app as a test or exec stream reads it from its checkout's parse.
pub(crate) struct ParsedApp {
    pub meta: Arc<AppProto>,
    /// The content fingerprint of its source.
    pub fingerprint: u64,
    /// Its system test suites, which are not in the proto.
    pub suites: Vec<encore_parser::ir::Suite>,
    /// What each suite's code uses of the app, which is not either.
    pub suite_usage: Vec<encore_parser::ir::SuiteUsage>,
}

/// The app's metadata proto and content fingerprint, and its suites, from
/// its checkout's parse (see [`Registry::revision`]): every test and exec stream
/// of an app reads the one parse.
// See `resolve_app_root` for why the large `tonic::Status` is fine here.
pub(crate) async fn parse_app(
    workspaces: &Arc<Registry>,
    app_root: &Path,
) -> Result<ParsedApp, tonic::Status> {
    // Wait for pending edits, then use one published revision for both
    // the metadata and the fingerprint that selects shared test resources.
    let revision = workspaces.revision(app_root).await?;
    if revision.is_empty() {
        return Err(tonic::Status::failed_precondition(format!(
            "no source files found in {}",
            app_root.display()
        )));
    }
    let errors: Vec<&str> = revision
        .snapshot
        .parser_diagnostics()
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .map(|d| d.message.as_str())
        .collect();
    if !errors.is_empty() {
        return Err(tonic::Status::failed_precondition(format!(
            "the application has {} error(s):\n{}",
            errors.len(),
            errors.join("\n")
        )));
    }
    let out = &revision.snapshot.output;
    Ok(ParsedApp {
        meta: revision.plain.meta.clone(),
        fingerprint: out.content_identity(),
        suites: out.metadata.suites.clone(),
        suite_usage: out.metadata.suite_usage.clone(),
    })
}

/// Builds the `TestRun` for a freshly-resolved test run.
// See `resolve_app_root` for why the large `tonic::Status` is fine here.
pub(crate) fn build_test_run(
    app_root: &Path,
    fingerprint: u64,
) -> Result<Arc<TestRun>, tonic::Status> {
    // Unique among the runs of this daemon and, by the pid, of any other that
    // has used the cluster.
    static NEXT_RUN: AtomicU64 = AtomicU64::new(0);
    let owner = format!(
        "r{}x{}",
        base32_u64(std::process::id() as u64),
        base32_u64(NEXT_RUN.fetch_add(1, Ordering::Relaxed))
    );

    let config = ResolvedSettings::for_app(app_root)
        .map_err(|e| tonic::Status::internal(format!("failed to load app config: {e}")))?;
    let driver = config.postgres_driver().map_err(|e| {
        tonic::Status::invalid_argument(format!("invalid Postgres driver config: {e}"))
    })?;
    let clickhouse = config
        .clickhouse_driver()
        .map_err(|e| tonic::Status::invalid_argument(e.to_string()))?;
    let infra = InfraManager::from_config(&driver).with_clickhouse_driver(clickhouse);
    let cluster_id = test_cluster_id(app_root);
    // The emulator's data is the run's own, though the cluster is shared.
    let objects_base = objects_data_dir_for(&cluster_id);
    let objects_dir = objects_base.join(&owner);
    Ok(Arc::new(TestRun {
        cluster_id,
        owner,
        fingerprint: base32_u64(fingerprint),
        cluster: std::sync::OnceLock::new(),
        infra,
        leases: AtomicUsize::new(0),
        conn: OnceCell::new(),
        service_roles: OnceCell::new(),
        templates: Mutex::new(HashMap::new()),
        hashes: Mutex::new(HashMap::new()),
        persisted: Mutex::new(HashMap::new()),
        manifests: OnceCell::new(),
        objects_base,
        pools: Mutex::new(HashMap::new()),
        maintenance: Mutex::new(Vec::new()),
        next_clone: AtomicU64::new(0),
        fixtures: Mutex::new(HashMap::new()),
        reflink: OnceCell::new(),
        closed: AtomicBool::new(false),
        gcs: Mutex::new(None),
        nsq: Mutex::new(None),
        redis: Mutex::new(None),
        objects_dir,
        created_dbs: Mutex::new(Vec::new()),
        clickhouse: Mutex::new(ClickHouseUse::default()),
    }))
}

/// The id of a stream opened now, among the streams of every run: what a
/// run knows the stream building a fixture by.
pub(crate) fn next_stream() -> u64 {
    static NEXT_STREAM: AtomicU64 = AtomicU64::new(0);
    NEXT_STREAM.fetch_add(1, Ordering::Relaxed)
}

fn fixture_status(
    name: &str,
    state: pb::fixture_status::State,
    message: &str,
) -> pb::TestOrchestrationResponse {
    resp(pb::test_orchestration_response::Msg::FixtureStatus(
        pb::FixtureStatus {
            name: name.to_string(),
            state: state as i32,
            message: message.to_string(),
        },
    ))
}

fn resp(msg: pb::test_orchestration_response::Msg) -> pb::TestOrchestrationResponse {
    pb::TestOrchestrationResponse { msg: Some(msg) }
}

/// Everything a `TestOrchestration` stream needs after the initial handshake:
/// the joined (ref-counted) test run under its registry key, plus the resolved
/// + parsed app's config-generation inputs.
pub(crate) struct StreamParams {
    pub registry: Arc<TestRunRegistry>,
    pub run: Arc<TestRun>,
    pub key: TestRunKey,
    pub meta: Arc<AppProto>,
    pub env: EnvDesc,
    pub deploy_id: String,
}

/// Waits for every instance being provisioned to be answered.
async fn settle(
    creates: &mut tokio::task::JoinSet<InstanceKey>,
    creating: &mut HashSet<InstanceKey>,
) {
    while creates.join_next().await.is_some() {}
    creating.clear();
}

/// Drives a single `TestOrchestration` stream after the initial handshake.
///
/// The stream provisions instances on demand until the client disconnects,
/// then tears down this stream's instances and, if it was the run's last
/// stream, the run's shared infrastructure.
///
/// Instances are provisioned concurrently: a test process runs its tests in
/// parallel, and one test's database being cloned must not hold up another's.
/// Each `CreateInstance` is answered by a task of its own. Everything else is
/// handled in the order it arrives, and a request about an instance that is
/// still being provisioned — to release it, to save it as a fixture, or to
/// create it a second time — first waits for it. Released SQL clones are
/// detached in order, then dropped concurrently before the stream ends.
pub(crate) async fn drive_stream(
    params: StreamParams,
    mut inbound: tonic::Streaming<pb::TestOrchestrationRequest>,
    tx: tokio::sync::mpsc::Sender<Result<pb::TestOrchestrationResponse, tonic::Status>>,
    shutdown: CancellationToken,
) {
    let StreamParams {
        registry,
        run,
        key,
        meta,
        env,
        deploy_id,
    } = params;
    let state = Arc::new(StreamState {
        id: next_stream(),
        run,
        key: key.clone(),
        meta,
        env,
        deploy_id,
        instances: Default::default(),
    });
    // The instances being provisioned, and the tasks doing it. A key stays in
    // `creating` until its task is reaped, which may be a while after it
    // answered: waiting for one that has is harmless.
    let mut creates: tokio::task::JoinSet<InstanceKey> = tokio::task::JoinSet::new();
    let mut creating: HashSet<InstanceKey> = HashSet::new();
    let mut drops = tokio::task::JoinSet::new();

    loop {
        tokio::select! {
            // The daemon is shutting down: end the stream so its instances (and
            // the run, if we're the last stream) are torn down below.
            _ = shutdown.cancelled() => {
                tracing::info!(fingerprint = base32_u64(key.1), "test orchestration: daemon shutting down, ending test stream");
                break;
            }
            msg = inbound.message() => match msg {
                Ok(Some(req)) => match req.msg {
                    Some(pb::test_orchestration_request::Msg::CreateInstance(create)) => {
                        let key = StreamState::instance_key(&create, &create.instance_id);
                        if creating.contains(&key) {
                            settle(&mut creates, &mut creating).await;
                        }
                        creating.insert(key.clone());
                        let state = state.clone();
                        let tx = tx.clone();
                        creates.spawn(async move {
                            let out = match state.create_instance(&create).await {
                                Ok((_, delta)) => resp(pb::test_orchestration_response::Msg::InstanceReady(
                                    pb::InstanceReady {
                                        kind: create.kind,
                                        encore_name: create.encore_name,
                                        instance_id: create.instance_id,
                                        runtime_config_delta: Some(delta),
                                    },
                                )),
                                // The failure is this request's alone: the others
                                // the runtime has outstanding are still to be answered.
                                Err(e) => resp(pb::test_orchestration_response::Msg::Error(
                                    pb::OrchestrationError {
                                        message: e.to_string(),
                                        fatal: false,
                                        instance: Some(pb::FailedInstance {
                                            kind: create.kind,
                                            encore_name: create.encore_name,
                                            instance_id: create.instance_id,
                                        }),
                                    },
                                )),
                            };
                            // A client that is gone is noticed by the stream's loop.
                            let _ = tx.send(Ok(out)).await;
                            key
                        });
                    }
                    Some(pb::test_orchestration_request::Msg::ReleaseInstance(release)) => {
                        let being_created = creating.iter().any(|(kind, name, _, instance)| {
                            *kind == release.kind
                                && *name == release.encore_name
                                && *instance == release.instance_id
                        });
                        if being_created {
                            settle(&mut creates, &mut creating).await;
                        }
                        state.release_instance(&release, &mut drops).await;
                    }
                    Some(pb::test_orchestration_request::Msg::AcquireFixture(acquire)) => {
                        use pb::fixture_status::State;
                        let reply = match state.run.acquire_fixture(&state.meta, &acquire.name, state.id, &tx).await {
                            FixtureReply::Ready => State::Ready,
                            FixtureReply::Build => State::Build,
                            FixtureReply::Wait => continue,
                        };
                        if tx.send(Ok(fixture_status(&acquire.name, reply, ""))).await.is_err() {
                            break;
                        }
                    }
                    Some(pb::test_orchestration_request::Msg::SaveFixture(save)) => {
                        use pb::fixture_status::State;
                        // The fixture is every instance created under the id.
                        settle(&mut creates, &mut creating).await;
                        let (out, waiters) = match state.save_fixture(&save).await {
                            Ok((waiters, note)) => (fixture_status(&save.name, State::Ready, &note), waiters),
                            Err(e) => {
                                let message = e.to_string();
                                tracing::warn!(fixture = %save.name, error = %message, "test fixture: could not save");
                                let waiters = state.run.fail_fixture(&save.name, state.id).await;
                                (fixture_status(&save.name, State::Failed, &message), waiters)
                            }
                        };
                        for waiter in waiters {
                            let _ = waiter.send(Ok(out.clone())).await;
                        }
                        if tx.send(Ok(out)).await.is_err() {
                            break;
                        }
                    }
                    Some(pb::test_orchestration_request::Msg::FailFixture(fail)) => {
                        tracing::info!(fixture = %fail.name, error = %fail.message, "test fixture: its setup failed");
                        let out = fixture_status(&fail.name, pb::fixture_status::State::Failed, &fail.message);
                        for waiter in state.run.fail_fixture(&fail.name, state.id).await {
                            let _ = waiter.send(Ok(out.clone())).await;
                        }
                    }
                    // A second Init or an empty message: ignore.
                    _ => {}
                },
                // Client closed its write half or errored: end the stream.
                _ => break,
            },
            // Client fully disconnected: nothing left to relay to.
            _ = tx.closed() => break,
            Some(done) = creates.join_next(), if !creates.is_empty() => {
                if let Ok(key) = done {
                    creating.remove(&key);
                }
            }
        }
    }

    // What is still being provisioned is this stream's to tear down too.
    settle(&mut creates, &mut creating).await;

    // Tear down this stream's instances, then the run if we were the last stream.
    tracing::info!(
        fingerprint = base32_u64(key.1),
        instances = state.instances().len(),
        "test orchestration: stream closed, tearing down its instances"
    );
    // Whoever waits for a fixture this stream was building hears it is not coming.
    for name in state.run.fixtures_built_by(state.id).await {
        let out = fixture_status(
            &name,
            pb::fixture_status::State::Failed,
            "test process building the fixture exited before finishing",
        );
        for waiter in state.run.fail_fixture(&name, state.id).await {
            let _ = waiter.send(Ok(out.clone())).await;
        }
    }
    state.teardown_instances().await;
    // Keep our lease until no drop can race the run's final cleanup.
    while drops.join_next().await.is_some() {}
    if let Some(run) = registry.release(&key).await {
        tracing::info!(
            fingerprint = base32_u64(key.1),
            "test run: last stream ended, tearing down shared infrastructure"
        );
        run.teardown(&shutdown).await;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[tokio::test]
    async fn streams_share_metadata_until_the_source_changes() {
        let dir = tempfile::tempdir().unwrap();
        let root = encore_lib::paths::canonicalize(dir.path()).unwrap();
        let registry = Registry::for_tests();
        std::fs::write(
            root.join("encore.service.json"),
            r#"{"name":"web","lang":"typescript"}"#,
        )
        .unwrap();
        let file = root.join("web.ts");
        let source = r#"import { Bucket } from "@encore.dev/sdk/storage/objects";
export const a = new Bucket("uploads");
"#;
        std::fs::write(&file, source).unwrap();
        let first = parse_app(&registry, &root).await.unwrap();
        let again = parse_app(&registry, &root).await.unwrap();
        assert!(Arc::ptr_eq(&first.meta, &again.meta));
        assert_eq!(first.fingerprint, again.fingerprint);

        // A stream started immediately after a save sees the new revision.
        std::fs::write(&file, source.replace("uploads", "images")).unwrap();
        let next = parse_app(&registry, &root).await.unwrap();
        assert_ne!(first.fingerprint, next.fingerprint);
        assert!(
            next.meta
                .data
                .resources
                .as_ref()
                .unwrap()
                .buckets
                .contains_key("images")
        );
        assert!(
            first
                .meta
                .data
                .resources
                .as_ref()
                .unwrap()
                .buckets
                .contains_key("uploads")
        );

        std::fs::write(
            &file,
            format!("{source}export const b = new Bucket(\"uploads\");\n"),
        )
        .unwrap();
        let err = parse_app(&registry, &root)
            .await
            .err()
            .expect("duplicate bucket");
        assert_eq!(err.code(), tonic::Code::FailedPrecondition);
        assert!(
            err.message()
                .starts_with("the application has 1 error(s):\n"),
            "{err}"
        );
        assert!(err.message().contains("uploads"));
    }

    #[tokio::test]
    async fn sql_releases_detach_before_drop_and_reuse_maintenance_sessions() {
        use crate::daemon::infra::postgres::{Driver, NativeDriver};

        let Some(install) = encore_lib::toolchain::postgres_path()
            .ok()
            .filter(|root| root.join("bin").join("postgres").is_file())
        else {
            eprintln!("skipping SQL release test: set ENCORE_POSTGRES_ROOT");
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let root = encore_lib::paths::canonicalize(tmp.path()).unwrap();
        std::fs::write(root.join("encore.app.json"), "{}").unwrap();
        let run = build_test_run(&root, 42).unwrap();
        let driver = NativeDriver::with_dirs(Ok(install), root.join("run"), root.join("cache"));
        let conn = driver
            .create_cluster(&CreateParams::new(run.cluster_id.clone()))
            .await
            .unwrap()
            .config
            .unwrap();
        run.conn.set(conn.clone()).unwrap();
        let state = StreamState {
            id: next_stream(),
            run: run.clone(),
            key: (root, 42),
            meta: Arc::new(AppProto::default()),
            env: EnvDesc::test("app", "app"),
            deploy_id: "d".into(),
            instances: Default::default(),
        };
        let req = pb::ReleaseInstanceRequest {
            kind: pb::ResourceKind::SqlDatabase as i32,
            encore_name: "main".into(),
            instance_id: "i".into(),
        };
        let client = run.maintenance_client(&conn).await.unwrap();
        let mut drops = tokio::task::JoinSet::new();
        for i in 0..=MAX_PENDING_DROPS {
            let db = format!("clone_{i}");
            client
                .batch_execute(&format!("CREATE DATABASE {db}"))
                .await
                .unwrap();
            run.created_dbs.lock().await.push(db.clone());
            state.instances().insert(
                (req.kind, "main".into(), String::new(), "i".into()),
                InstanceRecord {
                    delta: RuntimeConfig::default(),
                    sql_clone: Some(db),
                    objects: None,
                    cache_namespace: None,
                    clickhouse_db: None,
                },
            );
            state.release_instance(&req, &mut drops).await;
            assert!(state.instances().is_empty());
            assert_eq!(drops.len(), (i + 1).min(MAX_PENDING_DROPS));
        }
        while let Some(done) = drops.join_next().await {
            done.unwrap();
        }
        drop(client);
        assert!(run.created_dbs.lock().await.is_empty());
        let idle = run.maintenance.lock().await.len();
        assert!((1..=MAX_PENDING_DROPS).contains(&idle));
        let reused = run.maintenance_client(&conn).await.unwrap();
        assert_eq!(run.maintenance.lock().await.len(), idle - 1);
        assert!(
            reused
                .query("SELECT FROM pg_database WHERE datname LIKE 'clone_%'", &[])
                .await
                .unwrap()
                .is_empty()
        );
        drop(reused);
        run.maintenance.lock().await.clear();
        driver.destroy_cluster(&run.cluster_id).await.unwrap();
    }

    /// The ClickHouse binaries to run the ClickHouse test-mode tests on, each
    /// with whether it clones: stock ClickHouse (`ENCORE_CLICKHOUSE_BIN`),
    /// and Encore's build with `CLONE AS` (`ENCORE_CLICKHOUSE_FORK_BIN`).
    pub(crate) fn clickhouse_binaries() -> Vec<(PathBuf, bool)> {
        [
            ("ENCORE_CLICKHOUSE_BIN", false),
            ("ENCORE_CLICKHOUSE_FORK_BIN", true),
        ]
        .into_iter()
        .filter_map(|(var, clones)| {
            let bin = std::env::var_os(var).filter(|b| !b.is_empty())?;
            Some((PathBuf::from(bin), clones))
        })
        .collect()
    }

    /// An app declaring the ClickHouse database `events`, whose migration
    /// makes a table with a row in it, used by the service `api`.
    fn meta_with_clickhouse(dir: &Path) -> AppProto {
        use encore_lib::metapb::{
            ClickHouseDatabase, ClickHouseDatabaseDef, ClickHouseDatabaseUsage, DbMigration,
            RepoInfo, ResourceUsage, Resources, Service, ServiceDef, click_house_database_usage,
        };
        let migrations = dir.join("migrations");
        std::fs::create_dir_all(&migrations).unwrap();
        let file = migrations.join("1_init.up.sql");
        std::fs::write(
            &file,
            "CREATE TABLE e (id UInt64) ENGINE = MergeTree ORDER BY id;\nINSERT INTO e VALUES (1);",
        )
        .unwrap();
        let mut paths = encore_lib::source_index::IndexBuilder::new();
        let def = ClickHouseDatabaseDef {
            migrations: vec![DbMigration {
                file: paths.intern(&file),
                number: 1,
                description: "init".into(),
                is_up: true,
                ..Default::default()
            }],
            migrations_dir: paths.intern(&migrations),
            ..Default::default()
        };
        let mut meta = AppProto {
            repo: RepoInfo {
                source_index: Some(paths.finish()),
                ..Default::default()
            },
            ..Default::default()
        };
        meta.data.resources = Some(Resources {
            clickhouse_databases: [(
                "events".to_string(),
                ClickHouseDatabase {
                    name: "events".into(),
                    def: Some(def),
                },
            )]
            .into(),
            services: [(
                "api".to_string(),
                Service {
                    name: "api".into(),
                    def: Some(ServiceDef {
                        resource_usage: Some(ResourceUsage {
                            clickhouse_databases: vec![ClickHouseDatabaseUsage {
                                database: "events".into(),
                                records: vec![click_house_database_usage::Record {
                                    operations: vec![
                                        click_house_database_usage::Operation::WriteAccess as i32,
                                    ],
                                    ..Default::default()
                                }],
                            }],
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )]
            .into(),
            ..Default::default()
        });
        meta
    }

    /// What `sql` answers as `encore_app` in `database` on `server`, as text.
    async fn clickhouse_answer(
        server: &crate::daemon::infra::clickhouse::Server,
        database: &str,
        sql: &str,
    ) -> String {
        let client = encore_clickhouse::Client::new(encore_clickhouse::ClientConfig {
            url: server.url(),
            tls: Default::default(),
            max_connections: 0,
            credentials: Some(encore_clickhouse::Credentials {
                user: "encore_app".into(),
                password: crate::daemon::infra::clickhouse::LOCAL_USER_PASSWORD.into(),
            }),
        })
        .unwrap();
        let rows = client
            .query(encore_clickhouse::Request::new(sql).database(database))
            .await
            .unwrap()
            .collect()
            .await
            .unwrap();
        rows.first()
            .and_then(|row| row.first())
            .map(|v| v.display_text())
            .unwrap_or_default()
    }

    /// Test instances of a ClickHouse database: on a server that clones,
    /// clones of a migrated template, and of what a fixture saved; on stock
    /// ClickHouse, each migrated afresh, and a fixture saves nothing of
    /// ClickHouse, which its status says. Runs on each binary at hand.
    #[tokio::test]
    async fn clickhouse_instances_start_from_templates_and_fixtures() {
        use crate::daemon::infra::clickhouse::{Roots, native::NativeDriver, setup};
        for (bin, clones) in clickhouse_binaries() {
            let tmp = tempfile::tempdir().unwrap();
            // Named apart, as the app's test data is kept by its name.
            let app = tmp.path().join(format!(
                "ch-test-{}-{}",
                std::process::id(),
                tmp.path().file_name().unwrap().to_string_lossy()
            ));
            std::fs::create_dir_all(&app).unwrap();
            std::fs::write(app.join("encore.app.json"), "{}").unwrap();
            let driver = Arc::new(NativeDriver::with(
                bin.clone(),
                Roots {
                    run: tmp.path().join("run"),
                    ephemeral: tmp.path().join("cache"),
                },
            ));
            let mut run = Arc::try_unwrap(build_test_run(&app, 7).unwrap())
                .ok()
                .expect("the only reference");
            run.infra = run.infra.clone().with_clickhouse(driver);
            let run = Arc::new(run);
            let meta = meta_with_clickhouse(&app);
            let env = EnvDesc::test("app", "app");

            let (delta, a) = run
                .provision_clickhouse(&meta, &env, "d", "events", "i1", "")
                .await
                .unwrap();
            let infra = delta.infra.unwrap();
            let cluster = &infra.resources.unwrap().clickhouse_clusters[0];
            assert_eq!(cluster.databases[0].cloud_name, a);
            assert_eq!(
                infra.credentials.unwrap().clickhouse_users[0].username,
                "encore_app"
            );
            let server = run.clickhouse.lock().await.server.clone().unwrap();
            assert_eq!(server.clones, clones, "{}", bin.display());
            assert_eq!(
                clickhouse_answer(&server, &a, "SELECT count() FROM e").await,
                "1"
            );

            // Instances are independent of one another.
            let (_, b) = run
                .provision_clickhouse(&meta, &env, "d", "events", "i2", "")
                .await
                .unwrap();
            clickhouse_answer(&server, &a, "INSERT INTO e VALUES (2)").await;
            assert_eq!(
                clickhouse_answer(&server, &b, "SELECT count() FROM e").await,
                "1"
            );
            let marked = setup::marked_databases(&server).await.unwrap();
            let templates = marked
                .iter()
                .filter(|(_, m)| matches!(m, TestMark::Template { .. }))
                .count();
            assert_eq!(templates, usize::from(clones));
            assert!(
                marked
                    .iter()
                    .any(|(db, m)| *db == a && matches!(m, TestMark::Run { .. }))
            );

            // A fixture: its setup's instance, seeded.
            let (tx, _rx) = tokio::sync::mpsc::channel(1);
            assert!(matches!(
                run.acquire_fixture(&meta, "seeded", 1, &tx).await,
                FixtureReply::Build
            ));
            let (_, f) = run
                .provision_clickhouse(&meta, &env, "d", "events", "f1", "")
                .await
                .unwrap();
            clickhouse_answer(
                &server,
                &f,
                "INSERT INTO e SELECT number + 10 FROM numbers(5)",
            )
            .await;
            let (_, note) = run
                .save_fixture(
                    "seeded",
                    1,
                    "",
                    HashMap::new(),
                    Vec::new(),
                    HashMap::new(),
                    [("events".to_string(), f.clone())].into(),
                    Some(&meta),
                )
                .await
                .unwrap();
            let (_, t) = run
                .provision_clickhouse(&meta, &env, "d", "events", "t1", "seeded")
                .await
                .unwrap();
            let rows = clickhouse_answer(&server, &t, "SELECT count() FROM e").await;
            match clones {
                true => {
                    assert_eq!(rows, "6", "an instance of the fixture has its rows");
                    assert!(note.is_empty(), "{note}");
                }
                false => {
                    assert_eq!(rows, "1", "an instance starts migrated");
                    assert!(note.contains("can't clone"), "{note}");
                }
            }

            run.teardown(&CancellationToken::new()).await;
            // What the run kept for a next run that won't come: the app's
            // test data is kept by its name, apart from the test's temp dir.
            let _ = std::fs::remove_dir_all(&run.objects_base);
            let mut dir = run.objects_base.parent();
            while let Some(d) = dir.filter(|d| std::fs::remove_dir(d).is_ok()) {
                dir = d.parent();
            }
            let left: Vec<String> = setup::marked_databases(&server)
                .await
                .unwrap()
                .into_iter()
                .filter(|(_, m)| matches!(m, TestMark::Run { .. }))
                .map(|(db, _)| db)
                .collect();
            assert!(left.is_empty(), "the run's instances go with it: {left:?}");
            crate::daemon::infra::clickhouse::servers::ClickHouseServers::global()
                .stop_now(&run.cluster_id)
                .await
                .unwrap();
        }
    }

    fn meta_with_cache(name: &str) -> AppProto {
        let mut resources = encore_lib::metapb::Resources::default();
        resources.redis_databases.insert(
            name.to_string(),
            encore_lib::metapb::RedisDatabase {
                name: name.to_string(),
                ..Default::default()
            },
        );
        AppProto {
            data: encore_lib::metapb::Data {
                resources: Some(resources),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// A test process is told each filtered subscription's filter, as the
    /// app declares it, and nothing of the others.
    #[test]
    fn a_test_process_is_told_the_subscriptions_filters() {
        use encore_lib::metapb;
        let sub = |topic: &str, name: &str, filter: Option<&str>| metapb::PubSubSubscription {
            topic: topic.into(),
            name: name.into(),
            filter: filter.map(|source| encore_parser::filter_proto(source).unwrap()),
            ..Default::default()
        };
        let mut resources = metapb::Resources::default();
        for (key, s) in [
            (
                "orders.us",
                sub("orders", "us", Some(r#"attrs.region == "us""#)),
            ),
            ("orders.all", sub("orders", "all", None)),
            (
                "orders.eu",
                sub("orders", "eu", Some(r#"attrs.region == "eu""#)),
            ),
        ] {
            resources.pubsub_subscriptions.insert(key.into(), s);
        }
        let meta = AppProto {
            data: metapb::Data {
                resources: Some(resources),
                ..Default::default()
            },
            ..Default::default()
        };
        let told: Vec<_> = subscription_filters(&meta)
            .into_iter()
            .map(|f| {
                let shown = f.filter.as_ref().map(|f| f.source.clone());
                assert_eq!(shown.as_ref(), Some(&f.source), "the tree is sent");
                (f.topic, f.subscription, f.source)
            })
            .collect();
        assert_eq!(
            told,
            [
                (
                    "orders".into(),
                    "eu".into(),
                    r#"attrs.region == "eu""#.into()
                ),
                (
                    "orders".into(),
                    "us".into(),
                    r#"attrs.region == "us""#.into()
                ),
            ]
        );
        assert!(subscription_filters(&AppProto::default()).is_empty());
    }

    /// Two instances of one cluster share the run's Redis server but get a
    /// namespace each; an undeclared cluster is rejected by name.
    #[tokio::test]
    async fn provisions_isolated_cache_instances() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("encore.app.json"), "{}").unwrap();
        let run = build_test_run(tmp.path(), 42).unwrap();
        let meta = meta_with_cache("sessions");

        let (a, a_namespace) = run
            .provision_cache(&meta, "sessions", "i1", "")
            .await
            .unwrap();
        let (b, b_namespace) = run
            .provision_cache(&meta, "sessions", "i2", "")
            .await
            .unwrap();

        let cluster = |cfg: &RuntimeConfig| {
            cfg.infra.clone().unwrap().resources.unwrap().redis_clusters[0].clone()
        };
        assert_eq!(
            cluster(&a).servers[0].host,
            cluster(&b).servers[0].host,
            "instances share the run's one Redis server"
        );
        assert_eq!(
            (a_namespace.as_str(), b_namespace.as_str()),
            ("i1.sessions", "i2.sessions")
        );
        let user =
            |cfg: &RuntimeConfig| match cfg.infra.clone().unwrap().credentials.unwrap().redis_roles
                [0]
            .auth
            .clone()
            {
                Some(encore_lib::runtimepb::redis_role::Auth::Acl(acl)) => acl.username,
                other => panic!("the role authenticates as a user: {other:?}"),
            };
        assert_eq!((user(&a), user(&b)), (a_namespace, b_namespace));

        let err = run
            .provision_cache(&meta, "nope", "i1", "")
            .await
            .expect_err("undeclared cluster");
        assert!(matches!(err, ProvisionError::UnknownCacheCluster(_)));

        // Shut the run's Redis down directly; a full teardown would also try
        // to destroy the (never-created) Postgres test cluster.
        let server = run.redis.lock().await.take();
        if let Some(server) = server {
            server.shutdown().await;
        }
    }

    /// A test cluster driver that says the cluster is running, or that it is
    /// external, and counts what it is asked to destroy.
    struct Destroys {
        running: AtomicBool,
        external: bool,
        destroyed: AtomicUsize,
    }

    impl Destroys {
        fn new(external: bool) -> Arc<Self> {
            Arc::new(Self {
                running: AtomicBool::new(true),
                external,
                destroyed: AtomicUsize::new(0),
            })
        }
    }

    #[async_trait::async_trait]
    impl crate::daemon::infra::postgres::Driver for Destroys {
        async fn create_cluster(
            &self,
            _params: &CreateParams,
        ) -> crate::daemon::infra::postgres::Result<crate::daemon::infra::postgres::ClusterStatus>
        {
            unimplemented!()
        }
        async fn cluster_status(
            &self,
            _id: &ClusterId,
        ) -> crate::daemon::infra::postgres::Result<crate::daemon::infra::postgres::ClusterStatus>
        {
            use crate::daemon::infra::postgres::Status;
            Ok(crate::daemon::infra::postgres::ClusterStatus {
                status: match self.running.load(Ordering::SeqCst) {
                    true => Status::Running,
                    false => Status::NotFound,
                },
                config: None,
            })
        }
        async fn can_destroy_cluster(
            &self,
            _id: &ClusterId,
        ) -> crate::daemon::infra::postgres::Result<()> {
            Ok(())
        }
        async fn destroy_cluster(
            &self,
            _id: &ClusterId,
        ) -> crate::daemon::infra::postgres::Result<()> {
            if self.external {
                return Err(crate::daemon::infra::postgres::Error::Unsupported);
            }
            self.running.store(false, Ordering::SeqCst);
            self.destroyed.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn check_requirements(&self) -> crate::daemon::infra::postgres::Result<()> {
            Ok(())
        }
        fn meta(&self) -> crate::daemon::infra::postgres::DriverMeta {
            crate::daemon::infra::postgres::DriverMeta {
                cluster_isolation: true,
            }
        }
        fn kind(&self) -> &'static str {
            "destroys"
        }
    }

    /// A checkout asked to stop destroys its app's test cluster at once,
    /// rather than once it has stood idle: unless a test session (or a run)
    /// is using it, and only once, and never an external one.
    #[tokio::test]
    async fn destroy_now_destroys_a_test_cluster_nothing_uses() {
        let registry = TestRunRegistry::new();
        let id = ClusterId::new("shop", crate::daemon::infra::postgres::ClusterType::Test);
        let fake = Destroys::new(false);
        let driver: Arc<dyn crate::daemon::infra::postgres::Driver> = fake.clone();
        let shutdown = CancellationToken::new();

        // Held by a test session: left running.
        let hold = registry
            .hold_cluster(&id, "s-1", driver.clone(), &shutdown)
            .await;
        assert_eq!(
            registry.destroy_now(&id, &driver).await,
            Ok(TestClusterDestroyed::InUse)
        );
        assert_eq!(fake.destroyed.load(Ordering::SeqCst), 0);

        // Let go of: destroyed now, not once it has stood idle.
        drop(hold);
        assert_eq!(
            registry.destroy_now(&id, &driver).await,
            Ok(TestClusterDestroyed::Destroyed)
        );
        assert_eq!(fake.destroyed.load(Ordering::SeqCst), 1);

        // Asked again, there is nothing running to destroy.
        assert_eq!(
            registry.destroy_now(&id, &driver).await,
            Ok(TestClusterDestroyed::None)
        );

        // An external Postgres is not the daemon's to destroy.
        let external: Arc<dyn crate::daemon::infra::postgres::Driver> = Destroys::new(true);
        assert_eq!(
            registry.destroy_now(&id, &external).await,
            Ok(TestClusterDestroyed::None)
        );
        shutdown.cancel();
    }
}
