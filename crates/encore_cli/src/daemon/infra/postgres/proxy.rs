//! A Postgres wire-protocol proxy for the local database commands.
//!
//! `encore postgres shell`, `encore postgres conn-uri` and `encore postgres proxy` let a developer
//! (or any Postgres client) connect to a local app database without knowing the
//! ephemeral Docker host/port or the cluster superuser password. They do so
//! through a proxy that reads the client's startup message, looks up the backing
//! cluster, and forwards the connection to it.
//!
//! The proxy itself is implemented by the workspace's patched `tokio-postgres`
//! (`tokio_postgres::proxy`), the same one `runtimes/core` uses: a
//! [`ProxyManager`] drives the whole flow — read startup, dial the backend via a
//! [`Config`], authenticate, handle cancel requests, and copy bytes both ways.
//! This module supplies the two pieces the manager needs: a [`ClientBouncer`]
//! that decides where to route a connection, and an accept loop ([`serve`]).
//!
//! Clients are accepted with [`AuthMethod::Trust`] (no client-side auth — the
//! password is never sent, so routing relies solely on the startup `user` and
//! `database` parameters). The real superuser credentials live in the backend
//! [`Config`], which authenticates to the Docker container on the client's
//! behalf. This is enough for local clusters; it deliberately omits the
//! credential-based multi-tenant routing the Go daemon does. Reaching a
//! database on Encore Cloud is [`super::cloud`]'s, since the platform carries
//! those connections over a WebSocket rather than to a host and port.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use super::tls::ClusterTls;
use async_trait::async_trait;
use tokio::net::TcpListener;
use tokio_postgres::Config;
use tokio_postgres::proxy::{AcceptConn, AuthMethod, ClientBouncer, ProxyManager, RejectConn};
use tokio_util::sync::CancellationToken;

use postgres_protocol::message::startup::StartupData;

use super::usage::ClusterUsage;
use super::{ClusterId, InvalidHost, apply_server, cluster_tls};

tokio::task_local! {
    /// What the connection being handled on this task keeps alive for as long
    /// as it lasts. A bouncer puts something here when it accepts the
    /// connection ([`hold_for_connection`]); it is dropped when the
    /// connection's task ends, which is when the connection has closed.
    static CONNECTION_HOLD: std::cell::RefCell<Option<Box<dyn std::any::Any + Send>>>;
}

/// Keeps `hold` alive until the connection being started on this task has
/// closed. For a bouncer to call as it accepts a connection: the cluster it
/// routes the connection to is in use for exactly that long. Outside a
/// connection's task, `hold` is simply dropped.
pub fn hold_for_connection(hold: impl std::any::Any + Send) {
    let _ = CONNECTION_HOLD.try_with(|slot| *slot.borrow_mut() = Some(Box::new(hold)));
}

/// Makes sure of a cluster again, starting it if the daemon has stopped it,
/// and says where it now is: its host. A stopped cluster may come back on
/// another port.
pub type EnsureCluster =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Result<String, String>> + Send>> + Send + Sync>;

/// Which cluster a [`RegisteredCluster`] is, what stops it, and what starts it
/// again: enough to claim it as in use while a connection to it is open, and
/// to bring it back for a connection that comes after it was stopped as idle.
#[derive(Clone)]
pub struct ClusterClaim {
    pub id: ClusterId,
    pub driver: Arc<dyn super::Driver>,
    /// `None` routes to the cluster as it was registered, stopped or not.
    pub ensure: Option<EnsureCluster>,
}

impl std::fmt::Debug for ClusterClaim {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClusterClaim")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

/// A cluster the proxy can route connections to, resolved when the daemon
/// ensures the cluster for a `db` command.
#[derive(Debug, Clone)]
pub struct RegisteredCluster {
    /// The cluster host: `host`, `host:port`, or a unix socket directory.
    pub host: String,
    /// The superuser the proxy authenticates to the backend as.
    pub superuser_username: String,
    pub superuser_password: String,
    /// Whether the backend is dialled over TLS.
    pub tls: bool,
    /// The cluster's databases, mapping each Encore name to its physical
    /// ("cloud") name. A connection's `database` is looked up here; an unknown
    /// name is passed through unchanged (so an already-physical name still
    /// works, and the common Docker case where the two are equal needs no map).
    pub databases: HashMap<String, String>,
    /// Which cluster this is, so that a connection routed to it keeps it from
    /// being stopped as idle. `None` leaves it unclaimed.
    pub claim: Option<ClusterClaim>,
}

impl RegisteredCluster {
    /// Resolves the physical database name for an incoming `database` parameter.
    fn cloud_name(&self, database: &str) -> String {
        self.databases
            .get(database)
            .cloned()
            .unwrap_or_else(|| database.to_string())
    }

