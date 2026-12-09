use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use encore_infra_emu::gcs::Store;

use super::*;
use crate::daemon::infra::clickhouse;
use crate::daemon::infra::postgres::{
    ClusterStatus, ConnConfig, DriverMeta, Error as DriverError, Role, RoleType,
};

/// A Postgres driver whose clusters are directories, each with a `data` file:
/// a fork copies the file. Forks after a pause, so that two forks at once
/// overlap, and destroys after one if `slow_destroy`. A fork that fails
/// leaves part of a copy behind.
struct Dirs {
    root: PathBuf,
    can_fork: bool,
    fail_fork: bool,
    fail_destroy: AtomicBool,
    slow_destroy: bool,
    forks: AtomicUsize,
    /// Whether a cluster's status is that of one that doesn't exist, whatever
    /// data it has: a container removed, and its volume left.
    no_containers: AtomicBool,
}

impl Dirs {
    fn new(root: &Path) -> Self {
        Self {
            root: root.join("clusters"),
            can_fork: true,
            fail_fork: false,
            fail_destroy: AtomicBool::new(false),
            slow_destroy: false,
            forks: AtomicUsize::new(0),
            no_containers: AtomicBool::new(false),
        }
    }

    fn dir(&self, id: &ClusterId) -> PathBuf {
        self.root.join(&id.name).join(&id.namespace)
    }

    fn running(&self, id: &ClusterId) -> ClusterStatus {
        ClusterStatus {
            status: Status::Running,
            config: Some(ConnConfig {
                host: self.dir(id).to_string_lossy().into_owned(),
                superuser: Role {
                    typ: RoleType::Superuser,
                    username: "postgres".into(),
                    password: "postgres".into(),
                },
                root_database: "postgres".into(),
                tls: false,
            }),
        }
    }
}

#[async_trait]
impl Driver for Dirs {
    async fn create_cluster(&self, params: &CreateParams) -> postgres::Result<ClusterStatus> {
        std::fs::create_dir_all(self.dir(&params.cluster_id))?;
        Ok(self.running(&params.cluster_id))
    }

    async fn cluster_status(&self, id: &ClusterId) -> postgres::Result<ClusterStatus> {
        if self.dir(id).exists() && !self.no_containers.load(Ordering::SeqCst) {
            return Ok(self.running(id));
        }
        Ok(ClusterStatus {
            status: Status::NotFound,
            config: None,
        })
    }

    async fn has_data(&self, id: &ClusterId) -> postgres::Result<bool> {
        Ok(self.dir(id).exists())
    }

    async fn can_destroy_cluster(&self, _id: &ClusterId) -> postgres::Result<()> {
        Ok(())
    }

    async fn destroy_cluster(&self, id: &ClusterId) -> postgres::Result<()> {
        if self.fail_destroy.load(Ordering::SeqCst) {
            return Err(DriverError::Server("the disk is busy".into()));
        }
        if self.slow_destroy {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        match std::fs::remove_dir_all(self.dir(id)) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err.into()),
            _ => Ok(()),
        }
    }

    async fn stop_cluster(&self, _id: &ClusterId) -> postgres::Result<()> {
        Ok(())
    }

    async fn fork_cluster(&self, from: &ConnConfig, to: &ClusterId) -> postgres::Result<()> {
        if !self.can_fork {
            return Err(DriverError::Unsupported);
        }
        self.forks.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(50)).await;
        std::fs::create_dir_all(self.dir(to))?;
        if self.fail_fork {
            std::fs::write(self.dir(to).join("data"), "part of a copy")?;
            return Err(DriverError::Server("the branch failed".into()));
        }
        std::fs::copy(
            Path::new(&from.host).join("data"),
            self.dir(to).join("data"),
        )?;
        Ok(())
    }

    fn forks_clusters(&self) -> bool {
        self.can_fork
    }

    async fn check_requirements(&self) -> postgres::Result<()> {
        Ok(())
    }

    fn meta(&self) -> DriverMeta {
        DriverMeta {
            cluster_isolation: true,
        }
    }

    fn kind(&self) -> &'static str {
        "dirs"
    }
}

