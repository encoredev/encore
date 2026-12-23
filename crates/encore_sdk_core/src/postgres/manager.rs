use anyhow::Context;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use tokio_postgres::proxy;

use dashmap::DashMap;
use tokio_postgres::proxy::{AcceptConn, AuthMethod, ClientBouncer, RejectConn};

use crate::encore::runtime::v1 as pb;
use crate::names::EncoreName;
use crate::postgres::client::{Capabilities, Route};
use crate::postgres::proxy_socket::{ProxyAddr, ProxyListener};
use crate::postgres::{Access, Instruments, Pool};
use crate::resolver::{ResourceKind, ResourceResolver};
use crate::resource_lifecycle::Lifecycle;
use crate::secrets;
use crate::telemetry;

/// The set of databases the local proxy can route to. In test mode instances are
/// inserted lazily (one entry per `(logical name, instance)` under a routing
/// name), so this is interior-mutable and shared with the [`Bouncer`].
type DatabaseMap = Arc<DashMap<EncoreName, Arc<DatabaseImpl>>>;

pub struct Manager {
    lifecycle: Lifecycle,
    databases: DatabaseMap,
    proxy_addr: ProxyAddr,
    listener: Mutex<Option<ProxyListener>>,
    runtime: tokio::runtime::Handle,
    instruments: Instruments,
    /// Set in `encore test` test mode: resolves database instances on demand.
    resolver: Option<Arc<dyn ResourceResolver>>,
    /// The unique instance id used for name-only (`database(name)`) access in
    /// test mode, so this process gets its own isolated database. `None` outside
    /// test mode, where name-only access uses the statically-configured database.
    implicit_instance: Option<String>,
    /// Whether instances are isolated: `encore test` test mode, where every
    /// instance id names a database of its own.
    isolates_instances: bool,
    /// Whether pools retry a failed connect. See [`ManagerConfig::retry_connects`].
    retry_connects: bool,
    /// See [`ManagerConfig::hosted_service`].
    hosted_service: Option<Arc<str>>,
    /// See [`ManagerConfig::application_name`].
    application_name: Option<Arc<str>>,
    /// The databases the resolver failed to provision whose failure is logged:
    /// each is logged once.
    reported_unavailable: Mutex<HashSet<EncoreName>>,
}

pub struct ManagerConfig<'a> {
    pub clusters: Vec<pb::SqlCluster>,
    pub creds: &'a pb::infrastructure::Credentials,
    pub secrets: &'a secrets::Manager,
    pub telemetry: telemetry::Pipeline,
    /// What query durations are recorded through, when metrics are exported.
    pub meters: Option<telemetry::MeterProvider>,
    pub runtime: tokio::runtime::Handle,
    /// Set in test mode to resolve database instances lazily; `None` otherwise.
    pub resolver: Option<Arc<dyn ResourceResolver>>,
    /// How the manager picks its implicit instance id when a resolver is set.
    pub instance_strategy: crate::resolver::InstanceStrategy,
    /// Whether pools retry a failed connect until their timeout. Not when
    /// running locally: there the database is reached through the daemon,
    /// which holds a connection while the database starts and refuses it only
    /// once the start has failed, so trying again just starts it again.
    pub retry_connects: bool,
    /// The one service this process hosts, for attribution: the sessions on
    /// each pool act as the SQL role the pool's runtime config names for it
    /// (`service_roles`). Their connections start with it set, and go back
    /// to it when reset. `None` (exec mode, or several services): sessions
    /// act as the role they log in as.
    pub hosted_service: Option<String>,
    /// The `application_name` every database connection reports, for
    /// attribution where the role doesn't show (`pg_stat_activity`, server
    /// logs): `"encore"` if unset.
    pub application_name: Option<String>,
    /// Set in a service of a test session: where the instances of a test's
    /// own data are asked for (see [`crate::test_data`]). What the service
    /// does for a test then runs on the test's instance of each database.
    pub test_data: Option<Arc<dyn ResourceResolver>>,
}

