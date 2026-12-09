//! System tests' streams: `TestOrchestration` for a test process whose
//! directory is in a system test suite (an `encore.systest.json`).
//!
//! A service's tests run as the whole app in one process, on instances of
//! their own that the daemon makes for them, and nothing else runs (see the
//! [module above](super)). A system test's process runs as no service,
//! against the app's **test session**: a run of the app in test mode (see
//! [`run::Mode::Test`]), which the first such process opens and the ones
//! after it share. What the process is handed differs accordingly:
//!
//! - its base config finds every service at the session's proxy, which
//!   starts the service on its first request, and exports traces to the
//!   session's collector;
//! - a resource instance it asks for is the session's own of that resource —
//!   the database its services connect to, the broker they publish to and
//!   are delivered from — whichever instance the process names, so that a
//!   test reads what the services wrote;
//! - it can ask the session things a test wants to know of a running app:
//!   whether what it set in motion has finished ([`settled`]).
//!
//! The process is a client of the session while its stream lasts, as `encore
//! run` is of a workspace's: the session closes a while after the last one
//! left.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use encore_infra_emu::nsq::{ChannelSummary, Nsqd};
use encore_lib::runtimepb::RuntimeConfig;
use encore_lib::runtimepb::infrastructure::Resources;
use encore_parser::AppProto;
use encore_parser::ir::Suite;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tonic::{Status, Streaming};

use crate::daemon::infra::postgres::roles;
use crate::daemon::pb;
use crate::daemon::run::runtime_config::{EnvDesc, RuntimeConfigGenerator, SqlDatabaseConn};
use crate::daemon::run::{self, resources::SharedOutputs};
use crate::daemon::workspace::{Registry, Workspace, attached};

/// How long [`settled`] waits when the test does not say.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the session must have nothing under way to be settled: long
/// enough for a handler that publishes just after it answers, or a delivery
/// that calls a service, to show.
const SETTLE_QUIET: Duration = Duration::from_millis(60);

/// How often [`settled`] looks.
const SETTLE_POLL: Duration = Duration::from_millis(10);

/// How long what is under way may be only what will never finish — messages
/// waiting on a subscription whose service fails to start — before
/// [`settled`] says so rather than wait out its time.
const SETTLE_STUCK: Duration = Duration::from_secs(2);

/// How long the session's telemetry store must have taken nothing in for a
/// test's telemetry to be read from it: spans are exported a moment after
/// they end, in batches (`encore_telemetry::BatchConfig::prompt`).
const TELEMETRY_QUIET: Duration = Duration::from_millis(120);

/// How long a test's telemetry waits for the store to go quiet, at most: a
/// session other tests are running against may never.
const TELEMETRY_WAIT: Duration = Duration::from_secs(2);

/// How many traces a test's telemetry is read from, at most.
const TELEMETRY_TRACES: u32 = 500;

/// How long a test process waits for the services its source's change made
/// stale to be built again, before it runs against the session as it is.
const REBUILD_WAIT: Duration = Duration::from_secs(5 * 60);

/// The suite `dir` is in: the one whose directory holds it, the innermost
/// where suites nest. `None` outside every suite: a service's tests, or a
/// command run from the app root.
pub(crate) fn suite_at<'a>(suites: &'a [Suite], app_root: &Path, dir: &Path) -> Option<&'a Suite> {
    let canonical =
        |path: &Path| encore_lib::paths::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let dir = canonical(&app_root.join(dir));
    suites
        .iter()
        .filter(|suite| !suite.root_dir.is_empty())
        .filter(|suite| dir.starts_with(canonical(Path::new(&suite.root_dir))))
        .max_by_key(|suite| suite.root_dir.len())
}

/// The secrets and the configs the code of suite `suite` reads the value of,
/// by name, from the parse's `usage` of every suite. One it only refers to,
/// as by its name, is none of them: its process is given no value for that.
pub(crate) fn suite_reads(
    usage: &[encore_parser::ir::SuiteUsage],
    suite: &str,
) -> (Vec<String>, Vec<String>) {
    use encore_parser::ir::Operation;
    let read = |operation: Operation| -> Vec<String> {
        usage
            .iter()
            .filter(|usage| usage.suite == suite)
            .flat_map(|usage| &usage.resources)
            .filter(|used| used.operations.contains(&operation))
            .map(|used| used.resource.name.clone())
            .collect()
    };
    (read(Operation::ReadSecret), read(Operation::ReadConfig))
}

/// The environment a test session's services start in, from a test process's
/// own (`TestInit.environ`): everything but what is the test process's alone
/// to have. A service started with `ENCORE_TEST` would take itself for a
/// test, one started with the test runner's `NODE_ENV=test` for a test's
/// process, and one built with the suite's `GOWORK` against the suite's
/// modules. Empty stays empty: the services then start in the daemon's.
pub(crate) fn service_environ(environ: &[String]) -> Vec<String> {
    const PREFIXES: &[&str] = &[
        "ENCORE_TEST",
        "ENCORE_EXEC",
        "ENCORE_RUNTIME",
        "ENCORE_API_RUNTIME",
        "ENCORE_GATEWAY_RUNTIME",
        "ENCORE_PYTHON_RUNTIME",
        "ENCORE_REDACT",
        "VITEST",
        "JEST_",
        "NEXTEST",
        "PYTEST_",
    ];
    const NAMES: &[&str] = &["NODE_TEST_CONTEXT", "GOWORK", "GOFLAGS"];
    environ
        .iter()
        .filter(|entry| {
            let Some((name, value)) = entry.split_once('=') else {
                return false;
            };
            !(PREFIXES.iter().any(|prefix| name.starts_with(prefix))
                || NAMES.contains(&name)
                || (name == "NODE_ENV" && value == "test"))
        })
        .cloned()
        .collect()
}

/// The tests under way in a test session, by id, each with the data that is
/// its own: what every process of the session that does work for a test
/// asks for by the test's id, the test's own process and the services.
#[derive(Default)]
pub(crate) struct Tests {
    under_way: std::sync::Mutex<HashMap<String, Arc<Test>>>,
    /// The run the session's tests last cloned their databases in, held for
    /// as long as the session is open: see [`Tests::keep`].
    kept: tokio::sync::Mutex<Option<(Arc<super::TestRun>, super::TestRunKey)>>,
    /// Whether the session's end is being waited for, to let go of it.
    watched: std::sync::atomic::AtomicBool,
    /// The tests that ended lately, the oldest first, at most
    /// [`FINISHED_KEPT`].
    finished: std::sync::Mutex<std::collections::VecDeque<Finished>>,
}

/// How many ended tests a session remembers.
const FINISHED_KEPT: usize = 2000;

/// A test of the session that ended, as its process told the session: for
/// what reports on a run of tests without reading their runner's output.
#[derive(Debug, Clone)]
pub(crate) struct Finished {
    pub(crate) suite: String,
    pub(crate) id: String,
    pub(crate) name: String,
    /// The trace of its own span: 32 hex digits, or empty.
    pub(crate) trace_id: String,
    /// When the session was told it began, and that it ended.
    pub(crate) began: std::time::SystemTime,
    pub(crate) ended: std::time::SystemTime,
    /// How it ended: unspecified when its runner did not say, or its
    /// process went without saying.
    pub(crate) outcome: pb::test_end::Outcome,
}

/// One test under way, and its data.
struct Test {
    /// The run its databases are cloned in: its process's.
    run: Arc<super::TestRun>,
    /// Whether it runs on the session's data rather than data of its own:
    /// its suite says (`"data": "shared"`).
    shared: bool,
    /// When it began.
    began: std::time::SystemTime,
    /// Its name, as its test runner names it.
    name: String,
    /// The trace of its own span, as its process said.
    trace_id: String,
    /// Its suite's name.
    suite: String,
    /// How its process said it ended, once it has (a
    /// `pb::test_end::Outcome`): what it is said to have ended as, however
    /// it is ended.
    outcome: std::sync::atomic::AtomicI32,
    /// What its data is so far. Locked while an instance is made, so that
    /// whoever asks next finds it.
    data: tokio::sync::Mutex<Data>,
    /// Its browser, once it has asked for one: see [`browser`](super::browser).
    /// Locked while it starts, so that asking twice starts one.
    browser: tokio::sync::Mutex<Option<super::browser::TestBrowser>>,
}

/// A test's data, as far as it has been made.
#[derive(Default)]
struct Data {
    /// The fixture it starts from, by the name its process gave: empty for
    /// each resource's initial state.
    fixture: String,
    /// Its instance of each database it or a service has used, by the
    /// database's name: the instance's own name in the cluster.
    databases: HashMap<String, String>,
    /// The buckets and Redis databases it or a service has used, by kind
    /// and name: each has its part of the session's, started from what its
    /// fixture saved there.
    parts: std::collections::HashSet<(i32, String)>,
    /// Its instance of each ClickHouse database it or a service has used,
    /// by the database's name: the delta that reaches it, and its name on
    /// the server.
    clickhouse: HashMap<String, (RuntimeConfig, String)>,
}

impl Data {
    /// Whether any of it is made: what it starts from is settled then.
    fn in_use(&self) -> bool {
        !self.databases.is_empty() || !self.parts.is_empty() || !self.clickhouse.is_empty()
    }
}

/// The name a run knows a fixture built in a test session by: its own,
/// apart from those of the fixtures the services' tests build in the run,
/// which are built in another way and are not the same data.
fn fixture_key(name: &str) -> String {
    match name {
        "" => String::new(),
        name => format!("{FIXTURE_KEY}{name}"),
    }
}

/// What [`fixture_key`] puts before a fixture's name.
const FIXTURE_KEY: &str = "system test/";