/// An app's namespaces, all in a directory of the test's.
struct Setup {
    _dir: tempfile::TempDir,
    namespaces: Arc<Namespaces>,
    driver: Arc<Dirs>,
    infra: InfraManager,
    redis: Arc<RedisServers>,
    /// The app's key: one of the test's own, as cluster usage is the process's.
    app: String,
}

impl Setup {
    async fn new() -> Self {
        Self::with(|_| {}).await
    }

    async fn with(configure: impl FnOnce(&mut Dirs)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = encore_lib::paths::canonicalize(dir.path()).unwrap();
        let store = Arc::new(DaemonStore::in_memory().await.unwrap());
        let redis = RedisServers::new();
        let namespaces = Namespaces::new(store, Places::under(&root), redis.clone());
        let mut driver = Dirs::new(&root);
        configure(&mut driver);
        let driver = Arc::new(driver);
        let infra = InfraManager::new(driver.clone())
            .with_redis_max_memory(encore_lib::settings::RedisMaxMemory::Unlimited);
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let app = format!("ns-test-{}", NEXT.fetch_add(1, Ordering::SeqCst));
        Self {
            _dir: dir,
            namespaces,
            driver,
            infra,
            redis,
            app,
        }
    }

    fn ns(&self, name: &str) -> ClusterId {
        ClusterId::with_namespace(self.app.clone(), name, ClusterType::Run)
    }

    async fn ready(&self, name: &str) -> Option<FirstUse> {
        self.namespaces
            .ready(&self.ns(name), &self.infra, true)
            .await
    }

    /// Gives the namespace a Postgres cluster holding `rows`, a Redis key and
    /// a bucket with an object in it.
    async fn fill(&self, name: &str, rows: &str) {
        let ns = self.ns(name);
        self.driver
            .create_cluster(&CreateParams::new(ns.clone()))
            .await
            .unwrap();
        std::fs::write(self.driver.dir(&ns).join("data"), rows).unwrap();

        let hold = self
            .redis
            .acquire(self.namespaces.places().redis(&ns), None)
            .await
            .unwrap();
        hold.handle()
            .write(
                0,
                "",
                "k",
                encore_infra_emu::redis::NewValue::String(rows.to_string()),
                encore_infra_emu::redis::Expiry::Never,
            )
            .await
            .unwrap();
        hold.release().await;

        let objects = self.namespaces.places().objects(&ns);
        FileStore::new(&objects)
            .create_bucket("avatars")
            .await
            .unwrap();
        std::fs::write(objects.join("avatars").join("a.txt"), rows).unwrap();
    }

    /// What the namespace's cluster, Redis key and object hold, where it has
    /// them.
    async fn contents(&self, name: &str) -> (Option<String>, Option<String>, Option<String>) {
        let ns = self.ns(name);
        let read = |path: PathBuf| std::fs::read_to_string(path).ok();
        let postgres = read(self.driver.dir(&ns).join("data"));
        let objects = read(self.namespaces.places().objects(&ns).join("avatars/a.txt"));
        let dir = self.namespaces.places().redis(&ns);
        let redis = if dir.exists() {
            let hold = self.redis.acquire(dir, None).await.unwrap();
            let value = match hold.handle().value(0, "", "k") {
                Some(encore_infra_emu::redis::Value::String(value)) => Some(value),
                _ => None,
            };
            hold.release().await;
            value
        } else {
            None
        };
        (postgres, redis, objects)
    }

    fn listed(&self) -> Vec<(String, Option<String>, bool)> {
        self.namespaces
            .list(&self.app)
            .unwrap()
            .into_iter()
            .map(|l| (l.name, l.parent, l.recorded))
            .collect()
    }
}

fn all(value: &str) -> (Option<String>, Option<String>, Option<String>) {
    let some = Some(value.to_string());
    (some.clone(), some.clone(), some)
}