impl ManagerConfig<'_> {
    pub fn build(self) -> anyhow::Result<Manager> {
        // Start listening so we can tell where when we generate configuration.
        let (listener, proxy_addr) = ProxyListener::bind()?;

        let lifecycle = Lifecycle::new();
        let instruments = Instruments::new(&self.telemetry, self.meters.as_ref());
        let hosted_service: Option<Arc<str>> = self
            .hosted_service
            .filter(|service| !service.is_empty())
            .map(Into::into);
        let application_name: Option<Arc<str>> = self
            .application_name
            .filter(|name| !name.is_empty())
            .map(Into::into);
        let test_pools = self.test_data.map(|resolver| {
            Arc::new(TestPools {
                resolver,
                lifecycle: lifecycle.clone(),
                proxy_addr: proxy_addr.clone(),
                instruments: instruments.clone(),
                retry_connects: self.retry_connects,
                hosted_service: hosted_service.clone(),
                application_name: application_name.clone(),
                pools: Default::default(),
            })
        });
        let databases = databases_from_cfg(
            &DatabaseRuntime {
                lifecycle: &lifecycle,
                proxy_addr: proxy_addr.clone(),
                instruments: &instruments,
                retry_connects: self.retry_connects,
                hosted_service: hosted_service.clone(),
                application_name: application_name.clone(),
                test_pools: test_pools.as_ref(),
            },
            self.clusters,
            self.creds,
            self.secrets,
        )
        .context("failed to parse SQL clusters")?;
        let databases: DatabaseMap = Arc::new(databases.into_iter().collect());

        let implicit_instance = self
            .resolver
            .as_ref()
            .map(|_| self.instance_strategy.implicit_instance());
        let isolates_instances = self.resolver.is_some()
            && self.instance_strategy == crate::resolver::InstanceStrategy::UniquePerManager;
        Ok(Manager {
            lifecycle,
            isolates_instances,
            databases,
            proxy_addr,
            runtime: self.runtime,
            listener: Mutex::new(Some(listener)),
            instruments,
            resolver: self.resolver,
            implicit_instance,
            retry_connects: self.retry_connects,
            hosted_service,
            application_name,
            reported_unavailable: Mutex::new(HashSet::new()),
        })
    }
}

impl Manager {
    /// Whether each instance id names an isolated database of its own, as in
    /// `encore test` test mode. An SDK uses this to give every test its own
    /// instance (see [`Self::try_database_instance`]) rather than the
    /// process-wide one name-only access resolves to.
    pub fn isolates_instances(&self) -> bool {
        self.isolates_instances
    }

    /// Returns the database for name-only access. In test mode this is this
    /// process's own unique instance; otherwise it is the configured database.
    /// One that isn't available fails each use with why: a failure to
    /// provision it, which is also logged, once.
    pub fn database(&self, name: &EncoreName) -> Arc<dyn Database> {
        let instance = self.implicit_instance.as_deref().unwrap_or("");
        match self.try_database_instance(name, instance) {
            Ok(db) => db,
            Err(err) => {
                let reason = format!("{err:#}");
                // Without a resolver, a database not configured for this
                // process is one it doesn't use, not a failure.
                if self.resolver.is_some()
                    && !self.lifecycle.is_closed()
                    && self
                        .reported_unavailable
                        .lock()
                        .unwrap()
                        .insert(name.clone())
                {
                    tracing::error!("{reason}");
                }
                Arc::new(NoopDatabase {
                    name: name.clone(),
                    proxy_addr: self.proxy_addr.clone(),
                    reason,
                })
            }
        }
    }

    /// Returns the given instance of the named database, resolving (provisioning)
    /// it via the test-mode resolver on a cache miss. Errors when there is no
    /// matching cached database and no resolver (or resolution fails).
    pub fn try_database_instance(
        &self,
        name: &EncoreName,
        instance_id: &str,
    ) -> anyhow::Result<Arc<dyn Database>> {
        self.try_database_instance_from(name, instance_id, "")
    }

    /// The resolver instances are provisioned through, in test mode: what an SDK
    /// builds and acquires fixtures with.
    pub fn resolver(&self) -> Option<&Arc<dyn ResourceResolver>> {
        self.resolver.as_ref()
    }

    /// [`Self::try_database_instance`], for an instance that — if it is
    /// provisioned by this call — starts from what the fixture `fixture` saved
    /// for the database rather than freshly migrated. An empty `fixture` is none.
    pub fn try_database_instance_from(
        &self,
        name: &EncoreName,
        instance_id: &str,
        fixture: &str,
    ) -> anyhow::Result<Arc<dyn Database>> {
        anyhow::ensure!(!self.lifecycle.is_closed(), "SQL manager is shut down");
        let routing = routing_name(name, instance_id);
        if let Some(db) = self.databases.get(&routing) {
            return Ok(db.value().clone() as Arc<dyn Database>);
        }
        let resolver = self
            .resolver
            .as_ref()
            .context("this database is not configured for use by this process")?;
        let delta = resolver
            .create_instance_from(ResourceKind::SqlDatabase, name, None, instance_id, fixture)
            .with_context(|| format!("could not provision database {name}"))?;
        let infra = delta.infra.unwrap_or_default();
        let resources = infra.resources.unwrap_or_default();
        let creds = infra.credentials.unwrap_or_default();
        // The delta's role passwords are embedded plaintext, so an empty secrets
        // manager resolves them.
        let secrets = crate::secrets::Manager::new(vec![], &[]);
        anyhow::ensure!(!self.lifecycle.is_closed(), "SQL manager is shut down");
        let db = build_one_database(
            &DatabaseRuntime {
                lifecycle: &self.lifecycle,
                proxy_addr: self.proxy_addr.clone(),
                instruments: &self.instruments,
                retry_connects: self.retry_connects,
                hosted_service: self.hosted_service.clone(),
                application_name: self.application_name.clone(),
                test_pools: None,
            },
            resources.sql_clusters,
            &creds,
            &secrets,
            routing.clone(),
        )?
        .context("test orchestration returned no SQL database for instance")?;
        anyhow::ensure!(!self.lifecycle.is_closed(), "SQL manager is shut down");
        // Two callers can both miss the lookup above and get here, as
        // provisioning an instance returns the existing one. The first to
        // arrive is the instance's database for both, so that they share its
        // pool; the other's has made no pool yet and is dropped.
        let db = self
            .databases
            .entry(routing)
            .or_insert_with(|| Arc::new(db))
            .clone();
        Ok(db as Arc<dyn Database>)
    }