/// A fixture's status, as a stream is told it: by the name its process
/// gave, whatever the run knows it by.
fn fixture_status(
    name: &str,
    state: pb::fixture_status::State,
    message: &str,
) -> pb::TestOrchestrationResponse {
    super::fixture_status(
        name.strip_prefix(FIXTURE_KEY).unwrap_or(name),
        state,
        message,
    )
}

impl Tests {
    fn begin(&self, id: &str, test: Test) {
        self.lock().insert(id.to_string(), Arc::new(test));
    }

    fn get(&self, id: &str) -> Option<Arc<Test>> {
        self.lock().get(id).cloned()
    }

    fn end(&self, id: &str) -> Option<Arc<Test>> {
        self.lock().remove(id)
    }

    fn finished(&self, finished: Finished) {
        let mut list = self.finished.lock().unwrap_or_else(|e| e.into_inner());
        if list.len() >= FINISHED_KEPT {
            list.pop_front();
        }
        list.push_back(finished);
    }

    /// How many tests of `suite` are under way.
    pub(crate) fn under_way_of(&self, suite: &str) -> usize {
        self.lock()
            .values()
            .filter(|test| test.suite == suite)
            .count()
    }

    /// The tests of `suite` that began at or after `since` and have ended,
    /// in the order they ended.
    pub(crate) fn finished_since(
        &self,
        suite: &str,
        since: std::time::SystemTime,
    ) -> Vec<Finished> {
        self.finished
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|f| f.suite == suite && f.began >= since)
            .cloned()
            .collect()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<Test>>> {
        self.under_way.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Keeps `run`, which a test process of the session just joined by
    /// `key`, for as long as the session `workspace` is open, or until a
    /// process joins the run of a later source.
    ///
    /// A run is its streams' otherwise, and ends with the last: its spare
    /// clones of each database are dropped, and the fixtures it built are
    /// forgotten. A session outlives its test processes so that the next
    /// run of the tests finds the app as the last left it, built and
    /// started; this is what it finds of their data's making. Without it
    /// each run of the tests would make every template's spares again
    /// while the last run's were still being dropped.
    async fn keep(
        self: &Arc<Self>,
        registry: &Arc<super::TestRunRegistry>,
        run: &Arc<super::TestRun>,
        key: &super::TestRunKey,
        workspace: &Arc<Workspace>,
    ) {
        let mut kept = self.kept.lock().await;
        if kept.as_ref().is_some_and(|(_, kept)| kept == key) {
            return;
        }
        // A lease of the session's own, beside each stream's.
        let held = registry.acquire(key.clone(), || run.clone()).await;
        if let Some((_, earlier)) = kept.replace((held, key.clone())) {
            let registry = registry.clone();
            tokio::spawn(async move {
                if let Some(last) = registry.release(&earlier).await {
                    last.teardown(&CancellationToken::new()).await;
                }
            });
        }
        drop(kept);
        if !self.watched.swap(true, std::sync::atomic::Ordering::SeqCst) {
            let (tests, registry, done) = (self.clone(), registry.clone(), workspace.done());
            tokio::spawn(async move {
                done.cancelled().await;
                let kept = tests.kept.lock().await.take();
                if let Some((_, key)) = kept
                    && let Some(last) = registry.release(&key).await
                {
                    last.teardown(&CancellationToken::new()).await;
                }
            });
        }
    }
}

impl Test {
    /// Drops the test's data: its instances of the databases. What it
    /// stored in Redis and in buckets is under a prefix of its own in the
    /// session's, and goes with the session.
    async fn drop_data(&self) {
        let databases: Vec<String> = self
            .data
            .lock()
            .await
            .databases
            .drain()
            .map(|(_, db)| db)
            .collect();
        for database in databases {
            self.run.drop_sql_clone(&database).await;
        }
        let clickhouse: Vec<String> = self
            .data
            .lock()
            .await
            .clickhouse
            .drain()
            .map(|(_, (_, db))| db)
            .collect();
        for database in clickhouse {
            self.run.drop_clickhouse(&database).await;
        }
    }
}

/// Where a test's objects and keys are, under those of the session's own
/// bucket or Redis database.
fn data_prefix(test: &str) -> String {
    format!("encore-test/{test}/")
}

/// Makes `resources`, the session's own, the test's: its objects and keys
/// under the test's prefix, and a public bucket's URLs with its objects.
fn own_test_data(resources: &mut Resources, test: &str) {
    let prefix = data_prefix(test);
    let under = |key_prefix: Option<String>| Some(key_prefix.unwrap_or_default() + &prefix);
    for bucket in resources
        .bucket_clusters
        .iter_mut()
        .flat_map(|c| c.buckets.iter_mut())
    {
        if let Some(url) = &mut bucket.public_base_url {
            *url = run::runtime_config::public_base_url_under(url, &prefix);
        }
        bucket.key_prefix = under(bucket.key_prefix.take());
    }
    for database in resources
        .redis_clusters
        .iter_mut()
        .flat_map(|c| c.databases.iter_mut())
    {
        database.key_prefix = under(database.key_prefix.take());
    }
}

/// The most connections a process holds to one test's instance of a
/// database.
const TEST_POOL_SIZE: i32 = 8;

/// How long a service's request for a test's data waits for the test to be
/// known: the test's process says it began before it makes the call the
/// service works on, on a stream of its own, and the two are read apart.
const TEST_KNOWN_WAIT: Duration = Duration::from_secs(2);

/// Which process of a test session a stream is.
enum Role {
    /// A test process, of a suite whose tests run on the session's data
    /// when `shared`. It is the session's client `client`, and its tests'
    /// databases are cloned in `run`, which it holds by `key`.
    Tests {
        client: u64,
        shared: bool,
        run: Arc<super::TestRun>,
        key: super::TestRunKey,
        /// The stream, as the run knows the one building a fixture.
        stream: u64,
        /// The tests it began and has not ended.
        begun: std::sync::Mutex<Vec<String>>,
    },
    /// The service of this name, which the session started.
    Service(String),
}

/// A process's place in its app's test session: a system test process, which
/// is a client of the session, or one of the session's services, asking for
/// the data of the tests it does work for. Leave when the stream ends
/// ([`Session::leave`]).
pub(crate) struct Session {
    workspace: Arc<Workspace>,
    /// The daemon's workspaces: where the checkout's own run is asked of.
    workspaces: Arc<Registry>,
    role: Role,
    suite: String,
    /// Where its tests' recordings go.
    artifacts: super::browser::Artifacts,
    outputs: SharedOutputs,
    /// The tests under way in the session.
    tests: Arc<Tests>,
    registry: Arc<super::TestRunRegistry>,
    /// The driver's own description, for the roles a process hosting every
    /// service logs in with.
    postgres: crate::daemon::infra::postgres::DriverMeta,
}

impl Session {
    /// Joins the test session of the checkout at `app_root`, opening it if
    /// it is not open, as a process of `suite`'s tests. With no other test
    /// process attached, the services the source's changes made stale are
    /// built again first: a test run tests the source as it is when it
    /// starts. With one, the session is what that one's tests run against,
    /// and `warnings` says so if it is behind.
    /// The app's settings a session's process is answered from: its
    /// Postgres driver's description. Not its `[resources.*]` remaps: a test
    /// session's resources are its own ([`run::Mode::resource_bindings`]).
    fn settings(app_root: &Path) -> Result<crate::daemon::infra::postgres::DriverMeta, Status> {
        let config = encore_lib::settings::ResolvedSettings::for_app(app_root)
            .map_err(|e| Status::internal(format!("failed to load app config: {e}")))?;
        let postgres = config.postgres_driver().map_err(|e| {
            Status::invalid_argument(format!("invalid Postgres driver config: {e}"))
        })?;
        let postgres = crate::daemon::infra::InfraManager::from_config(&postgres)
            .postgres()
            .meta();
        Ok(postgres)
    }

    /// The place of the service `service` in the test session of the
    /// checkout at `app_root`, which started it: for the stream it asks for
    /// the tests' data on. The session is not kept open for it, and is not
    /// opened: a service of no session has no tests to work for.
    pub(crate) async fn of_service(
        workspaces: &Arc<Registry>,
        registry: &Arc<super::TestRunRegistry>,
        app_root: &Path,
        service: &str,
    ) -> Result<Self, Status> {
        let postgres = Self::settings(app_root)?;
        let no_session = || {
            Status::failed_precondition(format!(
                "no test session is open for the app at {} (cannot register service {service})",
                app_root.display()
            ))
        };
        let workspace = workspaces.test_session(app_root).ok_or_else(no_session)?;
        let outputs = workspace.control().outputs().await.ok_or_else(no_session)?;
        Ok(Session {
            tests: registry.tests_of(&workspace.session),
            registry: registry.clone(),
            workspace,
            workspaces: workspaces.clone(),
            role: Role::Service(service.to_string()),
            suite: String::new(),
            artifacts: Default::default(),
            outputs,
            postgres,
        })
    }