const NOTHING: (Option<String>, Option<String>, Option<String>) = (None, None, None);

#[tokio::test]
async fn a_new_namespace_forks_default_once() {
    let s = Setup::new().await;
    s.fill("default", "parent's").await;
    assert!(
        s.ready("default").await.is_none(),
        "default is never forked"
    );

    let Some(FirstUse::Forked(forked)) = s.ready("feature").await else {
        panic!("not forked");
    };
    assert_eq!(forked.parent, "default");
    assert!(forked.postgres && forked.redis);
    assert_eq!(forked.buckets, 1);
    let notice = FirstUse::Forked(forked).notice("feature");
    assert!(
        notice.starts_with(
            "Infra namespace `feature` forked from `default`: Postgres, Redis and 1 bucket, in "
        ),
        "{notice}"
    );
    assert_eq!(s.contents("feature").await, all("parent's"));

    // Used again, it is as it is.
    assert!(s.ready("feature").await.is_none());
    assert_eq!(s.driver.forks.load(Ordering::SeqCst), 1);

    // And the two are each their own.
    std::fs::write(s.driver.dir(&s.ns("feature")).join("data"), "child's").unwrap();
    assert_eq!(s.contents("default").await.0.as_deref(), Some("parent's"));

    assert_eq!(
        s.listed(),
        [
            ("default".to_string(), None, true),
            ("feature".to_string(), Some("default".to_string()), true),
        ]
    );
}

#[tokio::test]
async fn two_first_uses_at_once_fork_once() {
    let s = Setup::new().await;
    s.fill("default", "rows").await;
    let (a, b) = tokio::join!(s.ready("feature"), s.ready("feature"));
    assert_eq!(
        [a, b]
            .iter()
            .filter(|first| matches!(first, Some(FirstUse::Forked(_))))
            .count(),
        1
    );
    assert_eq!(s.driver.forks.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_namespace_with_data_is_never_forked_over() {
    let s = Setup::new().await;
    s.fill("default", "parent's").await;
    // Made before namespaces were recorded.
    let ns = s.ns("feature");
    FileStore::new(s.namespaces.places().objects(&ns))
        .create_bucket("own")
        .await
        .unwrap();

    assert!(s.ready("feature").await.is_none());
    assert_eq!(s.contents("feature").await, NOTHING);
    assert_eq!(
        s.listed()[1],
        ("feature".to_string(), None, true),
        "recorded with no parent"
    );
}

#[tokio::test]
async fn nothing_is_forked_when_it_cannot_or_should_not_be() {
    // The parent has nothing.
    let s = Setup::new().await;
    assert!(s.ready("feature").await.is_none());
    assert_eq!(s.listed(), [("feature".to_string(), None, true)]);

    // The setting is off.
    let s = Setup::new().await;
    s.fill("default", "rows").await;
    assert!(
        s.namespaces
            .ready(&s.ns("feature"), &s.infra, false)
            .await
            .is_none()
    );
    assert_eq!(s.contents("feature").await, NOTHING);

    // The driver can't.
    let s = Setup::with(|driver| driver.can_fork = false).await;
    s.fill("default", "rows").await;
    assert!(s.ready("feature").await.is_none());
    assert_eq!(s.contents("feature").await, NOTHING);
    assert!(matches!(
        s.namespaces
            .fork("default", &s.ns("feature"), &s.infra, true)
            .await,
        Err(Error::Unsupported)
    ));
}

#[tokio::test]
async fn a_failed_fork_leaves_the_namespace_empty_and_not_forked_again() {
    let s = Setup::with(|driver| driver.fail_fork = true).await;
    s.fill("default", "rows").await;
    let Some(FirstUse::ForkFailed { parent, error }) = s.ready("feature").await else {
        panic!("not failed");
    };
    assert_eq!(parent, "default");
    assert!(error.to_string().contains("the branch failed"), "{error}");
    assert_eq!(s.contents("feature").await, NOTHING);
    assert!(s.ready("feature").await.is_none());
    assert_eq!(s.listed()[1], ("feature".to_string(), None, true));
}

/// A ClickHouse driver whose servers are directories: each start of one
/// writes a file into its `data`, as a server writes to its directory.
struct ClickHouseDirs {
    root: PathBuf,
    starts: AtomicUsize,
}

#[async_trait]
impl clickhouse::Driver for ClickHouseDirs {
    async fn start(&self, id: &ClusterId) -> clickhouse::Result<clickhouse::Started> {
        let n = self.starts.fetch_add(1, Ordering::SeqCst) + 1;
        let data = self.dir(id).join("data");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join(format!("start-{n}")), "").unwrap();
        Ok(clickhouse::Started {
            server: clickhouse::Server {
                http_port: 1,
                tcp_port: 2,
                password: "pw".into(),
                driver: "dirs",
                clones: false,
            },
            child: None,
            pid: None,
            dir: None,
        })
    }
    async fn stop(&self, _id: &ClusterId, _started: clickhouse::Started) -> clickhouse::Result<()> {
        Ok(())
    }
    fn alive(&self, _started: &mut clickhouse::Started) -> bool {
        true
    }
    fn dir(&self, id: &ClusterId) -> PathBuf {
        self.root.join(&id.name).join(&id.namespace)
    }
    fn describe(&self, _id: &ClusterId) -> String {
        "dirs".into()
    }
    fn version(&self) -> Option<String> {
        None
    }
    fn kind(&self) -> &'static str {
        "dirs"
    }
}