    /// Releases a database instance (test mode): tells the daemon to drop it and
    /// removes it from the local proxy. A no-op without a resolver.
    pub fn release_instance(&self, name: &EncoreName, instance_id: &str) {
        let routing = routing_name(name, instance_id);
        self.databases.remove(&routing);
        if let Some(resolver) = &self.resolver {
            resolver.release_instance(ResourceKind::SqlDatabase, name, instance_id);
        }
    }

    /// Close SDK pools, their connection drivers, and the local SQL proxy's
    /// listener. Sessions the proxy has accepted stay open.
    pub async fn shutdown(&self) {
        self.listener.lock().unwrap().take();
        // The process may exit without dropping it.
        if let ProxyAddr::Unix(dir) = &self.proxy_addr {
            dir.remove();
        }
        self.lifecycle.shutdown().await;
        self.databases.clear();
    }

    pub fn start_serving(&self) -> tokio::task::JoinHandle<anyhow::Result<()>> {
        let manager = proxy::ProxyManager::new(Bouncer {
            databases: self.databases.clone(),
        });

        let listener = self.listener.lock().unwrap().take();
        let lifecycle = self.lifecycle.clone();
        // The returned observer is separate from the owned task: cancelling
        // observation never detaches the listener from manager cleanup.
        let (send, receive) = tokio::sync::oneshot::channel();
        let _entered = self.runtime.enter();
        self.lifecycle.spawn(async move {
            let result = async {
            let listener = listener.context("postgres server already started")?;
            let token = lifecycle.token();
            // A session belongs to the app's own pool: cleanup closing it
            // under the app, as the app shuts down itself, fails the pool.
            // It ends as the app closes it, or with the process.
            match listener {
                ProxyListener::Tcp(listener) => {
                    listener
                        .set_nonblocking(true)
                        .context("unable to set nonblocking")?;
                    let listener = tokio::net::TcpListener::from_std(listener)
                        .context("unable to convert listener to tokio")?;
                    let addr = listener
                        .local_addr()
                        .map(|a| a.to_string())
                        .unwrap_or("unknown".to_string());
                    tracing::debug!(addr = %addr, "encore runtime database proxy listening for incoming requests");
                    loop {
                        let (stream, _) = tokio::select! {
                            biased;
                            _ = token.cancelled() => return Ok(()),
                            accepted = listener.accept() => accepted?,
                        };
                        // Each message is forwarded as it arrives: without
                        // this, a small write waits for the client's
                        // acknowledgement of the last (Nagle's algorithm), as
                        // the backend's side does not.
                        let _ = stream.set_nodelay(true);
                        let mgr = manager.clone();
                        tokio::spawn(async move {
                            let _ = mgr.handle_conn(stream).await;
                        });
                    }
                }
                #[cfg(unix)]
                ProxyListener::Unix(listener) => {
                    listener
                        .set_nonblocking(true)
                        .context("unable to set nonblocking")?;
                    let listener = tokio::net::UnixListener::from_std(listener)
                        .context("unable to convert listener to tokio")?;
                    let addr = listener
                        .local_addr()
                        .ok()
                        .and_then(|a| a.as_pathname().map(|p| p.display().to_string()))
                        .unwrap_or("unknown".to_string());
                    tracing::debug!(addr = %addr, "encore runtime database proxy listening for incoming requests");
                    loop {
                        let (stream, _) = tokio::select! {
                            biased;
                            _ = token.cancelled() => return Ok(()),
                            accepted = listener.accept() => accepted?,
                        };
                        let mgr = manager.clone();
                        tokio::spawn(async move {
                            let _ = mgr.handle_conn(stream).await;
                        });
                    }
                }
            }
            }.await;
            let _ = send.send(result);
        });
        self.runtime
            .spawn(async move { receive.await.unwrap_or(Ok(())) })
    }
}

pub trait Database: Send + Sync {
    // The name of the database.
    fn name(&self) -> &EncoreName;