    pub(crate) async fn join(
        workspaces: &Arc<Registry>,
        registry: &Arc<super::TestRunRegistry>,
        fingerprint: u64,
        app_root: &Path,
        suite: &Suite,
        init: &pb::TestInit,
        warnings: &mut Vec<String>,
    ) -> Result<Self, Status> {
        let postgres = Self::settings(app_root)?;
        // The run the tests' databases are cloned in: the one of the source
        // as it is, which every test process of it shares.
        let prebuilt = super::build_test_run(app_root, fingerprint)?;

        let (workspace, _) = workspaces.open_test_session(app_root).await?;
        if workspace.is_closed() {
            return Err(Status::failed_precondition(
                crate::daemon::workspace::call::why_closed(&workspace).await,
            ));
        }
        if let Some(why) = workspace.unserved().await {
            return Err(Status::failed_precondition(why));
        }

        // Whether this process is the first of a test run: nobody else's
        // tests are running against the session.
        let alone = workspace.state().clients.is_empty();
        let environ = service_environ(&init.environ);
        let client = workspaces.client_id();
        // The services the suite has started before its tests are kept up
        // for as long as the process is attached.
        let service_set = match suite.start.as_slice() {
            [] => None,
            names => Some(
                encore_lib::svcset::parse(&names.join(" | "), &Default::default()).map_err(
                    |e| Status::internal(format!("invalid \"start\" setting in test suite: {e}")),
                )?,
            ),
        };
        let attached = workspace
            .attach(
                &format!("test:{} ({})", suite.name, init.pid),
                run::Attach {
                    client,
                    service_set,
                    frontends: false,
                    env: Some(Arc::new(crate::daemon::app_environment(app_root, &environ))),
                    reset: false,
                    redact: Some(init.redact),
                },
            )
            .await;
        if attached.is_none() {
            return Err(Status::failed_precondition(
                crate::daemon::workspace::call::why_closed(&workspace).await,
            ));
        }
        let outputs = match workspace.control().outputs().await {
            Some(outputs) => outputs,
            None => {
                workspace.detach(client).await;
                return Err(Status::failed_precondition(
                    crate::daemon::workspace::call::why_closed(&workspace).await,
                ));
            }
        };
        let canonical =
            encore_lib::paths::canonicalize(app_root).unwrap_or_else(|_| app_root.to_path_buf());
        let key = (canonical, fingerprint);
        let run = registry.acquire(key.clone(), || prebuilt).await;
        let tests = registry.tests_of(&workspace.session);
        tests.keep(registry, &run, &key, &workspace).await;
        let session = Session {
            outputs,
            tests,
            registry: registry.clone(),
            workspace,
            workspaces: workspaces.clone(),
            role: Role::Tests {
                client,
                shared: suite.data == encore_parser::ir::SuiteData::Shared,
                run,
                key,
                stream: super::next_stream(),
                begun: Default::default(),
            },
            suite: suite.name.clone(),
            artifacts: super::browser::Artifacts::of(app_root, suite),
            postgres,
        };

        // Attaching caught the session's parse up with the source. What
        // that made stale is rebuilt for a run that starts now; one that
        // joins tests under way leaves them the builds they started with.
        if alone {
            let deadline = Instant::now() + REBUILD_WAIT;
            let failed =
                crate::daemon::workspace::call::rebuild_and_wait(&session.workspace, deadline)
                    .await;
            if !failed.is_empty() {
                // The tests would run against code that is not the source's:
                // what does not build fails the run, as an app that does not
                // parse fails a service's tests.
                let problems = || -> Vec<String> {
                    session.workspace.with_state(|state| {
                        state
                            .problems()
                            .filter(|problem| failed.contains(&problem.unit))
                            .map(|problem| match problem.detail.trim() {
                                "" => format!("{}: {}", problem.unit, problem.summary),
                                detail => {
                                    format!("{}: {}\n{detail}", problem.unit, problem.summary)
                                }
                            })
                            .collect()
                    })
                };
                // The build's outcome is known a moment before the session's
                // state has the problem it reported.
                let mut why = problems();
                let until = Instant::now() + Duration::from_secs(1);
                while why.is_empty() && Instant::now() < until {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    why = problems();
                }
                session.leave(&CancellationToken::new()).await;
                return Err(Status::failed_precondition(format!(
                    "{} failed to build, so the test session is still running the previous \
                     build:\n{}",
                    failed.join(", "),
                    why.join("\n")
                )));
            }
        } else {
            let stale = session
                .workspace
                .with_state(|state| state.stale_services().to_vec());
            if !stale.is_empty() {
                warnings.push(format!(
                    "the test session is still running the previous build of {} because other \
                     tests are running against it; re-run the tests once they finish to pick up \
                     the latest changes",
                    stale.join(", ")
                ));
            }
        }
        Ok(session)
    }

    /// Leaves the session: the process's stream ended. A test process's
    /// tests that have not ended are ended, their data dropped, and it
    /// lets go of the run their databases were cloned in.
    pub(crate) async fn leave(&self, shutdown: &CancellationToken) {
        let Role::Tests {
            client,
            run,
            key,
            stream,
            begun,
            ..
        } = &self.role
        else {
            return;
        };
        // Whoever waits for a fixture this process was building hears it is
        // not coming.
        for name in run.fixtures_built_by(*stream).await {
            let out = fixture_status(
                &name,
                pb::fixture_status::State::Failed,
                "test process building the fixture exited before finishing",
            );
            for waiter in run.fail_fixture(&name, *stream).await {
                let _ = waiter.send(Ok(out.clone())).await;
            }
        }
        let begun: Vec<String> =
            std::mem::take(&mut *begun.lock().unwrap_or_else(|e| e.into_inner()));
        for id in begun {
            self.end_test(&id, pb::test_end::Outcome::Unspecified).await;
        }
        self.workspace.detach(*client).await;
        if let Some(last) = self.registry.release(key).await {
            debug_assert!(Arc::ptr_eq(&last, run));
            last.teardown(shutdown).await;
        }
    }

    /// A test of the process began: it is known to the session from here
    /// on, with data of its own unless its suite's tests share the
    /// session's.
    fn begin_test(&self, id: &str, name: &str, trace_id: &str) {
        let Role::Tests {
            shared, run, begun, ..
        } = &self.role
        else {
            return;
        };
        self.tests.begin(
            id,
            Test {
                run: run.clone(),
                shared: *shared,
                began: std::time::SystemTime::now(),
                name: name.to_string(),
                trace_id: trace_id.to_string(),
                suite: self.suite.clone(),
                outcome: Default::default(),
                data: Default::default(),
                browser: Default::default(),
            },
        );
        begun
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(id.to_string());
    }

    /// Notes how the test `id` ended, as its process said.
    fn note_outcome(&self, id: &str, outcome: pb::test_end::Outcome) {
        if let Some(test) = self.tests.get(id)
            && outcome != pb::test_end::Outcome::Unspecified
        {
            test.outcome
                .store(outcome as i32, std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// A test ended, as `outcome` says (or as its process said before, if
    /// it did: see [`note_outcome`](Self::note_outcome)): its browser is
    /// ended, and what it recorded written if that is kept, then its data
    /// is dropped.
    async fn end_test(&self, id: &str, outcome: pb::test_end::Outcome) {
        self.note_outcome(id, outcome);
        let outcome = self
            .tests
            .get(id)
            .and_then(|test| {
                pb::test_end::Outcome::try_from(
                    test.outcome.load(std::sync::atomic::Ordering::Relaxed),
                )
                .ok()
            })
            .filter(|said| *said != pb::test_end::Outcome::Unspecified)
            .unwrap_or(outcome);
        // While the test is still known: a page's last requests are done on
        // its data, not refused as a test's that has ended.
        if let Some(test) = self.tests.get(id) {
            let browser = test.browser.lock().await.take();
            if let Some(browser) = browser {
                let (workspace, began, id) = (self.workspace.clone(), test.began, id.to_string());
                // A task of its own: a test process is often gone, and its
                // stream with it, before its last test's recording is
                // written.
                let finishing = tokio::spawn(async move {
                    // The test's own span is stored by now, or soon is, and
                    // began in its process a moment before the session was
                    // told of the test: its trace is looked for from a
                    // little earlier than that.
                    let since = began.checked_sub(Duration::from_secs(30)).unwrap_or(began);
                    browser
                        .finish(outcome, began, || async {
                            telemetry(&workspace, &id, Some(since))
                                .await
                                .ok()
                                .map(|recorded| recorded.spans)
                        })
                        .await;
                });
                let _ = finishing.await;
            }
        }
        if let Some(test) = self.tests.end(id) {
            self.tests.finished(Finished {
                suite: test.suite.clone(),
                id: id.to_string(),
                name: test.name.clone(),
                trace_id: test.trace_id.clone(),
                began: test.began,
                ended: std::time::SystemTime::now(),
                outcome,
            });
            test.drop_data().await;
        }
        // Last: a process that goes while its test is being ended has the
        // rest of it done as its stream is left.
        if let Role::Tests { begun, .. } = &self.role {
            begun
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|begun| begun != id);
        }
    }

    /// The browser of the test `request` names, started if the test has
    /// none: see [`browser`](super::browser).
    async fn browser(&self, request: &pb::BrowserRequest) -> Result<pb::BrowserResponse, String> {
        let Some(test) = self.tests.get(&request.test_id) else {
            return Err(format!(
                "no active test {} in the test session (a browser can only be requested while \
                 a test is running)",
                request.test_id
            ));
        };
        let mut browser = test.browser.lock().await;
        if let Some(browser) = browser.as_ref() {
            return Ok(browser.response.clone());
        }
        // The addresses `encore run` has the checkout's frontends at.
        let run = crate::daemon::workspace::WorkspaceId::resolve(&self.workspace.id.app_root);
        let workspaces = self.workspaces.clone();
        let frontend_port = move |name: &str| workspaces.run_frontend_port(&run.cluster, name);
        let started = super::browser::TestBrowser::start(
            &self.workspace,
            &self.suite,
            &self.artifacts,
            &test.name,
            request,
            &frontend_port,
        )
        .await?;
        let response = started.response.clone();
        *browser = Some(started);
        Ok(response)
    }

    /// The test whose data an instance named `id` is of: a test under way
    /// that has data of its own. `None` for the session's own data: what a
    /// test of a suite that shares it asks for, and what a test process
    /// asks for outside any test. A service asks for the data of the test
    /// its work is for, and is refused that of a test that is not under
    /// way: it has ended, and its data with it.
    async fn test_of(&self, id: &str) -> Result<Option<Arc<Test>>, String> {
        let mut test = self.tests.get(id);
        if let (None, Role::Service(_)) = (&test, &self.role) {
            let until = Instant::now() + TEST_KNOWN_WAIT;
            while test.is_none() && Instant::now() < until {
                tokio::time::sleep(SETTLE_POLL).await;
                test = self.tests.get(id);
            }
            if test.is_none() {
                return Err(format!(
                    "no active test {id} in the test session: it has already ended and its data \
                     has been cleaned up (call `settled` before the test finishes to wait for \
                     background work)"
                ));
            }
        }
        Ok(test.filter(|test| !test.shared))
    }

    /// The role the process logs in to the session's databases with, and
    /// its password, in a cluster whose superuser is `superuser`: a
    /// service's own, and for a test process the one of a process hosting
    /// every service, which each database's start made a member of each
    /// service's role. The superuser where the daemon keeps no roles.
    fn sql_login(&self, superuser: (&str, &str)) -> (String, String) {
        if !roles::manages_roles(self.postgres) {
            return (superuser.0.to_string(), superuser.1.to_string());
        }
        let role = match &self.role {
            Role::Service(service) => roles::service_role(service),
            Role::Tests { .. } => roles::APP.to_string(),
        };
        let password = roles::role_password(superuser.1, &role);
        (role, password)
    }

    /// The session as the process is told of it.
    pub(crate) fn describe(&self) -> pb::SystemTest {
        let (proxy_url, gateway_urls, default_gateway) = self.workspace.with_state(|state| {
            let gateways = state.gateways();
            let proxy_url = state.proxy_url().unwrap_or_default().to_string();
            // Each gateway at its path on the app port, which resolves
            // wherever the process runs: `*.localhost` does not everywhere
            // (macOS before 26, through the system resolver).
            let gateway_urls = gateways
                .map(|g| {
                    g.urls
                        .keys()
                        .map(|name| (name.clone(), format!("{proxy_url}/{name}")))
                        .collect()
                })
                .unwrap_or_default();
            (
                proxy_url,
                gateway_urls,
                gateways
                    .map(|g| g.default_gateway.clone())
                    .unwrap_or_default(),
            )
        });
        pb::SystemTest {
            suite: self.suite.clone(),
            session: self.workspace.session.clone(),
            proxy_url,
            gateway_urls,
            default_gateway,
            frontend_urls: self.workspace.with_state(|state| state.frontend_urls()),
        }
    }

    /// Points `generator`, a test process's base config, at the session:
    /// every service at its proxy, and the process's traces at its
    /// collector.
    pub(crate) async fn base_config<'a>(
        &self,
        generator: RuntimeConfigGenerator<'a>,
    ) -> Result<RuntimeConfigGenerator<'a>, Status> {
        attached::base_config(
            &self.workspace,
            &self.outputs,
            "the test session",
            generator,
        )
        .await
    }