/// A ClickHouse server that can't be branched is copied while it is
/// stopped, and a query from the parent's session meanwhile waits for the
/// copy rather than starting it again in the directory being copied.
#[tokio::test]
async fn a_clickhouse_server_is_not_started_while_it_is_copied() {
    use crate::daemon::infra::clickhouse::servers::ClickHouseServers;

    let s = Setup::new().await;
    s.fill("default", "rows").await;
    let driver: Arc<dyn clickhouse::Driver> = Arc::new(ClickHouseDirs {
        root: s._dir.path().join("clickhouse-dirs"),
        starts: AtomicUsize::new(0),
    });
    let infra = InfraManager::new(s.driver.clone())
        .with_redis_max_memory(encore_lib::settings::RedisMaxMemory::Unlimited)
        .with_clickhouse(driver.clone());
    let parent = s.ns("default");
    let servers = ClickHouseServers::global();
    servers.ensure(&parent, &driver).await.unwrap();

    // The parent's session queries it as soon as it is stopped.
    let mut stopped = servers.stopped();
    let query = {
        let (servers, parent, driver) = (servers.clone(), parent.clone(), driver.clone());
        tokio::spawn(async move {
            loop {
                match stopped.recv().await {
                    Ok(id) if id == parent => break,
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(err) => panic!("{err}"),
                }
            }
            servers.ensure(&parent, &driver).await.unwrap();
        })
    };
    let Some(FirstUse::Forked(forked)) = s.namespaces.ready(&s.ns("feature"), &infra, true).await
    else {
        panic!("not forked");
    };
    assert!(forked.clickhouse);
    query.await.unwrap();

    // The copy is the server as it was stopped; the parent's was started
    // again after it.
    let copy = driver.dir(&s.ns("feature")).join("data");
    assert!(copy.join("start-1").exists());
    assert!(
        !copy.join("start-2").exists(),
        "copied while the parent's server was started again"
    );
    assert!(driver.dir(&parent).join("data/start-2").exists());
    servers.stop_now(&parent).await.unwrap();
}