    /// Builds the backend [`Config`] used to dial the cluster for `database`.
    fn backend_config(&self, database: &str) -> Result<Config, InvalidHost> {
        backend_config(
            &self.host,
            self.tls,
            &self.superuser_username,
            &self.superuser_password,
            &self.cloud_name(database),
        )
    }
}

/// Builds a backend [`Config`] dialing `host`'s `dbname` as `user`, over TLS
/// when `tls` is set: local clusters are plaintext, an external one may
/// require TLS (see [`apply_server`]).
fn backend_config(
    host: &str,
    tls: bool,
    user: &str,
    password: &str,
    dbname: &str,
) -> Result<Config, InvalidHost> {
    let mut config = Config::new();
    config.user(user).password(password).dbname(dbname);
    apply_server(&mut config, host, tls)?;
    Ok(config)
}

/// The daemon-wide routing table backing `db shell`/`conn-uri`.
///
/// It maps a routing token (the Postgres `user` a client connects with) to the
/// cluster that should serve it. The daemon populates it when it ensures a
/// cluster for a `db` command, so a DSN handed out by `conn-uri` keeps working
/// as long as the daemon lives: a cluster stopped as idle in the meantime is
/// started again by the next connection (see [`route`]).
#[derive(Debug, Default)]
pub struct ClusterRegistry {
    clusters: Mutex<HashMap<String, RegisteredCluster>>,
}

impl ClusterRegistry {
    /// Registers (or replaces) the cluster reachable under `token`.
    pub fn register(&self, token: impl Into<String>, cluster: RegisteredCluster) {
        self.clusters.lock().unwrap().insert(token.into(), cluster);
    }

    /// Looks up the cluster registered under `token`.
    pub fn lookup(&self, token: &str) -> Option<RegisteredCluster> {
        self.clusters.lock().unwrap().get(token).cloned()
    }

