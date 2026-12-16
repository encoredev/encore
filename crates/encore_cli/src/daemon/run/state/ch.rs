//! The run's ClickHouse databases: the session's ClickHouse proxy, and the
//! on-demand start of the server and each database, the ClickHouse analogue
//! of the run's Postgres databases ([`Run::ensure_database`]).
//!
//! The proxy hands each request's database to the run as a
//! [`Control::EnsureClickHouse`]. A database that is up is answered at once;
//! the first request to one that isn't starts its unit off the run's task —
//! the server's unit first, which it requires, then the database's, which
//! creates it, grants the roles every claim on the server needs and migrates
//! it — and every request that comes meanwhile waits for that start
//! ([`Control::ClickHouseReady`]). A start that fails is a problem with the
//! database, a `ClickHouseMigration` one when a migration failed.

use super::*;
use crate::daemon::infra::clickhouse::proxy::{self as ch_proxy, Resolver, Upstream};
use crate::daemon::infra::clickhouse::{self, roles as ch_roles};

/// A request's reply.
pub(in crate::daemon::run) type ChReply = oneshot::Sender<Result<Upstream, DbResolveError>>;

/// What the run keeps of its ClickHouse databases.
#[derive(Default)]
pub(in crate::daemon::run) struct ChState {
    /// Where the session's ClickHouse proxy listens, once it does.
    proxy_addr: Option<SocketAddr>,
    /// Each service's user's one database, as the proxy routes a request
    /// that names none (see [`users_databases`]).
    users: Arc<std::sync::RwLock<HashMap<String, String>>>,
    /// The proxy's task, which ends with the run.
    proxy_task: Option<JoinHandle<()>>,
    /// The server, while it is up as far as the run knows.
    server: Option<Upstream>,
    /// The databases that are up.
    up: BTreeSet<String>,
    /// The starts in flight, by database (`None`: the server alone), with
    /// the requests waiting for each.
    starting: HashMap<Option<String>, Vec<ChReply>>,
    /// When each start in flight began.
    started_at: HashMap<String, std::time::Instant>,
    /// The databases whose last start failed recently, with when and why.
    failed: HashMap<String, (std::time::Instant, DbResolveError)>,
    /// The databases whose last start failed, with how many in a row have.
    failures: HashMap<String, u32>,
    /// How each database was last reported.
    shown: HashMap<String, RunDatabaseState>,
    /// The migrations each database that is up has not applied.
    pending: HashMap<String, Vec<RunMigration>>,
    /// Numbers the reads of pending migrations.
    check_seq: u64,
    /// The latest read started of each database's pending migrations.
    checking: HashMap<String, u64>,
}

/// The id of the problem a ClickHouse database that failed to start is
/// reported under.
fn problem_id(name: &str) -> String {
    format!("clickhouse/{name}")
}

/// The proxy's [`Resolver`]: each request's database, ensured by the run.
struct ChResolver {
    ctrl: mpsc::WeakSender<Control>,
    /// Each service's user's one database, by user, as the run last parsed
    /// the app.
    users: Arc<std::sync::RwLock<HashMap<String, String>>>,
}

#[async_trait]
impl Resolver for ChResolver {
    async fn resolve(&self, database: Option<&str>) -> Result<Upstream, DbResolveError> {
        let ctrl = self.ctrl.upgrade().ok_or(DbResolveError::Shutdown)?;
        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::EnsureClickHouse(database.map(str::to_string), tx))
            .await
            .map_err(|_| DbResolveError::Shutdown)?;
        rx.await.map_err(|_| DbResolveError::Shutdown)?
    }

    fn database_of_user(&self, user: &str) -> Option<String> {
        self.users.read().unwrap().get(user).cloned()
    }
}