#[tokio::test]
async fn a_failed_fork_whose_leftovers_stay_is_cleaned_up_at_the_next_start() {
    let s = Setup::with(|driver| {
        driver.fail_fork = true;
        driver.fail_destroy = AtomicBool::new(true);
    })
    .await;
    s.fill("default", "rows").await;
    let Some(first) = s.ready("feature").await else {
        panic!("not failed");
    };
    let FirstUse::ForkFailed {
        error: Error::NotRemoved { error, cleanup },
        ..
    } = &first
    else {
        panic!("{first:?}");
    };
    assert!(error.to_string().contains("the branch failed"), "{error}");
    assert!(
        cleanup.to_string().contains("the disk is busy"),
        "{cleanup}"
    );
    let notice = first.notice("feature");
    assert!(!notice.contains("starts empty"), "{notice}");
    assert!(notice.contains("`encore namespace empty`"), "{notice}");

    // It is used as it is, and left seeding for the next start.
    assert!(s.ready("feature").await.is_none());
    let ns = s.ns("feature");
    assert_eq!(
        s.contents("feature").await.0.as_deref(),
        Some("part of a copy")
    );
    assert_eq!(
        s.namespaces.state(&key(&ns)).unwrap().as_deref(),
        Some("seeding")
    );

    // A start that still can't remove it tries again at the next.
    s.namespaces.recover(s.driver.as_ref()).await;
    assert_eq!(
        s.namespaces.state(&key(&ns)).unwrap().as_deref(),
        Some("seeding")
    );
    s.driver.fail_destroy.store(false, Ordering::SeqCst);
    s.namespaces.recover(s.driver.as_ref()).await;
    assert!(!s.driver.dir(&ns).exists());
    assert_eq!(s.namespaces.state(&key(&ns)).unwrap(), None);
    assert_eq!(s.contents("default").await, all("rows"));
}

#[tokio::test]
async fn forking_again_replaces_only_when_asked() {
    let s = Setup::new().await;
    s.fill("default", "first").await;
    s.ready("feature").await;
    s.fill("staging", "staging's").await;

    let ns = s.ns("feature");
    assert!(matches!(
        s.namespaces.fork("staging", &ns, &s.infra, false).await,
        Err(Error::HasData(name)) if name == "feature"
    ));
    assert!(matches!(
        s.namespaces.fork("feature", &ns, &s.infra, true).await,
        Err(Error::Itself)
    ));
    assert!(matches!(
        s.namespaces.fork("nowhere", &ns, &s.infra, true).await,
        Err(Error::NothingToFork(name)) if name == "nowhere"
    ));
    assert_eq!(s.contents("feature").await, all("first"));

    // A Redis server running on it makes it in use.
    let hold = s
        .redis
        .acquire(s.namespaces.places().redis(&ns), None)
        .await
        .unwrap();
    assert!(matches!(
        s.namespaces.fork("staging", &ns, &s.infra, true).await,
        Err(Error::InUse { .. })
    ));
    hold.release().await;

    let forked = s
        .namespaces
        .fork("staging", &ns, &s.infra, true)
        .await
        .unwrap();
    assert_eq!(forked.parent, "staging");
    assert_eq!(s.contents("feature").await, all("staging's"));
    assert_eq!(
        s.listed()[1],
        ("feature".to_string(), Some("staging".to_string()), true)
    );
}

#[tokio::test]
async fn a_namespace_a_run_uses_is_not_changed_under_it() {
    let s = Setup::new().await;
    s.fill("default", "rows").await;
    s.fill("staging", "staging's").await;
    let ns = s.ns("feature");
    let (first, used) = s.namespaces.enter(&ns, &s.infra, true).await;
    assert!(matches!(first, Some(FirstUse::Forked(_))));

    let in_use = |result: Result<(), Error>| matches!(result, Err(Error::InUse { .. }));
    assert!(in_use(
        s.namespaces
            .fork("staging", &ns, &s.infra, true)
            .await
            .map(|_| ())
    ));
    assert!(in_use(s.namespaces.empty(&ns, &s.infra).await));
    assert!(in_use(s.namespaces.delete(&ns, &s.infra).await));
    assert_eq!(s.contents("feature").await, all("rows"));

    // Once the run is done with it, it can be.
    drop(used);
    s.namespaces.empty(&ns, &s.infra).await.unwrap();
    assert_eq!(s.contents("feature").await, NOTHING);
}