    /// The instance `create` asks for, as a config delta: a test's own of
    /// the resource, made if this is the first time any process asks for
    /// it, or the session's own, which the services were started with (see
    /// [`Self::test_of`]).
    ///
    /// A test's instance of a database is a clone of the database as its
    /// migrations leave it, in the session's cluster. Its instance of a
    /// bucket or a Redis database is the session's, under a prefix of the
    /// test's. A topic has no instances: what a test publishes is the
    /// app's subscriptions' to handle, and each message says which test it
    /// is for.
    async fn instance(
        &self,
        meta: &AppProto,
        env: &EnvDesc,
        deploy_id: &str,
        create: &pb::CreateInstanceRequest,
    ) -> Result<RuntimeConfig, String> {
        let name = create.encore_name.as_str();
        let generator = || RuntimeConfigGenerator::new(meta, env.clone(), deploy_id);
        let kind = pb::ResourceKind::try_from(create.kind).unwrap_or_default();
        let test = self.test_of(&create.instance_id).await?;
        let mut delta = match kind {
            pb::ResourceKind::SqlDatabase if test.is_some() => {
                let test = test.as_ref().expect("checked");
                let known = meta
                    .data
                    .resources
                    .as_ref()
                    .is_some_and(|r| r.sql_databases.contains_key(name));
                if !known {
                    return Err(format!("database {name:?} is not declared by this app"));
                }
                let conn = test
                    .run
                    .ensure_conn()
                    .await
                    .map_err(|e| format!("database {name}: {e}"))?;
                let mut data = test.data.lock().await;
                let database = match data.databases.get(name) {
                    Some(database) => database.clone(),
                    None => {
                        // A clone of what its fixture saved of the database,
                        // or of the database as its migrations leave it.
                        let fixture = fixture_key(&data.fixture);
                        let (_, database) = test
                            .run
                            .provision_sql(
                                meta,
                                env,
                                deploy_id,
                                name,
                                &create.instance_id,
                                &fixture,
                            )
                            .await
                            .map_err(|e| format!("database {name}: {e}"))?;
                        data.databases.insert(name.to_string(), database.clone());
                        database
                    }
                };
                drop(data);
                let (username, password) =
                    self.sql_login((&conn.superuser.username, &conn.superuser.password));
                let mut delta = generator()
                    .sql_tls(conn.tls)
                    .sql_cluster(
                        conn.host.clone(),
                        [SqlDatabaseConn {
                            encore_name: name.to_string(),
                            cloud_name: database,
                            username,
                            password,
                        }],
                    )
                    .for_tests();
                // Every process that works for a test has a pool on each of
                // the test's databases it uses: small ones, so that tests
                // running side by side stay within what the cluster takes.
                let pools = delta
                    .infra
                    .iter_mut()
                    .flat_map(|infra| &mut infra.resources)
                    .flat_map(|resources| &mut resources.sql_clusters)
                    .flat_map(|cluster| &mut cluster.databases)
                    .flat_map(|database| &mut database.conn_pools);
                for pool in pools {
                    pool.max_connections = TEST_POOL_SIZE;
                }
                delta
            }
            pb::ResourceKind::PubsubSubscription => {
                return Err(format!(
                    "subscription {} runs automatically in its declaring service during system \
                     tests; wait for published messages to be processed with `settled` instead \
                     of delivering directly",
                    create.subscription_name
                ));
            }
            // A test's own instance: a database of its own beside the
            // session's, made fresh and migrated, which goes with the test.
            pb::ResourceKind::ClickhouseDatabase if test.is_some() => {
                let test = test.as_ref().expect("checked");
                let mut data = test.data.lock().await;
                let delta = match data.clickhouse.get(name) {
                    Some((delta, _)) => delta.clone(),
                    None => {
                        let fixture = fixture_key(&data.fixture);
                        let (delta, database) = test
                            .run
                            .provision_clickhouse(
                                meta,
                                env,
                                deploy_id,
                                name,
                                &create.instance_id,
                                &fixture,
                            )
                            .await
                            .map_err(|e| format!("ClickHouse database {name}: {e}"))?;
                        data.clickhouse
                            .insert(name.to_string(), (delta.clone(), database));
                        delta
                    }
                };
                drop(data);
                delta
            }
            // The session's own, which its services use, reached directly
            // as the process hosting every service. A test's own bucket or
            // Redis database is the session's, under a prefix of the test's.
            _ => {
                attached::own_instance(
                    &self.workspace,
                    &self.outputs,
                    meta,
                    "the test session",
                    generator(),
                    |username, password| self.sql_login((username, password)),
                    kind,
                    name,
                )
                .await?
            }
        };
        attached::only(&mut delta, kind, name)?;
        if test.is_some()
            && let Some(resources) = delta.infra.as_mut().and_then(|i| i.resources.as_mut())
        {
            own_test_data(resources, &create.instance_id);
        }
        if let Some(test) = &test {
            self.seed(test, kind, name, &delta).await?;
        }
        Ok(delta)
    }

    /// Starts `test`'s part of the bucket or Redis database `name`, which
    /// `delta` says where is, from what the test's fixture saved of it: the
    /// first time the part is asked for, before anything is done on it. A
    /// test with no fixture, and a resource its fixture's setup left alone,
    /// start empty.
    async fn seed(
        &self,
        test: &Test,
        kind: pb::ResourceKind,
        name: &str,
        delta: &RuntimeConfig,
    ) -> Result<(), String> {
        if !matches!(
            kind,
            pb::ResourceKind::Bucket | pb::ResourceKind::CacheCluster
        ) {
            return Ok(());
        }
        let mut data = test.data.lock().await;
        if !data.parts.insert((kind as i32, name.to_string())) {
            return Ok(());
        }
        let fixture = fixture_key(&data.fixture);
        if fixture.is_empty() {
            return Ok(());
        }
        let resources = delta.infra.as_ref().and_then(|i| i.resources.as_ref());
        let seeded = match kind {
            pb::ResourceKind::Bucket => {
                let saved = test
                    .run
                    .fixture_source(&fixture, |saved| saved.buckets.get(name).cloned())
                    .await
                    .map_err(|e| e.to_string());
                let bucket = resources
                    .and_then(|r| r.bucket_clusters.first())
                    .and_then(|c| c.buckets.first());
                let data_dir = self
                    .outputs
                    .lock()
                    .unwrap()
                    .objects
                    .clone()
                    .map(|o| o.data_dir);
                match (saved, bucket, data_dir) {
                    (Err(err), ..) => Err(err),
                    (Ok(Some(saved)), Some(bucket), Some(data_dir)) => {
                        let part = data_dir
                            .join(&bucket.cloud_name)
                            .join(bucket.key_prefix.as_deref().unwrap_or_default());
                        tokio::task::spawn_blocking(move || {
                            encore_infra_emu::gcs::clone_tree(&saved, &part)
                        })
                        .await
                        .map_err(|e| e.to_string())
                        .and_then(|copied| copied.map_err(|e| e.to_string()))
                    }
                    _ => Ok(()),
                }
            }
            _ => {
                let saved = test
                    .run
                    .fixture_source(&fixture, |saved| saved.redis.get(name).cloned())
                    .await
                    .map_err(|e| e.to_string());
                let database = resources
                    .and_then(|r| r.redis_clusters.first())
                    .and_then(|c| c.databases.first());
                let handle = self.outputs.lock().unwrap().redis.clone();
                match (saved, database, handle) {
                    (Err(err), ..) => Err(err),
                    (Ok(Some(saved)), Some(database), Some(handle)) => handle
                        .copy_prefix(
                            database.database_idx as usize,
                            &saved,
                            database.key_prefix.as_deref().unwrap_or_default(),
                        )
                        .await
                        .map(|_| ())
                        .map_err(|e| e.to_string()),
                    _ => Ok(()),
                }
            }
        };
        seeded.map_err(|err| {
            // Not made: whoever asks next tries again.
            data.parts.remove(&(kind as i32, name.to_string()));
            format!(
                "{name}: failed to initialize test data from fixture {:?}: {err}",
                data.fixture
            )
        })
    }