    fn pool_config(&self) -> anyhow::Result<PoolConfig>;
    fn config(&self) -> anyhow::Result<&tokio_postgres::Config>;
    fn tls(&self) -> anyhow::Result<&postgres_rustls::MakeTlsConnector>;
    /// The database's read-only pool, if its runtime config has one.
    fn read_only_pool(&self) -> Option<&ReadOnlyPoolConfig>;
    /// The shared pool and its lazy access-specific pools. Each startup
    /// role has its own client sessions on the same upstream target.
    fn pool(&self) -> anyhow::Result<Pool>;

    /// The connection string for connecting to this database through the
    /// local proxy with `access`, which the proxy connects as
    /// [`Pool::with_access`] runs a handle's statements: a read-write one to
    /// the primary as the database's role; a read one through the read-only
    /// pool's role to its server if the runtime config has a read-only pool
    /// for the access, and otherwise to the primary. A read one's session is
    /// read-only (`default_transaction_read_only` is on), so its writes fail
    /// with SQLSTATE 25006 until SQL on it changes that.
    fn proxy_conn_string(&self, access: Access) -> String;
}

/// Represents a SQL Database available to the runtime.
pub struct DatabaseImpl {
    lifecycle: Lifecycle,
    name: EncoreName,
    config: Arc<tokio_postgres::Config>,
    tls: postgres_rustls::MakeTlsConnector,
    /// `config`, its sessions read-only: what the proxy connects a read
    /// client to that the read-only pool does not serve.
    read_only_config: Arc<tokio_postgres::Config>,
    proxy_addr: ProxyAddr,
    instruments: Instruments,

    min_conns: u32,
    max_conns: u32,
    retry_connects: bool,
    /// The role sessions on the read-write pool act as, which `config` sets.
    session_role: Option<Arc<str>>,
    read_only_pool: Option<ReadOnlyPoolConfig>,
    // Logical pools on the primary. These do not add upstream targets.
    capabilities: Capabilities,
    primary_reader: Option<AccessPoolConfig>,
    admin: Option<AccessPoolConfig>,
    /// The read-only pool's config, its sessions read-only: what the proxy
    /// connects a read client to that the pool serves. Set with
    /// `read_only_pool`.
    read_only_pool_proxy_config: Option<Arc<tokio_postgres::Config>>,
    /// Where the pools of the tests' own instances of the database are, for
    /// one of a service of a test session: with its declared name.
    test_pools: Option<Route>,
    /// The database's pool, once a handle has asked for it: see
    /// [`Database::pool`].
    pool: Mutex<Option<Pool>>,
}

impl DatabaseImpl {
    /// What the proxy connects a client with `access` to, and with: see
    /// [`Database::proxy_conn_string`].
    fn proxy_backend(
        &self,
        access: Access,
    ) -> (
        postgres_rustls::MakeTlsConnector,
        Arc<tokio_postgres::Config>,
    ) {
        let read_only_pool = self
            .read_only_pool
            .as_ref()
            .zip(self.read_only_pool_proxy_config.as_ref())
            .filter(|(pool, _)| access.uses_read_only_pool(pool.on_primary));
        match (access, read_only_pool) {
            (Access::Admin, _) => (
                self.tls.clone(),
                self.admin
                    .as_ref()
                    .map_or_else(|| self.config.clone(), |cfg| Arc::new(cfg.config.clone())),
            ),
            (Access::Implicit, _) if self.capabilities.read_only(access) => {
                (self.tls.clone(), self.read_only_config.clone())
            }
            (Access::Implicit | Access::ReadWrite, _) => (self.tls.clone(), self.config.clone()),
            (_, Some((pool, config))) => (pool.tls.clone(), config.clone()),
            (_, None) => (self.tls.clone(), self.read_only_config.clone()),
        }
    }
}

/// `config`, its sessions read-only: it sets `default_transaction_read_only`
/// at startup (see [`with_startup_option`]). A client's own startup options
/// follow these, so they can change it, as SQL on the session can.
fn read_only_sessions(config: &tokio_postgres::Config) -> tokio_postgres::Config {
    with_startup_option(config, "default_transaction_read_only=on")
}

/// `config`, its sessions starting with `setting` (`name=value`) set: a
/// `-c` startup option, which reaches the server through the infra proxy
/// (PgDog applies a client's startup options to every server connection it
/// gives it) and the daemon's. A role set so is the session's from the
/// start, as if by `SET ROLE`, and the one a `RESET ROLE` on the server
/// itself goes back to; PgDog's goes back to the login role instead, so a
/// pool's reset sets it again (see [`PoolConfig::session_role`]).
pub(super) fn with_startup_option(
    config: &tokio_postgres::Config,
    setting: &str,
) -> tokio_postgres::Config {
    let option = format!("-c {}", escape_startup_option(setting));
    let mut config = config.clone();
    let options = match config.get_options() {
        Some(options) if !options.is_empty() => format!("{options} {option}"),
        _ => option,
    };
    config.options(&options);
    config
}