    /// Notes that the cluster registered under `token` was started again,
    /// and is now at `host`.
    fn moved(&self, token: &str, host: String) {
        if let Some(cluster) = self.clusters.lock().unwrap().get_mut(token) {
            cluster.host = host;
        }
    }
}

/// The deterministic routing token for a cluster: the Postgres `user` a client
/// connects with, and the key the cluster is registered under. It encodes the
/// `(app, namespace, type)` the cluster is isolated by. App ids and namespaces
/// are slugs, so the token is safe to embed verbatim in a connection URI.
pub fn routing_token(id: &ClusterId) -> String {
    format!("encore.{}.{}.{}", id.name, id.namespace, id.typ.as_str())
}

/// Builds a libpq connection URI pointing a client at the proxy. The password is
/// a placeholder: under [`AuthMethod::Trust`] the client never sends one.
pub fn proxy_dsn(proxy_host: &str, token: &str, db_encore_name: &str) -> String {
    format!("postgresql://{token}:x@{proxy_host}/{db_encore_name}?sslmode=disable")
}

/// Reads a startup parameter as a UTF-8 string.
fn param(info: &StartupData, key: &str) -> Option<String> {
    let value = info.parameters.get(key)?;
    std::str::from_utf8(value.as_ref()).ok().map(str::to_string)
}

/// Routes a connection for `database` to `cluster`, and claims the cluster
/// for as long as the connection lasts. Returns the [`AcceptConn`], and the
/// cluster's new host if it had to be started again.
///
/// A route outlives the cluster's run: the cluster is stopped once nothing
/// has used it for a while, and a DSN given out before still names the
/// route. So a cluster the usage record has forgotten — it forgets one as
/// the daemon stops it — is made sure of before the connection is let
/// through, rather than dialled where it used to be.
async fn route(
    usage: &Arc<ClusterUsage>,
    mut cluster: RegisteredCluster,
    database: &str,
) -> Result<(AcceptConn<ClusterTls>, Option<String>), RejectConn> {
    let mut moved = None;
    if let Some(claim) = &cluster.claim {
        let hold = match usage.hold_if_known(&claim.id, &claim.driver) {
            Some(hold) => hold,
            None => {
                if let Some(ensure) = &claim.ensure {
                    let host = ensure().await.map_err(|err| {
                        tracing::warn!(cluster = %claim.id.name, error = %err, "db proxy: could not start the cluster again");
                        RejectConn::Unavailable
                    })?;
                    cluster.host = host.clone();
                    moved = Some(host);
                }
                usage.hold(&claim.id, &claim.driver)
            }
        };
        hold_for_connection(hold);
    }
    let config = cluster
        .backend_config(database)
        .map_err(|_| RejectConn::InternalError)?;
    let accept = AcceptConn {
        auth_method: AuthMethod::Trust,
        tls: cluster_tls(),
        backend_config: Arc::new(config),
    };
    Ok((accept, moved))
}

/// How to reach a single database on a backend cluster, as produced by a
/// [`DatabaseResolver`] once the database is up.
#[derive(Debug, Clone)]
pub struct DatabaseBackend {
    /// The cluster host: `host`, `host:port`, or a unix socket directory.
    pub host: String,
    /// The cluster's superuser.
    pub superuser_username: String,
    pub superuser_password: String,
    /// Whether the backend is dialled over TLS.
    pub tls: bool,
    /// The physical ("cloud") database name to dial on the backend.
    pub cloud_name: String,
    /// Whether the cluster has the role hierarchy (see [`super::roles`]): a
    /// connection is then dialled as the role it logs in as, rather than as
    /// the superuser.
    pub roles: bool,
}

impl DatabaseBackend {
    /// The role, and its password, a connection logging in as `user` is
    /// dialled as.
    pub fn login(&self, user: &str) -> (String, String) {
        match self.roles {
            true => (
                user.to_string(),
                super::roles::role_password(&self.superuser_password, user),
            ),
            false => (
                self.superuser_username.clone(),
                self.superuser_password.clone(),
            ),
        }
    }
}

/// Why a [`DatabaseResolver`] could not hand back a backend for a connection.
///
/// Unlike [`RejectConn`] (the patched proxy's reject reason, which carries no
/// detail and is not `Clone`) this type is `Clone` so a single in-flight
/// on-demand startup can fan its outcome out to every waiting connection, and it
/// carries a message the run can surface to the developer.
#[derive(Debug, Clone)]
pub enum DbResolveError {
    /// The connection named a database the application does not declare.
    UnknownDatabase(String),
    /// The connection logged in as a role that is not one of the
    /// application's services'.
    UnknownRole(String),
    /// Bringing the database up on demand failed. `migration` says it was
    /// its migrations that failed, rather than the database or its cluster.
    StartFailed {
        database: String,
        detail: String,
        migration: bool,
    },
    /// The run is shutting down, so the connection can't be served.
    Shutdown,
}

impl DbResolveError {
    /// The [`RejectConn`] the proxy returns to the client for this error. The
    /// patched proxy only logs the reason and tells the client "connection
    /// rejected", so the detail is preserved for the run's own output instead.
    ///
    /// A database whose cluster can't be reached, or a run shutting down, is
    /// unavailable, as a server the app reaches directly is when it can't be
    /// reached: an API call that needs it fails as `unavailable`, whichever
    /// way the app reaches it. Migrations that fail are the app's to fix, so
    /// that is an internal error.
    fn reject(&self) -> RejectConn {
        match self {
            DbResolveError::UnknownDatabase(_) => RejectConn::UnknownDatabase,
            DbResolveError::UnknownRole(_) => RejectConn::UnknownUser,
            DbResolveError::StartFailed {
                migration: true, ..
            } => RejectConn::InternalError,
            DbResolveError::StartFailed {
                migration: false, ..
            }
            | DbResolveError::Shutdown => RejectConn::Unavailable,
        }
    }
}

impl std::fmt::Display for DbResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DbResolveError::UnknownDatabase(db) => {
                write!(f, "database {db:?} is not declared by this application")
            }
            DbResolveError::UnknownRole(role) => {
                write!(f, "role {role:?} is not one of this application's services")
            }
            DbResolveError::StartFailed {
                database, detail, ..
            } => {
                write!(f, "database {database} failed to start: {detail}")
            }
            DbResolveError::Shutdown => write!(f, "the run is shutting down"),
        }
    }
}

/// Resolves an incoming connection's `database` to a live backend, starting the
/// database on demand if it is not already running. This is the database-proxy
/// analogue of the reverse proxy's upstream resolver: a local run implements it
/// by routing the request to its orchestrator.
#[async_trait]
pub trait DatabaseResolver: Send + Sync + 'static {
    /// Ensures the database named `database` (its Encore name) is running and
    /// returns how to reach it on the backend cluster, for a connection that
    /// logs in as `user`.
    async fn resolve(&self, database: &str, user: &str) -> Result<DatabaseBackend, DbResolveError>;
}