    /// Has the data of the test `test_id` start from the fixture `fixture`:
    /// refused once any of it is made, which a service the test called may
    /// have done.
    async fn use_fixture(&self, test_id: &str, fixture: &str) -> Result<(), String> {
        let test = self
            .tests
            .get(test_id)
            .ok_or_else(|| format!("no active test {test_id} in the test session"))?;
        let mut data = test.data.lock().await;
        if data.fixture == fixture {
            return Ok(());
        }
        if data.in_use() {
            return Err(
                "test data is already in use by the test or a service it called, so the fixture \
                 can no longer be changed; load the fixture before making any calls to the app"
                    .to_string(),
            );
        }
        data.fixture = fixture.to_string();
        Ok(())
    }

    /// Answers the process's request for the fixture `name`: ready, its to
    /// build, or `None` while another process builds it, which is told how
    /// that went when it is over.
    async fn acquire_fixture(
        &self,
        meta: &AppProto,
        name: &str,
        tx: &mpsc::Sender<Result<pb::TestOrchestrationResponse, Status>>,
    ) -> Option<pb::TestOrchestrationResponse> {
        use pb::fixture_status::State;
        let Role::Tests { run, stream, .. } = &self.role else {
            return Some(fixture_status(
                name,
                State::Failed,
                "services cannot build fixtures",
            ));
        };
        let state = match run
            .acquire_fixture(meta, &fixture_key(name), *stream, tx)
            .await
        {
            super::FixtureReply::Ready => State::Ready,
            super::FixtureReply::Build => State::Build,
            super::FixtureReply::Wait => return None,
        };
        Some(fixture_status(name, state, ""))
    }

    /// Saves the data of the test `req.instance_id`, the scope a fixture's
    /// setup ran in, as the fixture: what the app's services made of the
    /// setup's calls, and what the setup wrote itself. Its databases become
    /// templates, its buckets' objects are set aside, and its keys in the
    /// Redis databases stay where they are, for the tests that start from
    /// the fixture to be given copies of. Returns the answer, and who else
    /// waits for it.
    async fn save_fixture(
        &self,
        meta: &AppProto,
        req: &pb::SaveFixtureRequest,
    ) -> (
        pb::TestOrchestrationResponse,
        Vec<mpsc::Sender<Result<pb::TestOrchestrationResponse, Status>>>,
    ) {
        use pb::fixture_status::State;
        let Role::Tests { run, stream, .. } = &self.role else {
            let out = fixture_status(&req.name, State::Failed, "services cannot build fixtures");
            return (out, Vec::new());
        };
        let key = fixture_key(&req.name);
        let saved = async {
            let test = self.tests.get(&req.instance_id).ok_or_else(|| {
                format!(
                    "scope {} in which the fixture was built has ended",
                    req.instance_id
                )
            })?;
            let mut data = test.data.lock().await;
            let (objects, bases) = {
                let out = self.outputs.lock().unwrap();
                (
                    out.objects.clone().map(|o| o.data_dir),
                    out.cache.clone().map(|c| c.databases).unwrap_or_default(),
                )
            };
            let prefix = data_prefix(&req.instance_id);
            let mut buckets = Vec::new();
            let mut redis = HashMap::new();
            for (kind, name) in &data.parts {
                if *kind == pb::ResourceKind::Bucket as i32 {
                    if let Some(dir) = &objects {
                        buckets.push((name.clone(), dir.join(name).join(&prefix)));
                    }
                } else if bases.contains_key(name) {
                    // Where its keys are, in full: under the database's own
                    // prefix in the session's server.
                    let base = run::runtime_config::redis_key_prefix(name);
                    redis.insert(name.clone(), format!("{base}{prefix}"));
                }
            }
            // The databases are the fixture's from here on: not dropped
            // when the scope ends.
            let databases = std::mem::take(&mut data.databases);
            let clickhouse = std::mem::take(&mut data.clickhouse)
                .into_iter()
                .map(|(name, (_, database))| (name, database))
                .collect();
            run.save_fixture(
                &key,
                *stream,
                &fixture_key(&req.parent),
                databases,
                buckets,
                redis,
                clickhouse,
                Some(meta),
            )
            .await
            .map_err(|e| e.to_string())
        }
        .await;
        match saved {
            Ok((waiters, note)) => (fixture_status(&req.name, State::Ready, &note), waiters),
            Err(message) => {
                tracing::warn!(fixture = %req.name, error = %message, "system test fixture: could not save");
                let waiters = run.fail_fixture(&key, *stream).await;
                (fixture_status(&req.name, State::Failed, &message), waiters)
            }
        }
    }

    /// The process gave up building the fixture `name`: whoever waits for
    /// it is told why.
    async fn fail_fixture(&self, name: &str, message: &str) {
        let Role::Tests { run, stream, .. } = &self.role else {
            return;
        };
        let out = fixture_status(name, pb::fixture_status::State::Failed, message);
        for waiter in run.fail_fixture(&fixture_key(name), *stream).await {
            let _ = waiter.send(Ok(out.clone())).await;
        }
    }