/// `value` as one word of the `options` startup parameter, which the server
/// splits on whitespace: a backslash escapes the next character.
fn escape_startup_option(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for c in value.chars() {
        if c == '\\' || c.is_ascii_whitespace() {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

/// A dedicated read-only target, optionally on a replica.
pub type ReadOnlyPoolConfig = AccessPoolConfig;

/// Configuration for a pool selected by a handle's access level.
#[derive(Clone)]
pub struct AccessPoolConfig {
    pub config: tokio_postgres::Config,
    pub tls: postgres_rustls::MakeTlsConnector,
    pub pool: PoolConfig,
    /// Whether it connects to the primary, the cluster having no read replica
    /// or hot standby: then handles that read from the primary use it too.
    pub on_primary: bool,
}

#[derive(Debug, Clone)]
pub struct PoolConfig {
    pub min_conns: u32,
    pub max_conns: u32,
    /// Whether a failed connect is retried until the pool's timeout.
    pub retry_connects: bool,
    /// The role the pool's sessions act as, which its connection config
    /// sets at startup: a reset sets it again. `None`: the one they log in as.
    pub session_role: Option<Arc<str>>,
}

impl Database for DatabaseImpl {
    fn name(&self) -> &EncoreName {
        &self.name
    }

    fn pool_config(&self) -> anyhow::Result<PoolConfig> {
        Ok(PoolConfig {
            min_conns: self.min_conns,
            max_conns: self.max_conns,
            retry_connects: self.retry_connects,
            session_role: self.session_role.clone(),
        })
    }

    fn config(&self) -> anyhow::Result<&tokio_postgres::Config> {
        Ok(&self.config)
    }

    fn tls(&self) -> anyhow::Result<&postgres_rustls::MakeTlsConnector> {
        Ok(&self.tls)
    }

    fn read_only_pool(&self) -> Option<&ReadOnlyPoolConfig> {
        self.read_only_pool.as_ref()
    }

    fn pool(&self) -> anyhow::Result<Pool> {
        // Checked for a pool made before the shutdown too, which is closed.
        anyhow::ensure!(!self.lifecycle.is_closed(), "SQL manager is shut down");
        let mut shared = self.pool.lock().unwrap();
        if let Some(pool) = &*shared {
            return Ok(pool.clone());
        }
        let pool = Pool::new_managed(self, self.instruments.clone(), self.lifecycle.clone())?
            .with_primary_roles(
                self.capabilities,
                self.primary_reader.clone(),
                self.admin.clone(),
            )
            .routed(self.test_pools.clone());
        *shared = Some(pool.clone());
        Ok(pool)
    }

    fn proxy_conn_string(&self, access: Access) -> String {
        // Keep the pre-access-mode URL for older configurations.
        let access =
            if access == Access::Implicit && matches!(self.capabilities, Capabilities::Legacy) {
                Access::ReadWrite
            } else {
                access
            };
        self.proxy_addr.conn_string(&self.name, access)
    }
}

/// A database this process can't use, and why.
struct NoopDatabase {
    name: EncoreName,
    proxy_addr: ProxyAddr,
    /// What looking the database up failed with, its causes included: the
    /// SDKs show an error's message alone.
    reason: String,
}

impl NoopDatabase {
    fn unavailable(&self) -> anyhow::Error {
        anyhow::anyhow!("{}", self.reason)
    }
}

impl Database for NoopDatabase {
    fn name(&self) -> &EncoreName {
        &self.name
    }

    fn pool_config(&self) -> anyhow::Result<PoolConfig> {
        Err(self.unavailable())
    }

    fn config(&self) -> anyhow::Result<&tokio_postgres::Config> {
        Err(self.unavailable())
    }

    fn tls(&self) -> anyhow::Result<&postgres_rustls::MakeTlsConnector> {
        Err(self.unavailable())
    }

    fn read_only_pool(&self) -> Option<&ReadOnlyPoolConfig> {
        None
    }

    fn pool(&self) -> anyhow::Result<Pool> {
        Err(self.unavailable())
    }

    fn proxy_conn_string(&self, access: Access) -> String {
        // We need to return a valid connection string here,
        // as this is typically called during initialization.
        // The proxy will reject any connections to the database.
        self.proxy_addr.conn_string(&self.name, access)
    }
}

#[derive(Clone)]
struct Bouncer {
    databases: DatabaseMap,
}

impl ClientBouncer for Bouncer {
    // TODO support TLS
    type Tls = postgres_rustls::MakeTlsConnector;
    type Future = futures::future::Ready<Result<AcceptConn<Self::Tls>, RejectConn>>;

    fn handle_startup(
        &self,
        info: &postgres_protocol::message::startup::StartupData,
    ) -> Self::Future {
        let resolve = move || {
            let db_name = info
                .parameters
                .get("database")
                .ok_or(RejectConn::UnknownDatabase)?;
            let db_name =
                String::from_utf8(db_name.to_vec()).map_err(|_| RejectConn::UnknownDatabase)?;
            let db = self
                .databases
                .get(&db_name)
                .ok_or(RejectConn::UnknownDatabase)?;
            let access = info
                .parameters
                .get("user")
                .and_then(|user| proxy_access(user))
                .ok_or(RejectConn::UnknownUser)?;

            if !db.capabilities.allows(access) {
                return Err(RejectConn::UnknownUser);
            }
            let (tls, backend_config) = db.proxy_backend(access);
            Ok(AcceptConn {
                auth_method: AuthMethod::Trust,
                tls,
                backend_config,
            })
        };
        futures::future::ready(resolve())
    }
}

/// The user a proxy connection string names for `access`: the proxy
/// connects a client by the access its user names
/// ([`Database::proxy_conn_string`]), and refuses any other user.
pub(super) fn proxy_user(access: Access) -> &'static str {
    match access {
        Access::Implicit => "encore_implicit",
        Access::ReadWrite => "encore",
        Access::Admin => "encore_admin",
        Access::Read => "encore_read",
        Access::ReadPrimary => "encore_read_primary",
    }
}

/// The access the proxy user `user` names. See [`proxy_user`].
fn proxy_access(user: &[u8]) -> Option<Access> {
    [
        Access::Implicit,
        Access::ReadWrite,
        Access::Admin,
        Access::Read,
        Access::ReadPrimary,
    ]
    .into_iter()
    .find(|&access| proxy_user(access).as_bytes() == user)
}

/// Maps a logical database name + instance id to the routing name used as the
/// proxy's database key (and in the conn string). An empty instance id keeps the
/// plain logical name (the statically-configured database, outside test mode);
/// otherwise the name is suffixed so several unique instances of the same
/// database can coexist in one process (used by `encore test`).
fn routing_name(name: &EncoreName, instance_id: &str) -> EncoreName {
    if instance_id.is_empty() {
        name.clone()
    } else {
        EncoreName::from(format!("{name}__{instance_id}"))
    }
}

/// Runtime settings shared by configured databases and dynamically resolved instances.
struct DatabaseRuntime<'a> {
    lifecycle: &'a Lifecycle,
    proxy_addr: ProxyAddr,
    instruments: &'a Instruments,
    retry_connects: bool,
    hosted_service: Option<Arc<str>>,
    application_name: Option<Arc<str>>,
    /// Where the pools of the tests' own instances of the databases built
    /// are: for those of a service of a test session.
    test_pools: Option<&'a Arc<TestPools>>,
}

impl DatabaseRuntime<'_> {
    /// The role the hosted service's sessions on `pool` act as, if the pool
    /// names one for it.
    fn session_role(&self, pool: &pb::SqlConnectionPool) -> Option<Arc<str>> {
        let role = pool.service_roles.get(self.hosted_service.as_deref()?)?;
        (!role.is_empty()).then(|| role.as_str().into())
    }

    /// `config`, as a pool connects its sessions with it: reporting the
    /// application name, and acting as `session_role`.
    fn session_config(
        &self,
        mut config: tokio_postgres::Config,
        session_role: Option<&str>,
    ) -> tokio_postgres::Config {
        if let Some(name) = &self.application_name {
            config.application_name(name.as_ref());
        }
        match session_role {
            Some(role) => with_startup_option(&config, &format!("role={role}")),
            None => config,
        }
    }
}