/// Builds the [`AcceptConn`] for a resolved on-demand [`DatabaseBackend`],
/// for a connection logging in as `user`.
fn accept_backend(
    backend: &DatabaseBackend,
    user: &str,
) -> Result<AcceptConn<ClusterTls>, RejectConn> {
    let (username, password) = backend.login(user);
    let config = backend_config(
        &backend.host,
        backend.tls,
        &username,
        &password,
        &backend.cloud_name,
    )
    .map_err(|_| RejectConn::InternalError)?;
    Ok(AcceptConn {
        auth_method: AuthMethod::Trust,
        tls: cluster_tls(),
        backend_config: Arc::new(config),
    })
}

/// Routes each connection by ensuring its `database` through a
/// [`DatabaseResolver`], starting it on demand before forwarding. This backs a
/// local run's database proxy: an app connects using a database's Encore name,
/// as its service's role and with no password (see [`AuthMethod::Trust`]), and
/// the resolver brings the database up and hands back the real backend to
/// dial, as that role.
#[derive(Clone)]
pub struct ResolverBouncer {
    pub resolver: Arc<dyn DatabaseResolver>,
}

impl ClientBouncer for ResolverBouncer {
    type Tls = ClusterTls;
    // The resolver call is async (it waits for an on-demand startup), so unlike
    // the registry/fixed bouncers this future is not `Ready`.
    type Future = Pin<Box<dyn Future<Output = Result<AcceptConn<ClusterTls>, RejectConn>> + Send>>;

    fn handle_startup(&self, info: &StartupData) -> Self::Future {
        // Read the routing key synchronously, then own everything the resolve
        // needs so the returned future is `'static`.
        let (user, database) = (param(info, "user"), param(info, "database"));
        let resolver = self.resolver.clone();
        Box::pin(async move {
            let user = user.ok_or(RejectConn::UnknownUser)?;
            let database = database.ok_or(RejectConn::UnknownDatabase)?;
            let backend = resolver
                .resolve(&database, &user)
                .await
                .map_err(|e| e.reject())?;
            accept_backend(&backend, &user)
        })
    }
}

/// Routes connections by their `user` token against a shared [`ClusterRegistry`].
/// This backs the daemon-wide proxy used by `db shell`/`conn-uri`.
#[derive(Clone)]
pub struct RegistryBouncer {
    pub registry: Arc<ClusterRegistry>,
}

impl ClientBouncer for RegistryBouncer {
    type Tls = ClusterTls;
    // Async: a cluster stopped since it was registered is started first.
    type Future = Pin<Box<dyn Future<Output = Result<AcceptConn<ClusterTls>, RejectConn>> + Send>>;

    fn handle_startup(&self, info: &StartupData) -> Self::Future {
        let (token, database) = (param(info, "user"), param(info, "database"));
        let registry = self.registry.clone();
        Box::pin(async move {
            let token = token.ok_or(RejectConn::UnknownUser)?;
            let database = database.ok_or(RejectConn::UnknownDatabase)?;
            let cluster = registry.lookup(&token).ok_or(RejectConn::UnknownUser)?;
            let (accept, moved) = route(&ClusterUsage::global(), cluster, &database).await?;
            if let Some(host) = moved {
                registry.moved(&token, host);
            }
            Ok(accept)
        })
    }
}

/// Routes every connection to one fixed cluster, ignoring the `user` token. This
/// backs `db proxy`, letting external tools connect with a plain
/// `postgresql://localhost:<port>/<db>` (no Encore-specific credentials).
#[derive(Clone)]
pub struct FixedBouncer {
    /// Its host changes if the cluster is stopped and started again.
    pub cluster: Arc<Mutex<RegisteredCluster>>,
}

impl ClientBouncer for FixedBouncer {
    type Tls = ClusterTls;
    // Async: a cluster stopped since the proxy started is started first.
    type Future = Pin<Box<dyn Future<Output = Result<AcceptConn<ClusterTls>, RejectConn>> + Send>>;

    fn handle_startup(&self, info: &StartupData) -> Self::Future {
        let database = param(info, "database");
        let slot = self.cluster.clone();
        Box::pin(async move {
            let database = database.ok_or(RejectConn::UnknownDatabase)?;
            let cluster = slot.lock().unwrap().clone();
            let (accept, moved) = route(&ClusterUsage::global(), cluster, &database).await?;
            if let Some(host) = moved {
                slot.lock().unwrap().host = host;
            }
            Ok(accept)
        })
    }
}