/// Each service's user's one ClickHouse database: for a request that names
/// none. A service that uses several has none here.
fn users_databases(meta: &AppProto) -> HashMap<String, String> {
    ch_roles::app_access(meta)
        .services
        .into_iter()
        .filter_map(|(service, uses)| {
            let mut uses = uses.into_keys();
            let db = uses.next()?;
            uses.next()
                .is_none()
                .then(|| (ch_roles::service_user_name(&service), db))
        })
        .collect()
}

/// Whether `err` comes down to a ClickHouse database's migrations failing.
fn failed_migrating(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut cause = Some(err);
    while let Some(err) = cause {
        if let Some(setup) = err.downcast_ref::<clickhouse::setup::SetupError>() {
            return setup.is_migration();
        }
        cause = err.source();
    }
    false
}

/// Starts `unit` through the manager, off the run's task, and says where
/// the server is once it is up.
async fn start_unit(
    manager: Manager,
    outputs: SharedOutputs,
    database: Option<String>,
    unit: String,
    server: ClusterId,
    cancel: CancellationToken,
) -> Result<Upstream, DbResolveError> {
    let name = database.clone().unwrap_or_else(|| "clickhouse".to_string());
    tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(DbResolveError::Shutdown),
        res = manager.start(unit.as_str()) => {
            res.map_err(|err| DbResolveError::StartFailed {
                database: name.clone(),
                detail: err.to_string(),
                migration: failed_migrating(&err),
            })?;
        }
    }
    let out = outputs.lock().unwrap();
    let running = out
        .clickhouse
        .as_ref()
        .ok_or_else(|| DbResolveError::StartFailed {
            database: name.clone(),
            detail: "the ClickHouse server is not available".to_string(),
            migration: false,
        })?;
    Ok(Upstream {
        http_port: running.http_port,
        server,
    })
}

impl Run {
    /// The URL of the session's ClickHouse proxy, once it listens.
    pub(super) fn clickhouse_url(&self) -> Option<String> {
        self.ch.proxy_addr.map(|addr| format!("http://{addr}"))
    }

    /// The ClickHouse databases the app declares.
    fn clickhouse_databases(&self) -> Vec<String> {
        self.meta
            .as_deref()
            .map(clickhouse::database_names)
            .unwrap_or_default()
    }

    fn is_known_clickhouse(&self, name: &str) -> bool {
        self.meta
            .as_ref()
            .and_then(|m| m.data.resources.as_ref())
            .is_some_and(|r| r.clickhouse_databases.contains_key(name))
    }

    /// The services that use ClickHouse database `name`, sorted.
    fn clickhouse_services(&self, name: &str) -> Vec<String> {
        let Some(meta) = self.meta.as_ref() else {
            return Vec::new();
        };
        let mut services: Vec<String> = ch_roles::app_access(meta)
            .services
            .into_iter()
            .filter(|(_, uses)| uses.contains_key(name))
            .map(|(service, _)| service)
            .collect();
        services.sort();
        services
    }

    /// Starts the session's ClickHouse proxy, on a port of its own. It runs
    /// until the run is cancelled.
    pub(super) async fn start_clickhouse_proxy(&mut self) -> anyhow::Result<()> {
        if self.ch.proxy_addr.is_some() {
            return Ok(());
        }
        let (listener, addr) = bind_listener(
            ListenTarget::Internal("clickhouse proxy"),
            SocketAddr::from(([127, 0, 0, 1], 0)),
        )?;
        listener
            .set_nonblocking(true)
            .context("failed to adopt ClickHouse proxy listener")?;
        let listener =
            TcpListener::from_std(listener).context("failed to adopt ClickHouse proxy listener")?;
        let users = Arc::new(std::sync::RwLock::new(
            self.meta
                .as_deref()
                .map(users_databases)
                .unwrap_or_default(),
        ));
        self.ch.users = users.clone();
        let resolver: Arc<dyn Resolver> = Arc::new(ChResolver {
            ctrl: self.ctrl_self.clone(),
            users,
        });
        let cancel = self.cancel.clone();
        self.ch.proxy_task = Some(tokio::spawn(ch_proxy::serve(listener, resolver, cancel)));
        self.ch.proxy_addr = Some(addr);
        self.outputs.lock().unwrap().clickhouse_proxy = Some(format!("http://{addr}"));
        Ok(())
    }