/// The pools of the tests' own instances of a service's databases, in a
/// test session (see [`crate::test_data`]): each made when the service
/// first does something on the database for the test, from what the session
/// answers, and let go of once the service has not used it for a while.
pub(crate) struct TestPools {
    resolver: Arc<dyn ResourceResolver>,
    lifecycle: Lifecycle,
    proxy_addr: ProxyAddr,
    instruments: Instruments,
    retry_connects: bool,
    /// As the service's own pools have them: see [`ManagerConfig`].
    hosted_service: Option<Arc<str>>,
    application_name: Option<Arc<str>>,
    /// By database, then by test.
    pools: Mutex<HashMap<EncoreName, Arc<crate::test_data::PerTest<Pool>>>>,
}

impl TestPools {
    fn of(&self, database: &EncoreName) -> Arc<crate::test_data::PerTest<Pool>> {
        self.pools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(database.clone())
            .or_default()
            .clone()
    }

    /// The pool of `test`'s instance of `database`, if the service has one.
    pub(crate) fn held(&self, database: &EncoreName, test: &str) -> Option<Pool> {
        self.of(database).get(test)
    }

    /// The pool of `test`'s instance of `database`, asking the session for
    /// the instance on first use: it blocks until the session answers.
    pub(crate) fn pool(&self, database: &EncoreName, test: &str) -> anyhow::Result<Pool> {
        self.of(database)
            .get_or_make(test, || self.make(database, test))
    }