/// Serves the proxy on `listener`, routing each accepted connection through
/// `bouncer`, until `cancel` is triggered. Each connection is handled on its own
/// task by the patched `tokio-postgres` proxy manager.
pub async fn serve<B>(listener: TcpListener, bouncer: B, cancel: CancellationToken)
where
    // Every bouncer here dials with `cluster_tls`, which TLS is used with only
    // where a backend's config requires it. Fixing `Tls` to it satisfies the
    // proxy manager's `MakeTlsConnect`/`Send`+`Sync` bounds (its cancel-handle
    // map holds the TLS type across awaits) without restating them.
    B: ClientBouncer<Tls = ClusterTls>,
{
    let manager = ProxyManager::new(bouncer);
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            accepted = listener.accept() => match accepted {
                Ok((stream, _peer)) => {
                    // Replies are small and latency-bound: don't let Nagle
                    // hold them back waiting for the client's ACK.
                    let _ = stream.set_nodelay(true);
                    let manager = manager.clone();
                    // The scope is the connection's: whatever the bouncer
                    // holds for it is let go when it closes.
                    tokio::spawn(CONNECTION_HOLD.scope(
                        std::cell::RefCell::new(None),
                        manager.handle_conn(stream),
                    ));
                }
                Err(err) => {
                    tracing::warn!(error = %err, "db proxy: failed to accept connection");
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::infra::postgres::ClusterType;
    use tokio_postgres::config::SslMode;

    fn cluster() -> RegisteredCluster {
        RegisteredCluster {
            host: "127.0.0.1:5432".to_string(),
            superuser_username: "postgres".to_string(),
            superuser_password: "postgres".to_string(),
            tls: false,
            databases: [("users".to_string(), "users-myapp-run".to_string())].into(),
            claim: None,
        }
    }

    #[test]
    fn routing_token_is_deterministic_and_encodes_identity() {
        let run = ClusterId::new("myapp", ClusterType::Run);
        assert_eq!(routing_token(&run), "encore.myapp.default.run");
        // Stable across calls.
        assert_eq!(routing_token(&run), routing_token(&run));

        let staging = ClusterId::with_namespace("myapp", "staging", ClusterType::Test);
        assert_eq!(routing_token(&staging), "encore.myapp.staging.test");
    }

    #[test]
    fn registry_registers_and_looks_up() {
        let registry = ClusterRegistry::default();
        assert!(registry.lookup("encore.myapp.default.run").is_none());

        registry.register("encore.myapp.default.run", cluster());
        let found = registry
            .lookup("encore.myapp.default.run")
            .expect("registered");
        assert_eq!(found.host, "127.0.0.1:5432");

        // Re-registering replaces the entry (e.g. after a container restart).
        let mut updated = cluster();
        updated.host = "127.0.0.1:6000".to_string();
        registry.register("encore.myapp.default.run", updated);
        assert_eq!(
            registry.lookup("encore.myapp.default.run").unwrap().host,
            "127.0.0.1:6000"
        );
    }

    /// A cluster claimed for connections, which `ensure` starts again at
    /// `127.0.0.1:6001`, counting the times it does.
    fn claimed(
        name: &str,
        fails: bool,
    ) -> (
        RegisteredCluster,
        ClusterId,
        Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let id = ClusterId::new(name, ClusterType::Run);
        let ensured = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = ensured.clone();
        let ensure: EnsureCluster = Arc::new(move || {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                match fails {
                    true => Err("docker is not running".to_string()),
                    false => Ok("127.0.0.1:6001".to_string()),
                }
            })
        });
        let (_, driver) = crate::daemon::infra::postgres::usage::tests::driver(true);
        let mut cluster = cluster();
        cluster.claim = Some(ClusterClaim {
            id: id.clone(),
            driver,
            ensure: Some(ensure),
        });
        (cluster, id, ensured)
    }

    /// What [`route`] let through. (A refusal has no `Debug` to unwrap with.)
    fn routed(
        result: Result<(AcceptConn<ClusterTls>, Option<String>), RejectConn>,
    ) -> (AcceptConn<ClusterTls>, Option<String>) {
        match result {
            Ok(routed) => routed,
            Err(_) => panic!("the connection was refused"),
        }
    }

    fn dialled(accept: &AcceptConn<ClusterTls>) -> Vec<u16> {
        accept.backend_config.get_ports().to_vec()
    }

    #[tokio::test]
    async fn a_running_cluster_is_dialled_where_it_was_registered() {
        let usage = ClusterUsage::new();
        let (cluster, id, ensured) = claimed("shop", false);
        let (_, driver) = crate::daemon::infra::postgres::usage::tests::driver(true);
        usage.used(&id, &driver);

        let (accept, moved) = routed(route(&usage, cluster, "users").await);
        assert_eq!(dialled(&accept), [5432]);
        assert_eq!(moved, None);
        assert_eq!(ensured.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_cluster_stopped_as_idle_is_started_again_for_the_next_connection() {
        let usage = ClusterUsage::new();
        let (cluster, id, ensured) = claimed("shop", false);
        let (_, driver) = crate::daemon::infra::postgres::usage::tests::driver(true);
        usage.used(&id, &driver);
        assert_eq!(
            usage.stop_idle(std::time::Duration::ZERO).await,
            std::slice::from_ref(&id)
        );

        // Through the registry: the route is told where the cluster now is.
        let registry = ClusterRegistry::default();
        registry.register("encore.shop.default.run", cluster.clone());
        let (accept, moved) = routed(route(&usage, cluster.clone(), "users").await);
        assert_eq!(dialled(&accept), [6001]);
        assert_eq!(moved.as_deref(), Some("127.0.0.1:6001"));
        registry.moved("encore.shop.default.run", moved.unwrap());
        let refreshed = registry.lookup("encore.shop.default.run").unwrap();
        assert_eq!(refreshed.host, "127.0.0.1:6001");
        assert_eq!(ensured.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Made sure of now: the next connection goes straight there.
        let (accept, moved) = routed(route(&usage, refreshed, "users").await);
        assert_eq!((dialled(&accept), moved), (vec![6001], None));
        assert_eq!(ensured.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_cluster_that_cannot_be_started_again_is_tried_again_next_time() {
        let usage = ClusterUsage::new();
        let (cluster, id, ensured) = claimed("shop", true);
        assert!(matches!(
            route(&usage, cluster.clone(), "users").await,
            Err(RejectConn::Unavailable)
        ));
        // Not taken for running: the next connection tries again.
        let driver = &cluster.claim.as_ref().unwrap().driver;
        assert!(usage.hold_if_known(&id, driver).is_none());
        assert!(route(&usage, cluster, "users").await.is_err());
        assert_eq!(ensured.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn cloud_name_maps_known_and_passes_through_unknown() {
        let c = cluster();
        // A known Encore name maps to its physical name.
        assert_eq!(c.cloud_name("users"), "users-myapp-run");
        // An unknown name (e.g. an already-physical name) passes through.
        assert_eq!(c.cloud_name("users-myapp-run"), "users-myapp-run");
    }

    #[test]
    fn backend_config_carries_host_port_db_and_disables_tls() {
        let c = cluster();
        let config = c.backend_config("users").unwrap();
        assert_eq!(config.get_ports().to_vec(), vec![5432]);
        assert_eq!(config.get_dbname(), Some("users-myapp-run"));
        assert_eq!(config.get_user(), Some("postgres"));
        assert!(matches!(config.get_ssl_mode(), SslMode::Disable));
    }

    #[test]
    fn a_cluster_that_requires_tls_is_dialled_with_it() {
        let c = RegisteredCluster {
            tls: true,
            ..cluster()
        };
        let config = c.backend_config("users").unwrap();
        assert!(matches!(config.get_ssl_mode(), SslMode::Require));

        let backend = DatabaseBackend {
            host: "db.example.com:5432".to_string(),
            superuser_username: "postgres".to_string(),
            superuser_password: "secret".to_string(),
            tls: true,
            cloud_name: "users".to_string(),
            roles: false,
        };
        let accept = accept_backend(&backend, "svc_users").ok().expect("accept");
        assert!(matches!(
            accept.backend_config.get_ssl_mode(),
            SslMode::Require
        ));
    }

    // As libpq, which ignores `sslmode` there: Postgres has no TLS over a
    // unix socket.
    #[cfg(unix)]
    #[test]
    fn a_unix_socket_is_dialled_without_tls() {
        let c = RegisteredCluster {
            host: "/var/run/postgresql".to_string(),
            tls: true,
            ..cluster()
        };
        let config = c.backend_config("users").unwrap();
        assert!(matches!(config.get_ssl_mode(), SslMode::Disable));
    }

    #[test]
    fn proxy_dsn_formats_a_libpq_uri() {
        assert_eq!(
            proxy_dsn("127.0.0.1:9500", "encore.myapp.default.run", "users"),
            "postgresql://encore.myapp.default.run:x@127.0.0.1:9500/users?sslmode=disable"
        );
    }

    #[test]
    fn accept_backend_dials_the_physical_database_as_superuser() {
        let backend = DatabaseBackend {
            host: "127.0.0.1:5432".to_string(),
            superuser_username: "postgres".to_string(),
            superuser_password: "secret".to_string(),
            tls: false,
            cloud_name: "users-myapp-run".to_string(),
            roles: false,
        };
        // `RejectConn` is not `Debug`, so unwrap via `Option` rather than `expect`.
        let accept = accept_backend(&backend, "svc_users").ok().expect("accept");
        // Clients are trusted (they never send a real password); without roles
        // the proxy authenticates to the backend with the superuser credentials.
        assert!(matches!(accept.auth_method, AuthMethod::Trust));
        let config = &accept.backend_config;
        assert_eq!(config.get_user(), Some("postgres"));
        assert_eq!(config.get_password(), Some(&b"secret"[..]));
        assert_eq!(config.get_dbname(), Some("users-myapp-run"));
        assert_eq!(config.get_ports().to_vec(), vec![5432]);
        assert!(matches!(config.get_ssl_mode(), SslMode::Disable));
    }

    #[test]
    fn accept_backend_dials_as_the_service_role_where_there_are_roles() {
        let backend = DatabaseBackend {
            host: "127.0.0.1:5432".to_string(),
            superuser_username: "postgres".to_string(),
            superuser_password: "secret".to_string(),
            tls: false,
            cloud_name: "users".to_string(),
            roles: true,
        };
        let accept = accept_backend(&backend, "svc_users").ok().expect("accept");
        let config = &accept.backend_config;
        assert_eq!(config.get_user(), Some("svc_users"));
        let password = super::super::roles::role_password("secret", "svc_users");
        assert_eq!(config.get_password(), Some(password.as_bytes()));
    }

    #[test]
    fn db_resolve_error_maps_to_reject_reason() {
        assert!(matches!(
            DbResolveError::UnknownDatabase("x".into()).reject(),
            RejectConn::UnknownDatabase
        ));
        assert!(matches!(
            DbResolveError::UnknownRole("x".into()).reject(),
            RejectConn::UnknownUser
        ));
        assert!(matches!(
            DbResolveError::StartFailed {
                database: "x".into(),
                detail: "boom".into(),
                migration: false,
            }
            .reject(),
            RejectConn::Unavailable
        ));
        assert!(matches!(
            DbResolveError::StartFailed {
                database: "x".into(),
                detail: "boom".into(),
                migration: true,
            }
            .reject(),
            RejectConn::InternalError
        ));
        assert!(matches!(
            DbResolveError::Shutdown.reject(),
            RejectConn::Unavailable
        ));
    }

    /// Builds a `StartupData` carrying the given parameters, as the proxy parses
    /// from a client's startup message. The value type (`bytes::Bytes`) is
    /// inferred from the field, so the `bytes` crate need not be named here.
    fn startup(params: &[(&str, &str)]) -> StartupData {
        StartupData {
            parameters: params
                .iter()
                .map(|(k, v)| (k.to_string(), v.as_bytes().to_vec().into()))
                .collect(),
        }
    }

    #[tokio::test]
    async fn resolver_bouncer_routes_the_startup_database_to_the_resolver() {
        use std::sync::Mutex;

        // A resolver that records the database it was asked for and hands back a
        // canned backend, so we can assert the bouncer routes by `database`.
        struct RecordingResolver {
            asked: Mutex<Vec<String>>,
        }
        #[async_trait]
        impl DatabaseResolver for RecordingResolver {
            async fn resolve(
                &self,
                database: &str,
                _user: &str,
            ) -> Result<DatabaseBackend, DbResolveError> {
                self.asked.lock().unwrap().push(database.to_string());
                if database == "missing" {
                    return Err(DbResolveError::UnknownDatabase(database.to_string()));
                }
                Ok(DatabaseBackend {
                    host: "127.0.0.1:5432".to_string(),
                    superuser_username: "postgres".to_string(),
                    superuser_password: "pw".to_string(),
                    tls: false,
                    cloud_name: format!("{database}-cloud"),
                    roles: false,
                })
            }
        }

        let resolver = Arc::new(RecordingResolver {
            asked: Mutex::new(Vec::new()),
        });
        let bouncer = ResolverBouncer {
            resolver: resolver.clone(),
        };

        // A known database resolves to a backend dialing its physical name.
        // (`RejectConn` is not `Debug`, so unwrap via `Option`.)
        let accept = bouncer
            .handle_startup(&startup(&[("user", "ignored"), ("database", "users")]))
            .await
            .ok()
            .expect("known database accepted");
        assert_eq!(accept.backend_config.get_dbname(), Some("users-cloud"));

        // An unknown database is rejected (mapped from the resolver's error).
        assert!(
            bouncer
                .handle_startup(&startup(&[("user", "svc"), ("database", "missing")]))
                .await
                .is_err()
        );

        // A startup with no database, or no user, is rejected before reaching
        // the resolver.
        assert!(
            bouncer
                .handle_startup(&startup(&[("user", "svc")]))
                .await
                .is_err()
        );
        assert!(
            bouncer
                .handle_startup(&startup(&[("database", "users")]))
                .await
                .is_err()
        );

        // The resolver saw exactly the two database lookups (not the empty one).
        assert_eq!(*resolver.asked.lock().unwrap(), vec!["users", "missing"]);
    }

    /// Exercises the proxy end to end against a real Docker cluster: provision a
    /// database, register the cluster, serve the proxy, and connect through it
    /// with `tokio-postgres`. Skipped (not failed) when Docker is unavailable.
    #[tokio::test]
    async fn routes_a_connection_through_to_a_real_cluster() {
        use crate::daemon::infra::postgres::DockerDriver;
        use crate::daemon::infra::postgres::setup::ensure_database;
        use crate::daemon::infra::postgres::{CreateParams, DatabaseSetup, Driver};

        let driver = DockerDriver::new();
        if driver.check_requirements().await.is_err() {
            eprintln!("skipping proxy integration test: docker is not available");
            return;
        }

        // A unique-ish Test cluster (memfs) so we don't disturb real clusters.
        let cluster_id = ClusterId::new("encore-proxy-it", ClusterType::Test);
        let _ = driver.destroy_cluster(&cluster_id).await;

        let status = driver
            .create_cluster(&CreateParams::new(cluster_id.clone()))
            .await
            .expect("create cluster");
        let conn = status.config.clone().expect("running cluster config");

        // Create a database in the cluster (Docker isolates clusters, so the
        // cloud name equals the Encore name).
        let db = "proxy_it_db";
        ensure_database(&DatabaseSetup {
            host: &conn.host,
            superuser_username: &conn.superuser.username,
            superuser_password: &conn.superuser.password,
            root_database: &conn.root_database,
            tls: conn.tls,
            cloud_name: db,
            migrations: None,
            roles: None,
        })
        .await
        .expect("create database");

        // Register the cluster and start the proxy on an ephemeral port.
        let registry = Arc::new(ClusterRegistry::default());
        let token = routing_token(&cluster_id);
        registry.register(
            token.clone(),
            RegisteredCluster {
                host: conn.host.clone(),
                superuser_username: conn.superuser.username.clone(),
                superuser_password: conn.superuser.password.clone(),
                tls: conn.tls,
                databases: [(db.to_string(), db.to_string())].into(),
                claim: None,
            },
        );

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let proxy_port = listener.local_addr().unwrap().port();
        let cancel = CancellationToken::new();
        let proxy = tokio::spawn(serve(
            listener,
            RegistryBouncer {
                registry: registry.clone(),
            },
            cancel.clone(),
        ));

        // Connect through the proxy using the routing token as the user and the
        // Encore database name; no password is needed (the proxy trusts us and
        // authenticates to the backend itself).
        let mut config = Config::new();
        config
            .host("127.0.0.1")
            .port(proxy_port)
            .user(&token)
            .dbname(db)
            .ssl_mode(SslMode::Disable);
        let (client, connection) = config
            .connect(tokio_postgres::NoTls)
            .await
            .expect("connect via proxy");
        let conn_task = tokio::spawn(async move {
            let _ = connection.await;
        });

        let row = client.query_one("SELECT 1", &[]).await.expect("query");
        let value: i32 = row.get(0);
        assert_eq!(value, 1);

        // Tear everything down.
        drop(client);
        conn_task.abort();
        cancel.cancel();
        let _ = proxy.await;
        driver.destroy_cluster(&cluster_id).await.expect("destroy");
    }
}