    /// Tells the ClickHouse database units which services use which
    /// databases, as the latest parse says, by the run's claim on its
    /// server's roles; and the proxy which database each service's user
    /// uses. When that changed and the server is up, grants it now.
    pub(super) async fn publish_clickhouse_access(&mut self) {
        let Some(meta) = self.meta.as_ref() else {
            return;
        };
        *self.ch.users.write().unwrap() = users_databases(meta);
        let access = ch_roles::app_access(meta);
        if access.databases.is_empty() && self.outputs.lock().unwrap().clickhouse_access.is_none() {
            return;
        }
        let (claim, changed, server) = {
            let mut out = self.outputs.lock().unwrap();
            let (claim, changed) = match &out.clickhouse_access {
                Some(claim) => (claim.clone(), claim.set(access)),
                None => {
                    let claim =
                        crate::daemon::infra::clickhouse::claims().claim(&self.cluster_id, access);
                    (Arc::new(claim), true)
                }
            };
            out.clickhouse_access = Some(claim.clone());
            (claim, changed, out.clickhouse.clone())
        };
        let Some(server) = server.filter(|_| changed && !self.ch.up.is_empty()) else {
            return;
        };
        let grant = async {
            let grant = claim.union().await;
            clickhouse::setup::grant_services(&server, &grant.access).await
        };
        match tokio::time::timeout(std::time::Duration::from_secs(10), grant).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => self.out.error(format!("clickhouse: {err}")).await,
            Err(_) => {
                self.out
                    .error("clickhouse: granting the services' roles timed out")
                    .await
            }
        }
    }

    /// Handles a request's need for ClickHouse database `database` (`None`:
    /// the server alone): see the module docs.
    pub(super) async fn ensure_clickhouse(&mut self, database: Option<String>, reply: ChReply) {
        // An app that declares no ClickHouse database has no server to
        // start: the request is refused, as for a database it doesn't have,
        // and isn't the run's problem.
        if !self
            .units
            .contains_key(&UnitName::from(resources::CLICKHOUSE_UNIT))
        {
            let name = database.unwrap_or_else(|| "default".to_string());
            let _ = reply.send(Err(DbResolveError::UnknownDatabase(name)));
            return;
        }
        // A database that isn't the app's is the server's to answer for.
        let database = database
            .map(|db| clickhouse::encore_name_of(&db).to_string())
            .filter(|db| self.is_known_clickhouse(db));
        match &database {
            None => {
                if let Some(server) = &self.ch.server {
                    let _ = reply.send(Ok(server.clone()));
                    return;
                }
            }
            Some(name) => {
                if self.ch.up.contains(name)
                    && let Some(server) = &self.ch.server
                {
                    let _ = reply.send(Ok(server.clone()));
                    return;
                }
                match self.ch.failed.get(name) {
                    Some((at, err)) if at.elapsed() < FAILED_START_HOLD => {
                        let _ = reply.send(Err(err.clone()));
                        return;
                    }
                    Some(_) => {
                        self.ch.failed.remove(name);
                    }
                    None => {}
                }
            }
        }

        let waiters = self.ch.starting.entry(database.clone()).or_default();
        let first = waiters.is_empty();
        waiters.push(reply);
        if !first {
            return;
        }
        if let Some(name) = &database {
            self.ch
                .started_at
                .insert(name.clone(), std::time::Instant::now());
            self.show_clickhouse(RunDatabaseState {
                name: name.clone(),
                state: RunUnitState::Starting as i32,
                services: self.clickhouse_services(name),
                ..Default::default()
            })
            .await;
        }
        if let Err(err) = self.ensure_infra_installed().await {
            let detail = err.to_string();
            let name = database.clone().unwrap_or_else(|| "clickhouse".to_string());
            self.clickhouse_ready(
                database,
                Err(DbResolveError::StartFailed {
                    database: name,
                    detail,
                    migration: false,
                }),
            )
            .await;
            return;
        }
        if let Some(name) = &database {
            self.rebuild_clickhouse_unit(name).await;
        }
        let unit = match &database {
            Some(name) => resources::clickhouse_unit_name(name),
            None => resources::CLICKHOUSE_UNIT.to_string(),
        };
        let manager = self.manager.clone();
        let outputs = self.outputs.clone();
        let cancel = self.cancel.clone();
        let ctrl = self.ctrl_self.clone();
        let server = self.cluster_id.clone();
        tokio::spawn(async move {
            let result = start_unit(manager, outputs, database.clone(), unit, server, cancel).await;
            if let Some(ctrl) = ctrl.upgrade() {
                let _ = ctrl.send(Control::ClickHouseReady(database, result)).await;
            }
        });
    }

    /// Builds database `name`'s unit again when its migrations moved, as
    /// [`rebuild_database_unit`](Self::rebuild_database_unit) does Postgres's.
    async fn rebuild_clickhouse_unit(&mut self, name: &str) {
        let Some(meta) = &self.meta else {
            return;
        };
        let unit = UnitName::from(resources::clickhouse_unit_name(name).as_str());
        if !self.units.contains_key(&unit) {
            return;
        }
        let migrations = clickhouse::setup::migrations_for(meta, name);
        let rebuilt = resources::build_clickhouse_database_unit(
            name,
            migrations,
            self.data.fresh_databases,
            self.outputs.clone(),
        );
        self.units.insert(unit, rebuilt);
        if let Err(err) = self.manager.reload_config(self.units.clone()).await {
            self.out
                .error(format!(
                    "clickhouse database {name}: reinstall its unit: {err}"
                ))
                .await;
        }
    }

    /// Records how a start went, and answers every request waiting for it.
    pub(super) async fn clickhouse_ready(
        &mut self,
        database: Option<String>,
        result: Result<Upstream, DbResolveError>,
    ) {
        let waiters = self.ch.starting.remove(&database).unwrap_or_default();
        if let Ok(server) = &result {
            self.ch.server = Some(server.clone());
        }
        let Some(name) = database else {
            if let Err(err) = &result {
                self.out.error(err).await;
            }
            for waiter in waiters {
                let _ = waiter.send(result.clone());
            }
            return;
        };
        let duration_ms = self
            .ch
            .started_at
            .remove(&name)
            .map(|began| began.elapsed().as_millis() as u64)
            .unwrap_or_default();
        if !self.is_known_clickhouse(&name) {
            for waiter in waiters {
                let _ = waiter.send(Err(DbResolveError::UnknownDatabase(name.clone())));
            }
            return;
        }
        let (state, detail) = match &result {
            Ok(_) => (RunUnitState::Active, "migrated".to_string()),
            Err(err) => (RunUnitState::Failed, err.to_string()),
        };
        self.show_clickhouse(RunDatabaseState {
            name: name.clone(),
            state: state as i32,
            services: self.clickhouse_services(&name),
            detail,
            duration_ms,
            ..Default::default()
        })
        .await;
        match &result {
            Ok(_) => {
                self.ch.up.insert(name.clone());
                self.ch.failed.remove(&name);
                self.check_clickhouse_migrations(vec![name.clone()]);
                self.out
                    .status(format!("clickhouse database {name} ready"))
                    .await;
                if self.ch.failures.remove(&name).is_some() {
                    self.out.problem_resolved(&problem_id(&name)).await;
                }
            }
            Err(err) => {
                self.out.error(err).await;
                if !matches!(err, DbResolveError::Shutdown) {
                    self.ch
                        .failed
                        .insert(name.clone(), (std::time::Instant::now(), err.clone()));
                }
                if let DbResolveError::StartFailed { migration, .. } = err {
                    let attempts = self.ch.failures.entry(name.clone()).or_default();
                    *attempts += 1;
                    let (kind, summary) = match migration {
                        true => (RunProblemKind::ClickhouseMigration, "migrations failed"),
                        false => (RunProblemKind::Startup, "failed to start"),
                    };
                    self.out
                        .problem(RunProblem {
                            id: problem_id(&name),
                            kind: kind as i32,
                            summary: summary.to_string(),
                            detail: err.to_string(),
                            attempts: *attempts,
                            resource: Some(resource_ref(
                                RunResourceKind::ClickhouseDatabase,
                                &name,
                            )),
                            ..Default::default()
                        })
                        .await;
                }
            }
        }
        for waiter in waiters {
            let _ = waiter.send(result.clone());
        }
    }

    /// Applies database `name`'s pending migrations: its unit is started
    /// again, which applies them.
    pub(super) async fn migrate_clickhouse(&mut self, name: String, reply: ChReply) {
        self.catch_up().await;
        if !self.is_known_clickhouse(&name) {
            let _ = reply.send(Err(DbResolveError::UnknownDatabase(name)));
            return;
        }
        if !self.ch.starting.contains_key(&Some(name.clone())) && self.ch.up.remove(&name) {
            let _ = self
                .manager
                .begin_stop(resources::clickhouse_unit_name(&name).as_str())
                .await;
        }
        self.ch.failed.remove(&name);
        self.ensure_clickhouse(Some(name), reply).await;
    }

    /// Reports ClickHouse database `state`, with its pending migrations when
    /// it is up.
    async fn show_clickhouse(&mut self, mut state: RunDatabaseState) {
        if state.state == RunUnitState::Active as i32 {
            state.pending_migrations = self
                .ch
                .pending
                .get(&state.name)
                .cloned()
                .unwrap_or_default();
        } else {
            self.ch.pending.remove(&state.name);
        }
        self.ch.shown.insert(state.name.clone(), state.clone());
        self.out.clickhouse_database_state(state).await;
    }

    /// Reports every ClickHouse database that isn't up or on its way, as
    /// cold.
    pub(super) async fn announce_cold_clickhouse(&mut self) {
        for name in self.clickhouse_databases() {
            if self.ch.up.contains(&name) || self.ch.starting.contains_key(&Some(name.clone())) {
                continue;
            }
            let services = self.clickhouse_services(&name);
            self.show_clickhouse(RunDatabaseState {
                name,
                state: RunUnitState::Inactive as i32,
                services,
                ..Default::default()
            })
            .await;
        }
    }

    /// Takes in a new parse: forgets the databases it took out of the app,
    /// shows the ones it added as cold, and grants what it says.
    pub(super) async fn clickhouse_reloaded(&mut self, before: BTreeSet<String>) {
        let now: BTreeSet<String> = self.clickhouse_databases().into_iter().collect();
        for name in before.difference(&now) {
            if self.ch.up.remove(name) {
                let _ = self
                    .manager
                    .begin_stop(resources::clickhouse_unit_name(name).as_str())
                    .await;
            }
            self.ch.failed.remove(name);
            self.ch.pending.remove(name);
            self.ch.shown.remove(name);
            self.ch.checking.remove(name);
            if self.ch.failures.remove(name).is_some() {
                self.out.problem_resolved(&problem_id(name)).await;
            }
            self.out
                .clickhouse_database_state(RunDatabaseState {
                    name: name.clone(),
                    state: RunUnitState::Inactive as i32,
                    removed: true,
                    ..Default::default()
                })
                .await;
        }
        // The change may be what makes a database start.
        self.ch.failed.clear();
        self.publish_clickhouse_access().await;
        if self.serving {
            for name in now.difference(&before) {
                if !self.ch.shown.contains_key(name) {
                    let services = self.clickhouse_services(name);
                    self.show_clickhouse(RunDatabaseState {
                        name: name.clone(),
                        state: RunUnitState::Inactive as i32,
                        services,
                        ..Default::default()
                    })
                    .await;
                }
            }
        }
        let up: Vec<String> = self.ch.up.iter().cloned().collect();
        self.check_clickhouse_migrations(up);
    }

    /// The server was stopped (idle, or gone): what the run knows of it no
    /// longer holds, and the next request starts it again.
    pub(super) async fn clickhouse_stopped(&mut self) {
        if self.ch.server.is_none() && self.ch.up.is_empty() {
            return;
        }
        self.ch.server = None;
        let names: Vec<String> = std::mem::take(&mut self.ch.up).into_iter().collect();
        for name in &names {
            let _ = self
                .manager
                .begin_stop(resources::clickhouse_unit_name(name).as_str())
                .await;
        }
        let _ = self.manager.begin_stop(resources::CLICKHOUSE_UNIT).await;
        {
            let mut out = self.outputs.lock().unwrap();
            out.clickhouse = None;
            out.clickhouse_databases.clear();
        }
        for name in names {
            let services = self.clickhouse_services(&name);
            self.show_clickhouse(RunDatabaseState {
                name,
                state: RunUnitState::Inactive as i32,
                services,
                ..Default::default()
            })
            .await;
        }
        self.out.status("stopped clickhouse: idle").await;
    }

    /// Reads again, off the run's task, which migrations each of `names`
    /// that is up has pending.
    pub(super) fn check_clickhouse_migrations(&mut self, names: Vec<String>) {
        let Some(meta) = &self.meta else {
            return;
        };
        let Some(server) = self.outputs.lock().unwrap().clickhouse.clone() else {
            return;
        };
        let checks: Vec<(
            String,
            Option<crate::daemon::infra::postgres::setup::Migrations>,
        )> = names
            .into_iter()
            .filter(|name| self.ch.up.contains(name))
            .map(|name| {
                let migrations = clickhouse::setup::migrations_for(meta, &name);
                (name, migrations)
            })
            .collect();
        if checks.is_empty() {
            return;
        }
        self.ch.check_seq += 1;
        let check = self.ch.check_seq;
        for (name, _) in &checks {
            self.ch.checking.insert(name.clone(), check);
        }
        let ctrl = self.ctrl_self.clone();
        tokio::spawn(async move {
            let mut read = Vec::new();
            for (name, migrations) in checks {
                let db = clickhouse::setup::Database {
                    server: &server,
                    encore_name: &name,
                    cloud_name: &name,
                    migrations: migrations.as_ref(),
                };
                let Ok((version, dirty)) = clickhouse::setup::schema_version(&db).await else {
                    continue;
                };
                let declared: Vec<RunMigration> = migrations
                    .iter()
                    .flat_map(|m| m.files.iter())
                    .filter(|f| f.is_up)
                    .map(|f| RunMigration {
                        number: f.number,
                        filename: f
                            .path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                        description: f.description.clone(),
                    })
                    .collect();
                read.push((
                    name,
                    super::super::migrations::pending(&declared, version, dirty),
                ));
            }
            if let Some(ctrl) = ctrl.upgrade() {
                let _ = ctrl
                    .send(Control::ClickHouseMigrationsChecked(check, read))
                    .await;
            }
        });
    }

    /// Takes in which migrations databases have pending, as read by `check`.
    pub(super) async fn clickhouse_migrations_checked(
        &mut self,
        check: u64,
        checked: Vec<(String, Vec<RunMigration>)>,
    ) {
        for (name, pending) in checked {
            if !self.ch.up.contains(&name)
                || self.ch.checking.get(&name).is_some_and(|&l| l > check)
            {
                continue;
            }
            let known = self
                .ch
                .pending
                .get(&name)
                .map(Vec::as_slice)
                .unwrap_or_default();
            if known == pending.as_slice() {
                continue;
            }
            if pending.is_empty() {
                self.ch.pending.remove(&name);
            } else {
                self.ch.pending.insert(name.clone(), pending);
            }
            if let Some(shown) = self.ch.shown.get(&name).cloned() {
                self.show_clickhouse(shown).await;
            }
        }
    }

    /// Re-reads the pending migrations of every ClickHouse database that is
    /// up: something outside the run moved them.
    pub(super) fn clickhouse_migrations_moved(&mut self) {
        let up: Vec<String> = self.ch.up.iter().cloned().collect();
        self.check_clickhouse_migrations(up);
    }

    /// Answers the ClickHouse requests waiting when the run can't serve.
    pub(super) fn clickhouse_unserved(database: Option<String>, why: String, reply: ChReply) {
        let _ = reply.send(Err(DbResolveError::StartFailed {
            database: database.unwrap_or_else(|| "clickhouse".to_string()),
            detail: why,
            migration: false,
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::infra::clickhouse::roles::tests::meta;
    use encore_lib::metapb::click_house_database_usage::Operation;

    /// A session on a real ClickHouse binary: a service's first request
    /// through the session's proxy starts the server and the database, as
    /// the service's own user, whose roles say what it may do. Skipped
    /// without `ENCORE_CLICKHOUSE_BIN`.
    #[tokio::test]
    async fn a_request_through_the_proxy_starts_the_database_as_the_service_s_user() {
        use crate::daemon::infra::clickhouse::native::NativeDriver;
        use crate::daemon::infra::clickhouse::{BIN_ENV, LOCAL_USER_PASSWORD, Roots};
        use encore_clickhouse::{Client, ClientConfig, Credentials, Request};

        let Some(bin) = std::env::var_os(BIN_ENV).filter(|b| !b.is_empty()) else {
            eprintln!("skipped: set {BIN_ENV} to a ClickHouse binary to run it");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let driver = Arc::new(NativeDriver::with(
            bin.into(),
            Roots {
                run: dir.path().join("run"),
                ephemeral: dir.path().join("cache"),
            },
        ));
        let infra = InfraManager::with_provisioner(
            Arc::new(crate::daemon::infra::postgres::ExternalDriver::new(
                "127.0.0.1:5432",
            )),
            Arc::new(crate::daemon::infra::postgres::setup::NoopProvisioner),
        )
        .with_clickhouse(driver);
        let meta = meta(
            &["events"],
            &[
                ("api", "events", &[Operation::ReadAccess]),
                ("ingest", "events", &[Operation::WriteAccess]),
            ],
        );
        let (mut out, ctrl) = spawn_with_meta(infra, Arc::new(ManagerReadier), meta);

        let (tx, rx) = oneshot::channel();
        ctrl.send(Control::Outputs(tx)).await.unwrap();
        let outputs = rx.await.unwrap();
        let url = outputs
            .lock()
            .unwrap()
            .clickhouse_proxy
            .clone()
            .expect("the proxy listens");
        let as_user = |user: &str| {
            Client::new(ClientConfig {
                url: url.clone(),
                tls: Default::default(),
                max_connections: 0,
                credentials: Some(Credentials {
                    user: user.to_string(),
                    password: LOCAL_USER_PASSWORD.to_string(),
                }),
            })
            .unwrap()
        };

        // The writer's first request starts it all, and may make a table:
        // no, only an admin may.
        let ingest = as_user("svc_ingest");
        let refused = ingest
            .exec(
                Request::new("CREATE TABLE t (id UInt64) ENGINE = MergeTree ORDER BY id")
                    .database("events"),
            )
            .await
            .expect_err("a writer can't make tables");
        assert_eq!(refused.code(), Some(497), "{refused}");
        assert!(
            outputs
                .lock()
                .unwrap()
                .clickhouse_databases
                .contains("events")
        );
        let server = outputs.lock().unwrap().clickhouse.clone().unwrap();
        server
            .client()
            .exec(
                Request::new("CREATE TABLE t (id UInt64) ENGINE = MergeTree ORDER BY id")
                    .database("events"),
            )
            .await
            .unwrap();
        ingest
            .exec(Request::new("INSERT INTO t VALUES (1)").database("events"))
            .await
            .expect("a writer writes");
        let api = as_user("svc_api");
        let rows = api
            .query(Request::new("SELECT count() FROM t").database("events"))
            .await
            .expect("a reader reads")
            .collect()
            .await
            .unwrap();
        assert_eq!(rows[0][0].display_text(), "1");
        let refused = api
            .exec(Request::new("INSERT INTO t VALUES (2)").database("events"))
            .await
            .expect_err("a reader can't write");
        assert_eq!(refused.code(), Some(497), "{refused}");

        // The session said the database came up.
        let mut seen = false;
        while let Ok(Some(Ok(msg))) =
            tokio::time::timeout(std::time::Duration::from_millis(200), out.recv()).await
        {
            if let Some(run_message::Msg::ClickhouseDatabaseState(db)) = msg.msg {
                seen |= db.name == "events" && db.state == RunUnitState::Active as i32;
            }
        }
        assert!(seen, "the database's start was reported");

        let (tx, rx) = oneshot::channel();
        let _ = ctrl.send(Control::Stop(tx)).await;
        let _ = rx.await;
        let id = super::super::namespace::cluster_id_for(&PathBuf::new());
        crate::daemon::infra::clickhouse::servers::ClickHouseServers::global()
            .stop_now(&id)
            .await
            .unwrap();
    }

    /// An app with no ClickHouse database has no server to start: a request
    /// to the session's proxy is refused as for an unknown database, and the
    /// run reports nothing failing.
    #[tokio::test]
    async fn a_request_to_an_app_without_clickhouse_is_refused_quietly() {
        let infra = InfraManager::new(Arc::new(
            crate::daemon::infra::postgres::ExternalDriver::new("127.0.0.1:5432"),
        ));
        let (mut out, ctrl) = spawn_with_meta(infra, Arc::new(ManagerReadier), meta(&[], &[]));

        for database in [None, Some("default".to_string())] {
            let (tx, rx) = oneshot::channel();
            ctrl.send(Control::EnsureClickHouse(database.clone(), tx))
                .await
                .unwrap();
            match rx.await.unwrap() {
                Err(DbResolveError::UnknownDatabase(name)) => assert_eq!(name, "default"),
                other => panic!("{database:?}: want an unknown database, got {other:?}"),
            }
        }

        while let Ok(Some(Ok(msg))) =
            tokio::time::timeout(std::time::Duration::from_millis(200), out.recv()).await
        {
            match msg.msg {
                Some(run_message::Msg::Output(o)) => {
                    let text = String::from_utf8_lossy(&o.stderr);
                    assert!(!text.contains("clickhouse"), "reported: {text}");
                }
                Some(run_message::Msg::Problem(p)) => panic!("a problem: {p:?}"),
                _ => {}
            }
        }

        let (tx, rx) = oneshot::channel();
        let _ = ctrl.send(Control::Stop(tx)).await;
        let _ = rx.await;
    }

    #[test]
    fn a_service_s_user_is_routed_to_its_one_database() {
        let meta = meta(
            &["events", "metrics"],
            &[
                ("api", "events", &[Operation::ReadAccess]),
                ("ingest", "events", &[Operation::WriteAccess]),
                ("ingest", "metrics", &[Operation::WriteAccess]),
            ],
        );
        let users = users_databases(&meta);
        assert_eq!(users.get("svc_api").map(String::as_str), Some("events"));
        // Two databases: a request must name one.
        assert_eq!(users.get("svc_ingest"), None);
    }
}