#[tokio::test]
async fn a_run_that_starts_while_the_namespace_is_emptied_waits() {
    let s = Setup::with(|driver| driver.slow_destroy = true).await;
    s.fill("default", "rows").await;
    s.ready("feature").await;
    let ns = s.ns("feature");

    // Ready already, the namespace is entered only once the empty, which
    // started first, is done.
    let empty = s.namespaces.empty(&ns, &s.infra);
    let run = async {
        tokio::time::sleep(Duration::from_millis(10)).await;
        let (first, used) = s.namespaces.enter(&ns, &s.infra, true).await;
        assert!(first.is_none());
        (s.contents("feature").await, used)
    };
    let (emptied, (seen, _used)) = tokio::join!(empty, run);
    emptied.unwrap();
    assert_eq!(seen, NOTHING);
}

#[tokio::test]
async fn an_emptied_namespace_stays_empty() {
    let s = Setup::new().await;
    s.fill("default", "rows").await;
    s.ready("feature").await;
    let ns = s.ns("feature");
    std::fs::create_dir_all(s.namespaces.places().pubsub(&ns)).unwrap();

    s.namespaces.empty(&ns, &s.infra).await.unwrap();
    assert_eq!(s.contents("feature").await, NOTHING);
    assert!(!s.namespaces.places().pubsub(&ns).exists());
    assert!(s.ready("feature").await.is_none());
    assert_eq!(s.contents("feature").await, NOTHING);
    assert_eq!(s.listed()[1], ("feature".to_string(), None, true));
    // The parent keeps its data.
    assert_eq!(s.contents("default").await, all("rows"));
}

#[tokio::test]
async fn a_deleted_namespace_is_new_again() {
    let s = Setup::new().await;
    s.fill("default", "rows").await;
    s.ready("feature").await;
    let ns = s.ns("feature");

    s.namespaces.delete(&ns, &s.infra).await.unwrap();
    assert_eq!(s.contents("feature").await, NOTHING);
    // `default` has data, and has never been used to be recorded.
    assert_eq!(s.listed(), [("default".to_string(), None, false)]);

    // Deleting the parent leaves a fork's data alone.
    s.ready("feature").await;
    s.namespaces
        .delete(&s.ns("default"), &s.infra)
        .await
        .unwrap();
    assert_eq!(s.contents("feature").await, all("rows"));
}

#[tokio::test]
async fn data_a_cluster_left_behind_is_deleted_with_the_namespace() {
    let s = Setup::new().await;
    s.fill("feature", "rows").await;
    s.ready("feature").await;

    s.driver.no_containers.store(true, Ordering::SeqCst);
    let ns = s.ns("feature");
    s.namespaces.delete(&ns, &s.infra).await.unwrap();
    assert!(!s.driver.dir(&ns).exists());
}

#[tokio::test]
async fn namespaces_with_data_are_listed_before_they_are_recorded() {
    let s = Setup::new().await;
    s.fill("old", "rows").await;
    std::fs::create_dir_all(s.namespaces.places().pubsub(&s.ns("a/b"))).unwrap();
    assert_eq!(
        s.listed(),
        [
            ("a/b".to_string(), None, false),
            ("old".to_string(), None, false),
        ]
    );
}