    /// Answers a [`pb::SystemRequest`]; `None` for one that is told, not
    /// asked.
    async fn request(
        &self,
        meta: &AppProto,
        request: pb::SystemRequest,
    ) -> Option<pb::SystemResponse> {
        use pb::system_request::Req;
        use pb::system_response::Resp;
        let answer = |resp: Result<Resp, String>| {
            let (resp, error) = match resp {
                Ok(resp) => (Some(resp), String::new()),
                Err(error) => (None, error),
            };
            Some(pb::SystemResponse {
                id: request.id,
                error,
                resp,
            })
        };
        if let Role::Service(service) = &self.role {
            return answer(Err(format!(
                "{service} is a service in the test session, not a test"
            )));
        }
        match request.req {
            // Taken in turn by the stream: see `drive_stream`.
            Some(Req::TestBegin(_)) => None,
            Some(Req::TestEnd(end)) => {
                tracing::debug!(test = %end.test_id, "system test: ended");
                self.end_test(&end.test_id, end.outcome()).await;
                None
            }
            Some(Req::Settled(req)) => {
                let timeout = match req.timeout_ms {
                    0 => SETTLE_TIMEOUT,
                    ms => Duration::from_millis(ms),
                };
                // A test with data of its own waits for what carries its id.
                // Tests that share the session's data wait for all of it:
                // what the app does for no test, it does on that data.
                let test = match &self.role {
                    Role::Tests { shared: false, .. } => req.test_id.as_str(),
                    _ => "",
                };
                let pending = settled(&self.workspace, &self.outputs, meta, test, timeout).await;
                answer(Ok(Resp::Settled(pb::SettledResponse {
                    settled: pending.is_empty(),
                    pending,
                })))
            }
            Some(Req::Fixture(req)) => answer(
                self.use_fixture(&req.test_id, &req.fixture)
                    .await
                    .map(|()| Resp::Fixture(pb::TestFixtureResponse {})),
            ),
            Some(Req::Telemetry(req)) => {
                let test = self.tests.get(&req.test_id);
                let began = test.as_ref().map(|test| test.began);
                let recording = match &test {
                    Some(test) => test
                        .browser
                        .lock()
                        .await
                        .as_ref()
                        .map(|browser| browser.response.recording.clone())
                        .unwrap_or_default(),
                    None => String::new(),
                };
                answer(
                    telemetry(&self.workspace, &req.test_id, began)
                        .await
                        .map(|recorded| {
                            Resp::Telemetry(pb::TestTelemetryResponse {
                                recording,
                                ..recorded
                            })
                        }),
                )
            }
            Some(Req::Browser(req)) => answer(self.browser(&req).await.map(Resp::Browser)),
            None => answer(Err("empty system request".to_string())),
        }
    }
}

/// What the session recorded for the test `test_id`: the spans of every
/// trace with a span of the test's, and the lines logged in them. Read once
/// the store has taken nothing in for [`TELEMETRY_QUIET`].
///
/// With them, for a test that began at `began` and is under way, the calls
/// between services made since that carried no test and no trace of their
/// request's ([`strays`]): a service that calls another without its
/// request's context loses the test, and nothing but when it was made ties
/// such a call to the test that caused it.
async fn telemetry(
    workspace: &Workspace,
    test_id: &str,
    began: Option<std::time::SystemTime>,
) -> Result<pb::TestTelemetryResponse, String> {
    use crate::daemon::trace::{TraceFilter, TraceQuery};
    use encore_telemetry::otlp::collector::logs::v1::ExportLogsServiceRequest;
    use encore_telemetry::otlp::collector::trace::v1::ExportTraceServiceRequest;
    use prost::Message as _;

    let store = workspace.store().clone();
    // Named as its records name it (see the workspace's hub).
    let checkout = workspace.id.worktree.clone();
    let deadline = Instant::now() + TELEMETRY_WAIT;
    let (mut cursor, mut since) = (store.cursor(), Instant::now());
    while since.elapsed() < TELEMETRY_QUIET && Instant::now() < deadline {
        tokio::time::sleep(SETTLE_POLL).await;
        let now = store.cursor();
        if now != cursor {
            (cursor, since) = (now, Instant::now());
        }
    }

    // Everything of a test is from after it began: no need to read the
    // session's whole history for it, which tests before it wrote.
    let since = began.map(|began| {
        began
            .duration_since(std::time::UNIX_EPOCH)
            .map(|since| since.as_nanos() as u64)
            .unwrap_or_default()
    });
    let filter = TraceFilter {
        attributes: vec![(
            encore_telemetry::semconv::attr::ENCORE_TEST_ID.to_string(),
            test_id.to_string(),
        )],
        since_unix_nanos: since,
        ..Default::default()
    };
    tokio::task::spawn_blocking(move || {
        let mut spans = ExportTraceServiceRequest::default();
        let mut logs = ExportLogsServiceRequest::default();
        let page = store
            .list_traces(&TraceQuery {
                limit: TELEMETRY_TRACES,
                workspace: None,
                filter,
                before: None,
            })
            .map_err(|err| format!("failed to read test traces: {err}"))?;
        // Oldest first: the test's own trace, then what followed.
        for row in page.traces.iter().rev() {
            let trace = store
                .get_trace(&row.trace_id)
                .map_err(|err| format!("failed to read trace {}: {err}", row.trace_id))?;
            if let Some(trace) = trace {
                spans.resource_spans.extend(trace.resource_spans);
                logs.resource_logs.extend(trace.resource_logs);
            }
        }
        let of_test: Vec<_> = page.traces.iter().map(|row| row.trace_id).collect();
        let strays = match began {
            Some(began) => strays(&store, &checkout, began, &of_test)?,
            None => ExportTraceServiceRequest::default(),
        };
        Ok(pb::TestTelemetryResponse {
            spans: spans.encode_to_vec(),
            logs: logs.encode_to_vec(),
            strays: strays.encode_to_vec(),
            recording: String::new(),
        })
    })
    .await
    .map_err(|err| format!("failed to read test telemetry: {err}"))?
}

/// The most calls that carried no test a test is told of, of each kind.
const STRAY_TRACES: u32 = 10;

/// The spans of the calls between services of the checkout `checkout` made
/// since `since` that the proxy judged to have lost their request's
/// context, trace and all, and that say no test: not those in the traces
/// `of_test`, which are a test's already, nor those that carry another
/// test's id. Not another checkout's either: the checkouts of a namespace
/// share the store, and their tests may run at the same time.
fn strays(
    store: &crate::daemon::trace::TraceStore,
    checkout: &str,
    since: std::time::SystemTime,
    of_test: &[encore_telemetry::otlp::items::TraceId],
) -> Result<encore_telemetry::otlp::collector::trace::v1::ExportTraceServiceRequest, String> {
    use crate::daemon::trace::{TraceFilter, TraceQuery};
    use encore_telemetry::semconv::attr;
    use encore_telemetry::semconv::value::encore_propagation as verdict;

    let since = since
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or_default();
    let mut strays =
        encore_telemetry::otlp::collector::trace::v1::ExportTraceServiceRequest::default();
    // A call in its request's trace without its Request Context is in a
    // trace of the test's, and read with it.
    for lost in [verdict::UNTRACED, verdict::DETACHED] {
        let page = store
            .list_traces(&TraceQuery {
                limit: STRAY_TRACES,
                workspace: Some(checkout),
                filter: TraceFilter {
                    attributes: vec![(attr::ENCORE_PROPAGATION.to_string(), lost.to_string())],
                    since_unix_nanos: Some(since),
                    ..Default::default()
                },
                before: None,
            })
            .map_err(|err| format!("failed to read untraced calls: {err}"))?;
        for row in page.traces.iter().rev() {
            if of_test.contains(&row.trace_id) {
                continue;
            }
            let trace = store
                .get_trace(&row.trace_id)
                .map_err(|err| format!("failed to read trace {}: {err}", row.trace_id))?;
            let Some(trace) = trace else { continue };
            let says_a_test = trace
                .resource_spans
                .iter()
                .flat_map(|resource| &resource.scope_spans)
                .flat_map(|scope| &scope.spans)
                .flat_map(|span| &span.attributes)
                .any(|attribute| attribute.key == attr::ENCORE_TEST_ID);
            if !says_a_test {
                strays.resource_spans.extend(trace.resource_spans);
            }
        }
    }
    Ok(strays)
}

/// What is still under way in a session.
#[derive(Default)]
struct UnderWay {
    /// A line each: empty when the session is settled.
    pending: Vec<String>,
    /// Whether all of it is stuck: nothing that would finish it is running.
    stuck: bool,
}

/// The test each message seen on a queue was published for, by the message's
/// id: `None` for one that says none. Kept while a test waits, so that a
/// message is read once however often its queue is looked at.
type Seen = HashMap<String, Option<String>>;

/// The id of the test a request or message is for, from the wire form of
/// the Request Context field that says it. `None` for no field, and for one
/// that holds no id.
pub(crate) fn test_of(field: &str) -> Option<String> {
    if field.is_empty() {
        return None;
    }
    serde_json::from_slice(&encore_reqauth::reqctx::decode(field).ok()?).ok()
}

/// How many of a channel's messages are under way for the test `test`, by
/// state: those published for it. All of the channel's for no `test`, and
/// when its queue cannot be read.
async fn under_way_on(
    nsqd: &Nsqd,
    channel: &ChannelSummary,
    test: &str,
    seen: &mut Seen,
) -> (u64, u64, u64) {
    use encore_infra_emu::nsq::DeliveryState;
    let all = (channel.waiting, channel.in_flight, channel.retrying);
    if test.is_empty() {
        return all;
    }
    let attribute = crate::daemon::infra::pubsub::test_attribute();
    let states = vec![
        DeliveryState::InFlight,
        DeliveryState::Waiting,
        DeliveryState::Retrying,
    ];
    let (mut waiting, mut in_flight, mut retrying) = (0, 0, 0);
    let mut offset = 0;
    loop {
        let Ok(page) = nsqd
            .queue(
                &channel.topic,
                &channel.channel,
                states.clone(),
                offset,
                256,
            )
            .await
        else {
            return all;
        };
        if page.messages.is_empty() {
            break;
        }
        offset += page.messages.len();
        for queued in &page.messages {
            let of = match seen.get(&queued.id) {
                Some(of) => of.clone(),
                None => {
                    let of = match nsqd.message(&queued.id).await {
                        Ok(Some(detail)) => crate::daemon::infra::pubsub::describe(&detail.body)
                            .attributes
                            .get(&attribute)
                            .and_then(|field| test_of(field)),
                        // Gone as it was looked at: done with.
                        Ok(None) => continue,
                        Err(_) => None,
                    };
                    seen.insert(queued.id.clone(), of.clone());
                    of
                }
            };
            if of.as_deref() != Some(test) {
                continue;
            }
            match queued.state {
                DeliveryState::InFlight => in_flight += 1,
                DeliveryState::Retrying => retrying += 1,
                _ => waiting += 1,
            }
        }
        if offset as u64 >= page.total {
            break;
        }
    }
    (waiting, in_flight, retrying)
}

/// What is still under way in the session for the test `test`: what carries
/// its id. Everything, for no `test`.
async fn under_way(
    workspace: &Workspace,
    outputs: &SharedOutputs,
    meta: &AppProto,
    test: &str,
    seen: &mut Seen,
) -> UnderWay {
    let mut pending: Vec<String> = workspace.with_state(|state| {
        state
            .requests_in_flight()
            // A delivery under way is the broker's to say, below: its
            // message says which test it is for.
            .filter(|request| request.source != pb::RunRequestSource::Pubsub as i32)
            .filter(|request| test.is_empty() || request.test_id == test)
            .map(|request| {
                let what = match request.service.as_str() {
                    "" => "a request".to_string(),
                    service => format!("{service}: handling"),
                };
                [what.as_str(), &request.method, &request.path]
                    .into_iter()
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect()
    });
    let mut stuck = pending.is_empty();
    let nsqd = outputs.lock().unwrap().pubsub_nsqd.clone();
    if let Some(nsqd) = nsqd {
        for channel in nsqd.channels().await {
            // A paused subscription delivers nothing until it is resumed:
            // what waits on it is not on its way anywhere.
            if channel.is_paused() {
                continue;
            }
            if channel.waiting + channel.in_flight + channel.retrying == 0 {
                continue;
            }
            let (waiting, in_flight, retrying) = under_way_on(&nsqd, &channel, test, seen).await;
            let mut counts = Vec::new();
            for (count, what) in [
                (waiting, "waiting"),
                (in_flight, "being handled"),
                (retrying, "to be retried"),
            ] {
                if count > 0 {
                    counts.push(format!("{count} {what}"));
                }
            }
            if counts.is_empty() {
                continue;
            }
            let mut line = format!(
                "subscription {} of topic {}: {}",
                channel.channel,
                channel.topic,
                counts.join(", ")
            );
            // Messages nobody is there to take, because the service that
            // would does not start, wait for good.
            let why = match channel.consumers == 0 && channel.in_flight == 0 {
                true => subscriber(meta, &channel.topic, &channel.channel)
                    .and_then(|service| not_starting(workspace, &service)),
                false => None,
            };
            match why {
                Some(why) => line.push_str(&format!(" ({why})")),
                None => stuck = false,
            }
            pending.push(line);
        }
    }
    UnderWay {
        stuck: stuck && !pending.is_empty(),
        pending,
    }
}

/// The service that handles the subscription the broker knows as `channel`
/// of `topic`.
fn subscriber(meta: &AppProto, topic: &str, channel: &str) -> Option<String> {
    use crate::daemon::run::runtime_config::ensure_valid_nsq_name;
    let resources = meta.data.resources.as_ref()?;
    resources
        .pubsub_subscriptions
        .values()
        .find(|sub| {
            ensure_valid_nsq_name(&sub.topic) == topic
                && ensure_valid_nsq_name(&sub.name) == channel
        })
        .and_then(|sub| Some(sub.def.as_ref()?.service_name.clone()))
}

/// Why `service` is not running, if that is because it fails to: the
/// problem the session reports of it, while it is down. One being built or
/// started again, as after a change to its source, may yet come up.
fn not_starting(workspace: &Workspace, service: &str) -> Option<String> {
    use crate::daemon::pb::RunUnitState;
    workspace.with_state(|state| {
        let down = state.service(service).is_none_or(|unit| {
            matches!(
                RunUnitState::try_from(unit.state),
                Ok(RunUnitState::Failed | RunUnitState::Inactive | RunUnitState::Unspecified)
            )
        });
        if !down {
            return None;
        }
        state
            .problems()
            .find(|problem| problem.unit == service && !problem.previous_build)
            .map(|problem| format!("{service} is not running: {}", problem.summary))
    })
}

/// Waits until nothing is under way in the session for the test `test`, and
/// has not been for [`SETTLE_QUIET`], or `timeout` has passed: what was
/// still under way then, a line each, and nothing if it settled. It does
/// not wait out its time for what will never finish: see [`SETTLE_STUCK`].
///
/// What is the test's is what carries its id: the requests made for it and
/// the messages published for it, and so what those cause, for as long as
/// the app's services pass their context on. Nothing else is waited for, so
/// tests running side by side do not wait for each other, nor for what the
/// app does for no test: a service that takes its time to start for a call
/// that carries none holds up nobody. Work that lost the test's id, in a
/// service that dropped its request's context, is not waited for either: it
/// is done on the session's data, where the test would not find it, and the
/// test's telemetry says which call lost it.
///
/// With no `test`, everything in the session is waited for: what the tests
/// of a suite that shares the session's data ask, since work for no test is
/// done on the data they read.
///
/// A request is under way from when the session's proxy or a gateway took
/// it to when it was answered, a message from when it was published to a
/// subscription to when the subscription is done with it: handled, or dead
/// after its last retry. What a service does that leaves it by neither — a
/// task that goes on after its request was answered — is not seen.
async fn settled(
    workspace: &Workspace,
    outputs: &SharedOutputs,
    meta: &AppProto,
    test: &str,
    timeout: Duration,
) -> Vec<String> {
    let deadline = Instant::now() + timeout;
    let mut quiet_since: Option<Instant> = None;
    let mut stuck_since: Option<Instant> = None;
    let mut seen = Seen::new();
    loop {
        let UnderWay { pending, stuck } =
            under_way(workspace, outputs, meta, test, &mut seen).await;
        let now = Instant::now();
        match pending.is_empty() {
            true => {
                if now.duration_since(*quiet_since.get_or_insert(now)) >= SETTLE_QUIET {
                    return Vec::new();
                }
            }
            false => quiet_since = None,
        }
        match stuck {
            true => {
                if now.duration_since(*stuck_since.get_or_insert(now)) >= SETTLE_STUCK {
                    return pending;
                }
            }
            false => stuck_since = None,
        }
        if now >= deadline || workspace.is_closed() {
            return match pending.is_empty() {
                // Quiet, but not for long enough to say it is settled.
                true => vec![
                    "background work started by the test just finished and has not yet settled"
                        .to_string(),
                ],
                false => pending,
            };
        }
        tokio::time::sleep(SETTLE_POLL).await;
    }
}

/// What drives a system test process's stream after its handshake.
pub(crate) struct StreamParams {
    pub session: Session,
    pub meta: Arc<AppProto>,
    pub env: EnvDesc,
    pub deploy_id: String,
}

/// Drives a system test process's stream until the process ends it, then
/// leaves the session.
pub(crate) async fn drive_stream(
    params: StreamParams,
    mut inbound: Streaming<pb::TestOrchestrationRequest>,
    tx: mpsc::Sender<Result<pb::TestOrchestrationResponse, Status>>,
    shutdown: CancellationToken,
) {
    use pb::test_orchestration_request::Msg as Req;
    use pb::test_orchestration_response::Msg as Resp;

    let params = Arc::new(params);
    let reply = |msg: Resp| pb::TestOrchestrationResponse { msg: Some(msg) };
    // Requests are answered as each is ready, not in the order asked: a test
    // waiting for the session to settle must not hold up another's database.
    let mut answers = tokio::task::JoinSet::new();
    loop {
        let msg = tokio::select! {
            _ = shutdown.cancelled() => break,
            _ = tx.closed() => break,
            Some(_) = answers.join_next(), if !answers.is_empty() => continue,
            msg = inbound.message() => match msg {
                Ok(Some(msg)) => msg,
                Ok(None) | Err(_) => break,
            },
        };
        let (params, tx) = (params.clone(), tx.clone());
        match msg.msg {
            Some(Req::CreateInstance(create)) => {
                answers.spawn(async move {
                    let made = params
                        .session
                        .instance(&params.meta, &params.env, &params.deploy_id, &create)
                        .await;
                    let msg = match made {
                        Ok(delta) => Resp::InstanceReady(pb::InstanceReady {
                            kind: create.kind,
                            encore_name: create.encore_name,
                            instance_id: create.instance_id,
                            runtime_config_delta: Some(delta),
                        }),
                        Err(message) => Resp::Error(pb::OrchestrationError {
                            message,
                            fatal: false,
                            instance: Some(pb::FailedInstance {
                                kind: create.kind,
                                encore_name: create.encore_name,
                                instance_id: create.instance_id,
                            }),
                        }),
                    };
                    let _ = tx.send(Ok(reply(msg))).await;
                });
            }
            // The session's resources are its own: nothing to tear down.
            Some(Req::ReleaseInstance(_)) => {}
            // In turn, not as each is ready: a test is known to the
            // session before what the process asks next is read.
            Some(Req::System(pb::SystemRequest {
                req: Some(pb::system_request::Req::TestBegin(begin)),
                ..
            })) => {
                tracing::debug!(test = %begin.test_id, name = %begin.name, "system test: began");
                params
                    .session
                    .begin_test(&begin.test_id, &begin.name, &begin.trace_id);
            }
            Some(Req::System(request)) => {
                // How a test ended is noted in turn, before anything waits:
                // a process that goes the moment after has its tests ended
                // as it leaves, and that must find it.
                if let Some(pb::system_request::Req::TestEnd(end)) = &request.req {
                    params.session.note_outcome(&end.test_id, end.outcome());
                }
                answers.spawn(async move {
                    if let Some(response) = params.session.request(&params.meta, request).await {
                        let _ = tx.send(Ok(reply(Resp::System(response)))).await;
                    }
                });
            }
            // Never in the loop itself: a fixture takes its time, and what
            // the process's other tests say meanwhile must be read.
            Some(Req::AcquireFixture(req)) => {
                answers.spawn(async move {
                    let answer = params
                        .session
                        .acquire_fixture(&params.meta, &req.name, &tx)
                        .await;
                    if let Some(answer) = answer {
                        let _ = tx.send(Ok(answer)).await;
                    }
                });
            }
            Some(Req::SaveFixture(req)) => {
                answers.spawn(async move {
                    // Its scope has settled: nothing of it is still being made.
                    let (out, waiters) = params.session.save_fixture(&params.meta, &req).await;
                    for waiter in waiters {
                        let _ = waiter.send(Ok(out.clone())).await;
                    }
                    let _ = tx.send(Ok(out)).await;
                });
            }
            Some(Req::FailFixture(req)) => {
                tracing::info!(fixture = %req.name, error = %req.message, "system test fixture: its setup failed");
                answers.spawn(async move {
                    params.session.fail_fixture(&req.name, &req.message).await;
                });
            }
            Some(Req::Init(_)) | None => {}
        }
    }
    answers.shutdown().await;
    params.session.leave(&shutdown).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use encore_parser::ir::{ServiceLang, TestConfig};

    fn suite(name: &str, root: &Path) -> Suite {
        Suite {
            name: name.to_string(),
            lang: ServiceLang::Go,
            test: TestConfig::default_for(ServiceLang::Go),
            root_dir: root.to_string_lossy().into_owned(),
            clients: None,
            gateways: None,
            client_graphql: Default::default(),
            gateway_graphql: Default::default(),
            start: Vec::new(),
            data: Default::default(),
            hidden: false,
        }
    }

    #[test]
    fn a_tests_own_bucket_has_its_objects_and_public_urls_under_its_prefix() {
        use encore_lib::runtimepb::{Bucket, BucketCluster, RedisCluster, RedisDatabase};
        let bucket = |key_prefix: Option<&str>, public_base_url: Option<&str>| Bucket {
            key_prefix: key_prefix.map(str::to_string),
            public_base_url: public_base_url.map(str::to_string),
            ..Default::default()
        };
        let mut resources = Resources {
            bucket_clusters: vec![BucketCluster {
                buckets: vec![
                    bucket(None, Some("http://e/objects/files")),
                    bucket(Some("session/"), Some("http://e/objects/files/session")),
                    bucket(None, None),
                ],
                ..Default::default()
            }],
            redis_clusters: vec![RedisCluster {
                databases: vec![RedisDatabase {
                    key_prefix: Some("cache/".into()),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        own_test_data(&mut resources, "t1");

        let buckets: Vec<_> = resources.bucket_clusters[0]
            .buckets
            .iter()
            .map(|b| (b.key_prefix.as_deref(), b.public_base_url.as_deref()))
            .collect();
        assert_eq!(
            buckets,
            [
                (
                    Some("encore-test/t1/"),
                    Some("http://e/objects/files/encore-test/t1")
                ),
                (
                    Some("session/encore-test/t1/"),
                    Some("http://e/objects/files/session/encore-test/t1")
                ),
                (Some("encore-test/t1/"), None),
            ]
        );
        assert_eq!(
            resources.redis_clusters[0].databases[0]
                .key_prefix
                .as_deref(),
            Some("cache/encore-test/t1/")
        );
    }

    #[test]
    fn a_suite_reads_what_its_code_reads_the_value_of() {
        use encore_parser::ir::{Operation, ResourceKind, ResourceRef, ResourceUse, SuiteUsage};
        let used = |kind, name: &str, operations: &[Operation]| ResourceUse {
            resource: ResourceRef {
                kind,
                name: name.to_string(),
            },
            operations: operations.to_vec(),
        };
        let usage = [
            SuiteUsage {
                suite: "checkout".to_string(),
                resources: vec![
                    used(ResourceKind::Secret, "Key", &[Operation::ReadSecret]),
                    // Referred to, as by its name, and not read.
                    used(ResourceKind::Secret, "Named", &[]),
                    used(ResourceKind::Config, "flags", &[Operation::ReadConfig]),
                    used(ResourceKind::Config, "named", &[]),
                    used(ResourceKind::PubSubTopic, "placed", &[Operation::Publish]),
                ],
                services: Vec::new(),
            },
            SuiteUsage {
                suite: "other".to_string(),
                resources: vec![used(
                    ResourceKind::Secret,
                    "Theirs",
                    &[Operation::ReadSecret],
                )],
                services: Vec::new(),
            },
        ];
        assert_eq!(
            suite_reads(&usage, "checkout"),
            (vec!["Key".to_string()], vec!["flags".to_string()])
        );
        assert_eq!(suite_reads(&usage, "none"), (Vec::new(), Vec::new()));
    }

    #[test]
    fn a_directory_is_in_the_innermost_suite_around_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = encore_lib::paths::canonicalize(dir.path()).unwrap();
        for sub in ["tests/browser/pages", "orders"] {
            std::fs::create_dir_all(root.join(sub)).unwrap();
        }
        let suites = [
            suite("all", &root.join("tests")),
            suite("browser", &root.join("tests/browser")),
        ];
        let at = |dir: &str| suite_at(&suites, &root, Path::new(dir)).map(|s| s.name.as_str());
        assert_eq!(at("tests"), Some("all"));
        assert_eq!(at("tests/browser"), Some("browser"));
        assert_eq!(at("tests/browser/pages"), Some("browser"));
        // A service's directory, and the app root, are in none.
        assert_eq!(at("orders"), None);
        assert_eq!(at(""), None);
        // As a test process gives its directory: absolute.
        let absolute = root.join("tests/browser");
        assert_eq!(
            suite_at(&suites, &root, &absolute).map(|s| s.name.as_str()),
            Some("browser")
        );
    }

    #[test]
    fn services_start_without_what_is_the_test_process_s_own() {
        let environ: Vec<String> = [
            "PATH=/usr/bin",
            "HOME=/home/dev",
            "NODE_ENV=test",
            "ENCORE_TEST=shop#default",
            "ENCORE_TEST_REPORT_DIR=/tmp/r",
            "ENCORE_RUNTIME_LIB=/x/encore-runtime.node",
            "VITEST=true",
            "VITEST_WORKER_ID=1",
            "JEST_WORKER_ID=2",
            "PYTEST_CURRENT_TEST=test_a",
            "GOWORK=/cache/go.work",
            "STRIPE_KEY=sk_test",
            "malformed",
        ]
        .map(String::from)
        .to_vec();
        assert_eq!(
            service_environ(&environ),
            ["PATH=/usr/bin", "HOME=/home/dev", "STRIPE_KEY=sk_test"]
        );
        // A NODE_ENV that is the developer's own is kept.
        assert_eq!(
            service_environ(&["NODE_ENV=development".to_string()]),
            ["NODE_ENV=development"]
        );
        assert!(service_environ(&[]).is_empty());
    }
    /// A test is told of the calls that lost their context in its own
    /// checkout, not of those another checkout of the namespace made while
    /// it ran: their tests record in the same store.
    #[tokio::test]
    async fn a_test_is_told_of_its_own_checkout_s_lost_calls_only() {
        use encore_telemetry::otlp::common::v1::{AnyValue, KeyValue, any_value};
        use encore_telemetry::otlp::items::{Item, Origin, SpanItem};
        use encore_telemetry::semconv::attr;
        use encore_telemetry::semconv::value::encore_propagation as verdict;

        let store = crate::daemon::trace::TraceStore::in_memory().await.unwrap();
        let origin = Arc::new(Origin::new(None, String::new(), None, String::new()));
        let began = std::time::SystemTime::now();
        let now = began
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64;
        let lost = |id: u8, path: &str| {
            let string = |value: &str| {
                Some(AnyValue {
                    value: Some(any_value::Value::StringValue(value.into())),
                })
            };
            let span = encore_telemetry::otlp::trace::v1::Span {
                trace_id: vec![id; 16],
                span_id: vec![id; 8],
                name: path.into(),
                start_time_unix_nano: now + 1,
                end_time_unix_nano: now + 2,
                attributes: vec![KeyValue {
                    key: attr::ENCORE_PROPAGATION.into(),
                    value: string(verdict::UNTRACED),
                }],
                ..Default::default()
            };
            Item::Span(SpanItem::new(origin.clone(), span).unwrap())
        };
        store.insert_for("default", &[lost(1, "/mine")]).unwrap();
        store.insert_for("feature", &[lost(2, "/theirs")]).unwrap();

        let names = |checkout: &str| -> Vec<String> {
            strays(&store, checkout, began, &[])
                .unwrap()
                .resource_spans
                .iter()
                .flat_map(|resource| &resource.scope_spans)
                .flat_map(|scope| &scope.spans)
                .map(|span| span.name.clone())
                .collect()
        };
        assert_eq!(names("default"), ["/mine"]);
        assert_eq!(names("feature"), ["/theirs"]);
    }

    /// What waits on a subscription is a test's to wait for when it was
    /// published for the test: not when for another test, or for none.
    #[tokio::test]
    async fn a_test_waits_for_its_own_messages_only() {
        use crate::daemon::infra::pubsub::{
            DeclaredSubscription, DeclaredTopic, describe, seal_envelope,
        };
        use encore_infra_emu::nsq;

        let nsqd = Nsqd::open(nsq::Options {
            describe: Some(Arc::new(describe)),
            ..Default::default()
        })
        .unwrap();
        nsqd.create_channel("orders", "charge");
        let topic = DeclaredTopic {
            name: "orders".into(),
            nsq: "orders".into(),
            doc: String::new(),
            ordered: false,
            subscriptions: vec![DeclaredSubscription {
                name: "charge".into(),
                nsq: "charge".into(),
                service: "billing".into(),
                config: Default::default(),
            }],
            remapped: None,
        };
        let attribute = format!(
            "{}{}",
            encore_reqauth::reqctx::ATTRIBUTE_PREFIX,
            encore_telemetry::propagation::TEST_FIELD
        );
        let field = |id: &str| encore_reqauth::reqctx::encode(format!("{id:?}").as_bytes());
        assert_eq!(test_of(&field("aaaa")).as_deref(), Some("aaaa"));
        assert_eq!(test_of(""), None);
        assert_eq!(test_of("not a field"), None);

        // Two for one test, one for another, one for none.
        for test in [Some("aaaa"), Some("aaaa"), Some("bbbb"), None] {
            let attrs = test
                .map(|id| (attribute.clone(), field(id)))
                .into_iter()
                .collect();
            let (_, body) = seal_envelope(&topic, serde_json::json!({}), &attrs, None).unwrap();
            nsqd.publish("orders", body.into()).await.unwrap();
        }
        let channel = nsqd.channels().await.remove(0);
        assert_eq!(channel.waiting, 4);

        let mut seen = Seen::new();
        let counts = under_way_on(&nsqd, &channel, "aaaa", &mut seen).await;
        assert_eq!(counts, (2, 0, 0));
        // Each message was read once, and is known from then on.
        assert_eq!(seen.len(), 4);
        let counts = under_way_on(&nsqd, &channel, "bbbb", &mut seen).await;
        assert_eq!(counts, (1, 0, 0));
        // A test nothing was published for waits for nothing: not for what
        // says no test.
        let counts = under_way_on(&nsqd, &channel, "cccc", &mut seen).await;
        assert_eq!(counts, (0, 0, 0));
        // With no test to tell by, as in a suite that shares the session's
        // data, everything is waited for.
        let counts = under_way_on(&nsqd, &channel, "", &mut seen).await;
        assert_eq!(counts, (4, 0, 0));
    }
}