    fn make(&self, database: &EncoreName, test: &str) -> anyhow::Result<Pool> {
        anyhow::ensure!(!self.lifecycle.is_closed(), "SQL manager is shut down");
        let delta =
            self.resolver
                .create_instance(ResourceKind::SqlDatabase, database, None, test)?;
        let infra = delta.infra.unwrap_or_default();
        let resources = infra.resources.unwrap_or_default();
        let creds = infra.credentials.unwrap_or_default();
        // The delta's role passwords are embedded plaintext, so an empty
        // secrets manager resolves them.
        let secrets = crate::secrets::Manager::new(vec![], &[]);
        let db = build_one_database(
            &DatabaseRuntime {
                lifecycle: &self.lifecycle,
                proxy_addr: self.proxy_addr.clone(),
                instruments: &self.instruments,
                retry_connects: self.retry_connects,
                hosted_service: self.hosted_service.clone(),
                application_name: self.application_name.clone(),
                test_pools: None,
            },
            resources.sql_clusters,
            &creds,
            &secrets,
            // Named as the database is declared: what its spans say.
            database.clone(),
        )?
        .context("the session answered with no database")?;
        db.pool()
    }
}

/// Computes the database configuration for the given clusters, keyed by each
/// database's encore name.
fn databases_from_cfg(
    runtime: &DatabaseRuntime<'_>,
    clusters: Vec<pb::SqlCluster>,
    creds: &pb::infrastructure::Credentials,
    secrets: &secrets::Manager,
) -> anyhow::Result<HashMap<EncoreName, Arc<DatabaseImpl>>> {
    let mut databases = HashMap::new();
    for c in clusters {
        let Some(servers) = Servers::of(&c) else {
            tracing::warn!("no primary server found for cluster {}, skipping", c.rid);
            continue;
        };

        for db in c.databases {
            let routing: EncoreName = db.encore_name.clone().into();
            if let Some(d) = build_database(runtime, &servers, db, creds, secrets, routing.clone())?
            {
                databases.insert(routing, Arc::new(d));
            }
        }
    }

    Ok(databases)
}

/// Builds the single [`DatabaseImpl`] described by the first database of the
/// first cluster — test-mode instance deltas carry exactly one — under the given
/// `routing_name`.
fn build_one_database(
    runtime: &DatabaseRuntime<'_>,
    clusters: Vec<pb::SqlCluster>,
    creds: &pb::infrastructure::Credentials,
    secrets: &secrets::Manager,
    routing_name: EncoreName,
) -> anyhow::Result<Option<DatabaseImpl>> {
    for c in clusters {
        let Some(servers) = Servers::of(&c) else {
            continue;
        };
        if let Some(db) = c.databases.into_iter().next() {
            let d = build_database(runtime, &servers, db, creds, secrets, routing_name)?;
            return Ok(d);
        }
    }
    Ok(None)
}

/// The servers of a cluster its databases' pools connect to.
struct Servers {
    primary: pb::SqlServer,
    /// The one a read-only pool connects to, if not the primary.
    read_only: Option<pb::SqlServer>,
}

impl Servers {
    /// `None` without a primary.
    fn of(cluster: &pb::SqlCluster) -> Option<Self> {
        Some(Servers {
            primary: encore_sqlproxy::primary_server(cluster)?.clone(),
            read_only: encore_sqlproxy::read_only_server(cluster).cloned(),
        })
    }
}