#[tokio::test]
async fn a_fork_the_daemon_did_not_finish_is_undone() {
    let s = Setup::new().await;
    s.fill("default", "rows").await;
    s.ready("feature").await;
    s.namespaces
        .store
        .query(|conn| {
            conn.execute(
                "UPDATE infra_namespace SET state = 'seeding' WHERE name = 'feature'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    // A ClickHouse server, branched or copied.
    let clickhouse = s.namespaces.places().clickhouse(&s.ns("feature"));
    std::fs::create_dir_all(clickhouse.join("data")).unwrap();
    s.namespaces.recover(s.driver.as_ref()).await;

    // What it made is gone, and so is its record; and `default`, which was
    // never seeding, is left alone.
    let ns = s.ns("feature");
    assert!(!s.driver.dir(&ns).exists());
    assert!(!s.namespaces.places().redis(&ns).exists());
    assert!(!s.namespaces.places().objects(&ns).exists());
    assert!(!clickhouse.exists());
    assert_eq!(s.namespaces.state(&key(&ns)).unwrap(), None);
    assert_eq!(s.listed(), [("default".to_string(), None, false)]);
    assert_eq!(s.contents("default").await, all("rows"));
}

#[test]
fn the_places_are_where_the_daemon_keeps_them() {
    let ns = ClusterId::with_namespace("app", "a/b", ClusterType::Run);
    let places = Places::standard();
    assert_eq!(
        places.redis(&ns),
        crate::daemon::run::resources::redis_data_dir(&ns)
    );
    assert_eq!(
        places.objects(&ns),
        crate::daemon::run::resources::objects_data_dir(&ns)
    );
    assert_eq!(
        places.pubsub(&ns),
        crate::daemon::infra::pubsub::data_dir(&ns)
    );
    assert_eq!(
        namespace_of_dir(&data_dir_name("a/b")).as_deref(),
        Some("a/b")
    );
    assert_eq!(namespace_of_dir("feature").as_deref(), Some("feature"));
}

#[test]
fn a_fork_says_what_it_copied() {
    let forked = |postgres, redis, buckets| Forked {
        parent: "default".into(),
        postgres,
        clickhouse: false,
        redis,
        buckets,
        took: Duration::from_millis(140),
    };
    assert_eq!(
        forked(true, true, 3).to_string(),
        "forked from `default`: Postgres, Redis and 3 buckets, in 140 ms"
    );
    assert_eq!(
        forked(true, false, 0).to_string(),
        "forked from `default`: Postgres, in 140 ms"
    );
    assert_eq!(
        forked(false, true, 1).to_string(),
        "forked from `default`: Redis and 1 bucket, in 140 ms"
    );
}

/// Forking end to end on a real build of the bundled Postgres: rows, keys and
/// objects copied, the two sides independent, and the parent's deletion
/// leaving the fork as it is. Skipped without a build (`ENCORE_POSTGRES_ROOT`).
#[tokio::test]
async fn a_namespace_forks_on_the_native_driver() {
    use crate::daemon::infra::postgres::NativeDriver;

    let Some(install) = encore_lib::toolchain::postgres_path()
        .ok()
        .filter(|root| root.join("bin").join("postgres").is_file())
    else {
        eprintln!("skipping the native fork test: set ENCORE_POSTGRES_ROOT");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let root = encore_lib::paths::canonicalize(dir.path()).unwrap();
    let driver = Arc::new(NativeDriver::with_dirs(
        Ok(install),
        root.join("postgres"),
        root.join("cache"),
    ));
    let infra = InfraManager::new(driver.clone());
    let store = Arc::new(DaemonStore::in_memory().await.unwrap());
    let redis = RedisServers::new();
    let namespaces = Namespaces::new(store, Places::under(&root), redis.clone());
    let app = "ns-native-test";
    let ns = |name: &str| ClusterId::with_namespace(app, name, ClusterType::Run);

    async fn sql(infra: &InfraManager, id: &ClusterId, query: &str) -> Vec<String> {
        let status = infra
            .ensure_postgres_cluster(&CreateParams::new(id.clone()))
            .await
            .unwrap();
        let conn = status.config.unwrap();
        let mut config = tokio_postgres::Config::new();
        config.user(&conn.superuser.username).dbname("postgres");
        postgres::apply_host(&mut config, &conn.host).unwrap();
        let (client, connection) = config.connect(tokio_postgres::NoTls).await.unwrap();
        tokio::spawn(connection);
        client
            .simple_query(query)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|message| match message {
                tokio_postgres::SimpleQueryMessage::Row(row) => row.get(0).map(str::to_string),
                _ => None,
            })
            .collect()
    }

    // The parent: rows, and a bucket. It is running when it is forked.
    sql(&infra, &ns("default"), "CREATE TABLE t AS SELECT 1 AS a").await;
    FileStore::new(namespaces.places().objects(&ns("default")))
        .create_bucket("avatars")
        .await
        .unwrap();

    let Some(FirstUse::Forked(forked)) = namespaces.ready(&ns("feature"), &infra, true).await
    else {
        panic!("not forked");
    };
    assert!(forked.postgres && !forked.redis);
    assert_eq!(forked.buckets, 1);
    assert_eq!(sql(&infra, &ns("feature"), "SELECT a FROM t").await, ["1"]);

    sql(&infra, &ns("feature"), "INSERT INTO t VALUES (2)").await;
    assert_eq!(
        sql(&infra, &ns("default"), "SELECT count(*) FROM t").await,
        ["1"]
    );

    // A database the parent migrated further than a checkout's migrations go
    // is ahead of them.
    let migrations = root.join("migrations");
    std::fs::create_dir_all(&migrations).unwrap();
    std::fs::write(migrations.join("1_a.up.sql"), "CREATE TABLE a (id int);").unwrap();
    std::fs::write(migrations.join("2_b.up.sql"), "CREATE TABLE b (id int);").unwrap();
    let conn = infra
        .ensure_postgres_cluster(&CreateParams::new(ns("feature")))
        .await
        .unwrap()
        .config
        .unwrap();
    fn setup<'a>(
        conn: &'a postgres::ConnConfig,
        migrations: &'a postgres::setup::Migrations,
    ) -> postgres::DatabaseSetup<'a> {
        postgres::DatabaseSetup {
            host: &conn.host,
            superuser_username: &conn.superuser.username,
            superuser_password: &conn.superuser.password,
            root_database: &conn.root_database,
            tls: conn.tls,
            cloud_name: "orders",
            migrations: Some(migrations),
            roles: None,
        }
    }
    infra
        .provision_database(&setup(
            &conn,
            &postgres::setup::Migrations::in_dir(&migrations),
        ))
        .await
        .unwrap();
    assert_eq!(
        postgres::setup::ahead_of_migrations(&setup(
            &conn,
            &postgres::setup::Migrations::in_dir(&migrations)
        ))
        .await
        .unwrap(),
        None
    );
    let older = root.join("older");
    std::fs::create_dir_all(&older).unwrap();
    std::fs::copy(migrations.join("1_a.up.sql"), older.join("1_a.up.sql")).unwrap();
    assert_eq!(
        postgres::setup::ahead_of_migrations(&setup(
            &conn,
            &postgres::setup::Migrations::in_dir(&older)
        ))
        .await
        .unwrap(),
        Some((2, Some(1)))
    );
    assert_eq!(
        namespaces.parent(&ns("feature")).as_deref(),
        Some("default")
    );
    assert_eq!(namespaces.parent(&ns("default")), None);

    // Forked again over it, from a stopped parent, it has the parent's again.
    infra.stop_postgres_cluster(&ns("default")).await.unwrap();
    infra.stop_postgres_cluster(&ns("feature")).await.unwrap();
    namespaces
        .fork("default", &ns("feature"), &infra, true)
        .await
        .unwrap();
    assert_eq!(
        sql(&infra, &ns("feature"), "SELECT count(*) FROM t").await,
        ["1"]
    );

    // The parent deleted, the fork keeps its rows.
    for name in ["default", "feature"] {
        infra.stop_postgres_cluster(&ns(name)).await.unwrap();
    }
    namespaces.delete(&ns("default"), &infra).await.unwrap();
    assert_eq!(sql(&infra, &ns("feature"), "SELECT a FROM t").await, ["1"]);
    infra.stop_postgres_cluster(&ns("feature")).await.unwrap();
    namespaces.delete(&ns("feature"), &infra).await.unwrap();
}