/// Builds a [`DatabaseImpl`] for one database. `routing_name` is the proxy key
/// and the database name embedded in the returned proxy connection string; the
/// backend connection itself still targets `db.cloud_name`.
fn build_database(
    runtime: &DatabaseRuntime<'_>,
    servers: &Servers,
    db: pb::SqlDatabase,
    creds: &pb::infrastructure::Credentials,
    secrets: &secrets::Manager,
    routing_name: EncoreName,
) -> anyhow::Result<Option<DatabaseImpl>> {
    let encore_name = EncoreName::from(db.encore_name.clone());
    use pb::SqlAccessMode::{Admin, Read, Write};
    let pool_for = |mode| encore_sqlproxy::primary_pool(&db, mode);
    let role_for = |mode| pool_for(mode).and_then(|pool| runtime.session_role(pool));
    let reader = role_for(Read);
    let admin_role = role_for(Admin);
    let writer = role_for(Write);
    let scoped = runtime.hosted_service.is_some()
        && db
            .conn_pools
            .iter()
            .any(|pool| !pool.service_roles.is_empty());
    let available = |mode, role: &Option<Arc<str>>| {
        if scoped {
            role.is_some()
        } else {
            pool_for(mode).is_some()
        }
    };
    // A read-only service is also listed in the first pool for older
    // runtimes. This compatibility entry conveys no writer capability.
    let write = available(Write, &writer) && !(reader.is_some() && reader == writer);
    let has_admin = available(Admin, &admin_role);
    let capabilities = if pool_for(Write).is_some_and(|pool| pool.access_mode == 0) {
        Capabilities::Legacy
    } else {
        Capabilities::Configured {
            write,
            admin: has_admin,
        }
    };
    // All non-reader requests that can succeed use the same primary pool
    // except an explicit admin request when a writer is also configured.
    let session_role = if write {
        writer
    } else if has_admin {
        admin_role.clone()
    } else {
        reader
            .clone()
            .or_else(|| encore_sqlproxy::read_only_pool(&db).and_then(|p| runtime.session_role(p)))
    };
    // A missing grant must not expose the container login. Omitting the
    // database here also keeps it out of the local ORM proxy's routing map.
    if scoped && session_role.is_none() {
        return Ok(None);
    }
    let resolve = |data: &pb::SecretData| -> anyhow::Result<Vec<u8>> {
        Ok(secrets.load(data.clone()).get()?.to_vec())
    };
    let Some(target) = encore_sqlproxy::target(&servers.primary, &db, creds, &resolve)? else {
        return Ok(None);
    };
    let mut backend = encore_sqlproxy::Backend::new(&target)?;
    // All primary handles share one upstream target. Only a distinct
    // startup role needs its own lazy client pool.
    let logical_pool = |role: Option<Arc<str>>| {
        let role = role?;
        if Some(&role) == session_role.as_ref() {
            return None;
        }
        Some(AccessPoolConfig {
            config: runtime.session_config(backend.config.clone(), Some(&role)),
            tls: backend.tls.clone(),
            pool: PoolConfig {
                min_conns: 0,
                max_conns: target.pool.max_conns,
                retry_connects: runtime.retry_connects,
                session_role: Some(role),
            },
            on_primary: true,
        })
    };
    let primary_reader = logical_pool(reader.clone());
    let admin = logical_pool(admin_role);
    backend.config = runtime.session_config(backend.config, session_role.as_deref());

    let read_only_server = servers.read_only.as_ref().unwrap_or(&servers.primary);
    let legacy_reader = encore_sqlproxy::read_only_pool(&db);
    let replica = if scoped && legacy_reader.is_some_and(|p| runtime.session_role(p).is_none()) {
        // A separate legacy login needs its own grant. Keep reads on the
        // authorized primary rather than connecting as the replica login.
        None
    } else if servers.read_only.is_some() {
        encore_sqlproxy::replica_pool(&db)
    } else {
        // A legacy pool can use a separate login even on the primary.
        legacy_reader.filter(|_| pool_for(Write).is_some())
    };
    let read_only_pool = replica
        .map(|pool| -> anyhow::Result<_> {
            let mut target =
                encore_sqlproxy::pool_target(read_only_server, &db, pool, creds, &resolve)
                    .with_context(|| format!("database {}: its read-only pool", db.encore_name))?;
            if read_only_server
                .rid
                .ends_with(encore_runtimecfg::slice::SQL_REPLICA_PROXY_SUFFIX)
            {
                target.dbname = encore_sqlproxy::replica_name(&db.encore_name);
            }
            let session_role = if legacy_reader.is_some() {
                runtime.session_role(pool)
            } else {
                reader.clone().or_else(|| session_role.clone())
            };
            let backend = encore_sqlproxy::Backend::new(&target)?;
            Ok(ReadOnlyPoolConfig {
                config: runtime.session_config(backend.config, session_role.as_deref()),
                tls: backend.tls,
                pool: PoolConfig {
                    min_conns: target.pool.min_conns,
                    max_conns: target.pool.max_conns,
                    retry_connects: runtime.retry_connects,
                    session_role,
                },
                on_primary: servers.read_only.is_none(),
            })
        })
        .transpose()?;

    let read_only_pool_proxy_config = read_only_pool
        .as_ref()
        .map(|pool| Arc::new(read_only_sessions(&pool.config)));
    Ok(Some(DatabaseImpl {
        lifecycle: runtime.lifecycle.clone(),
        name: routing_name,
        read_only_config: Arc::new(read_only_sessions(
            primary_reader
                .as_ref()
                .map_or(&backend.config, |cfg| &cfg.config),
        )),
        primary_reader,
        capabilities,
        admin,
        config: Arc::new(backend.config),
        tls: backend.tls,
        proxy_addr: runtime.proxy_addr.clone(),
        instruments: runtime.instruments.clone(),

        min_conns: target.pool.min_conns,
        max_conns: target.pool.max_conns,
        retry_connects: runtime.retry_connects,
        session_role,
        read_only_pool,
        read_only_pool_proxy_config,
        test_pools: runtime.test_pools.map(|pools| Route {
            pools: pools.clone(),
            database: encore_name,
        }),
        pool: Mutex::new(None),
    }))
}

#[cfg(test)]
mod tests;
