//! Local Postgres cluster management.
//!
//! A [`Driver`] abstracts away how a Postgres cluster is actually operated.
//! Three implementations are provided:
//!
//! * [`docker::DockerDriver`] runs a cluster as a local Docker container.
//! * [`native::NativeDriver`] runs a cluster as a local process of the
//!   Postgres Encore bundles, which has the page store.
//! * [`external::ExternalDriver`] points at an externally-managed cluster.

pub mod claims;
pub mod cloud;
pub mod docker;
pub mod external;
pub mod native;
pub mod proxy;
pub mod roles;
pub mod setup;
pub mod tls;
pub mod usage;

use async_trait::async_trait;
use tokio_postgres::Config;

pub use docker::DockerDriver;
pub use external::ExternalDriver;
pub use native::NativeDriver;
pub use setup::{DatabaseProvisioner, DatabaseSetup, PostgresProvisioner, SetupError};

/// The default superuser username for a managed cluster.
pub const DEFAULT_SUPERUSER_USERNAME: &str = "postgres";
/// The default superuser password for a managed cluster.
pub const DEFAULT_SUPERUSER_PASSWORD: &str = "postgres";
/// The default root database for a managed cluster.
pub const DEFAULT_ROOT_DATABASE: &str = "postgres";

/// Errors returned by a [`Driver`].
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The driver does not support the requested operation.
    #[error("unsupported operation")]
    Unsupported,

    /// The driver's requirements are not met (e.g. Docker is not installed).
    #[error("{0}")]
    Requirements(String),

    /// An operation timed out.
    #[error("{0}")]
    Timeout(String),

    /// A docker command failed.
    #[error("docker: {0}")]
    Docker(String),

    /// A Postgres program the driver runs failed: `initdb`, or the server.
    #[error("{0}")]
    Server(String),

    /// An underlying I/O error, e.g. failing to spawn a command.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// Failed to parse output from an external command.
    #[error("parse error: {0}")]
    Parse(#[from] serde_json::Error),
}

/// A convenience result alias for driver operations.
pub type Result<T> = std::result::Result<T, Error>;

/// The kind of cluster, which controls naming and persistence behaviour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClusterType {
    /// A cluster backing a locally running application.
    Run,
    /// A cluster used as a migration shadow database.
    Shadow,
    /// A cluster used when running tests.
    Test,
}

impl ClusterType {
    /// Reports whether this cluster type should use an in-memory filesystem by
    /// default (i.e. it does not need to persist data across restarts).
    pub fn memfs(self) -> bool {
        match self {
            ClusterType::Run => false,
            ClusterType::Shadow | ClusterType::Test => true,
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            ClusterType::Run => "run",
            ClusterType::Shadow => "shadow",
            ClusterType::Test => "test",
        }
    }
}

/// The infra namespace a cluster belongs to when none is configured. Mirrors
/// [`encore_lib::manifest::Manifest::DEFAULT_INFRA_NAMESPACE`]; the default
/// namespace is treated specially so its cluster/database names stay
/// un-suffixed (and thus backwards compatible).
pub const DEFAULT_NAMESPACE: &str = "default";

/// Uniquely identifies a cluster operated by a [`Driver`].
///
/// Local infrastructure is isolated per `(app, namespace)`: `name` identifies
/// the app and `namespace` the infra namespace. Together with `typ` they pin
/// down a single cluster, so the same app can run side by side under different
/// namespaces without sharing data.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ClusterId {
    /// A stable name for the cluster's app, typically the Encore Cloud app id
    /// (or a local fallback when the app is not linked).
    pub name: String,
    /// The infra namespace this cluster belongs to (e.g. `default`).
    pub namespace: String,
    /// The cluster type.
    pub typ: ClusterType,
}

impl ClusterId {
    /// Creates a cluster id in the [`DEFAULT_NAMESPACE`].
    pub fn new(name: impl Into<String>, typ: ClusterType) -> Self {
        Self::with_namespace(name, DEFAULT_NAMESPACE, typ)
    }

    /// Creates a cluster id in the given infra namespace.
    pub fn with_namespace(
        name: impl Into<String>,
        namespace: impl Into<String>,
        typ: ClusterType,
    ) -> Self {
        Self {
            name: name.into(),
            namespace: namespace.into(),
            typ,
        }
    }

    /// Reports whether this cluster belongs to the default infra namespace.
    pub fn is_default_namespace(&self) -> bool {
        self.namespace == DEFAULT_NAMESPACE
    }
}

/// The status of a cluster's underlying container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// The cluster is running.
    Running,
    /// The container exists but is not running.
    Stopped,
    /// The container does not exist.
    NotFound,
}

/// The type of a database role.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoleType {
    /// The cluster superuser, used to create and manage Encore databases.
    Superuser,
}

/// A role to connect to the cluster with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Role {
    /// The role type.
    pub typ: RoleType,
    /// The role's username.
    pub username: String,
    /// The role's password.
    pub password: String,
}

/// How to connect to a running cluster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnConfig {
    /// The host address to connect to. This is one of `host`, `host:port`, or
    /// `/path/to/unix.socket`. It is only meaningful when the cluster is
    /// running.
    pub host: String,
    /// The superuser role, used to create and manage Encore databases.
    pub superuser: Role,
    /// The root database to connect to.
    pub root_database: String,
    /// Whether to connect with TLS: an external cluster's `sslmode =
    /// "require"`. See [`apply_server`].
    pub tls: bool,
}

/// The status of a database cluster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClusterStatus {
    /// The status of the underlying container.
    pub status: Status,
    /// How to connect to the cluster. Set if and only if `status` is
    /// [`Status::Running`].
    pub config: Option<ConnConfig>,
}

impl ClusterStatus {
    /// Reports the libpq-style connection URI to connect to the given database
    /// in the cluster, authenticating with the given role.
    ///
    /// Returns `None` if the cluster is not running (and therefore has no
    /// connection config).
    pub fn conn_uri(&self, database: &str, role: &Role) -> Option<String> {
        let cfg = self.config.as_ref()?;
        let mut uri = format!(
            "user={} password={} dbname={}",
            role.username, role.password, database
        );

        if cfg.host.starts_with('/') {
            // Unix socket.
            uri.push_str(&format!(" host={}", cfg.host));
        } else if let Some((host, port)) = split_host_port(&cfg.host) {
            uri.push_str(&format!(" host={host} port={port}"));
        } else {
            // Bare hostname.
            uri.push_str(&format!(" host={}", cfg.host));
        }
        Some(uri)
    }
}

/// Parameters to [`Driver::create_cluster`].
#[derive(Debug, Clone)]
pub struct CreateParams {
    /// The cluster to create.
    pub cluster_id: ClusterId,
    /// If true, configure the cluster to use an in-memory filesystem rather
    /// than persisting data to disk.
    pub memfs: bool,
}

impl CreateParams {
    /// Creates params for the given cluster, defaulting `memfs` based on the
    /// cluster type.
    pub fn new(cluster_id: ClusterId) -> Self {
        let memfs = cluster_id.typ.memfs();
        Self { cluster_id, memfs }
    }
}

/// Metadata describing a [`Driver`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DriverMeta {
    /// Whether clusters are isolated by the driver. If false, database names
    /// should be prefixed with the cluster id to avoid collisions.
    pub cluster_isolation: bool,
}

/// The maximum length of a Postgres identifier (`NAMEDATALEN - 1`). Identifiers
/// longer than this are silently truncated by the server, so we keep generated
/// database names under it (see [`shorten`]).
pub const MAX_DB_IDENT: usize = 63;

/// Base32-encodes a `u64` (RFC4648 lowercase alphabet, no padding), yielding a
/// short (1–13 char) stable string. Used for compact hashes and ids.
pub(crate) fn base32_u64(mut n: u64) -> String {
    const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    if n == 0 {
        return "a".to_string();
    }
    let mut buf = Vec::new();
    while n > 0 {
        buf.push(ALPHABET[(n & 0x1f) as usize]);
        n >>= 5;
    }
    buf.reverse();
    String::from_utf8(buf).expect("base32 alphabet is ascii")
}

/// A short, stable base32 hash of `s` (deterministic across runs).
fn short_hash(s: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut hasher);
    base32_u64(hasher.finish())
}

/// Shortens `s` to at most `max` chars. If it already fits it is returned
/// unchanged; otherwise a `max - HASH_LEN`-char prefix is kept and a short base32
/// hash of the *full* input is appended, so distinct inputs stay distinct.
pub(crate) fn shorten(s: &str, max: usize) -> String {
    const HASH_LEN: usize = 6;
    if s.len() <= max {
        return s.to_string();
    }
    let keep = max.saturating_sub(HASH_LEN);
    let prefix: String = s.chars().take(keep).collect();
    let hash: String = short_hash(s).chars().take(HASH_LEN).collect();
    format!("{prefix}{hash}")
}

/// [`shorten`], counting bytes, as Postgres bounds an identifier, rather
/// than chars: a prefix cut at a char boundary to `max - HASH_LEN` bytes, and
/// the hash. For a new name that is to fit an identifier whatever it is
/// spelled with; `shorten` keeps the names it has already made.
pub(crate) fn shorten_bytes(s: &str, max: usize) -> String {
    const HASH_LEN: usize = 6;
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max.saturating_sub(HASH_LEN).min(s.len());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    let hash: String = short_hash(s).chars().take(HASH_LEN).collect();
    format!("{}{hash}", &s[..end])
}

/// Computes the physical ("cloud") name of a database in a cluster.
///
/// When the driver isolates clusters — e.g. Docker, with one container per
/// `(app, namespace)` — the physical name matches the Encore name. When it does
/// not — e.g. an external server shared by many apps and namespaces — the name
/// is suffixed with the cluster's app id and type (and, for non-default
/// namespaces, the namespace) so databases from different `(app, namespace)`
/// pairs don't collide. The Encore name and app id are capped (with a hash on
/// overflow) so the composed identifier stays under [`MAX_DB_IDENT`] even before
/// a per-instance suffix is added. Mirrors the Go CLI's `Cluster.initDB`.
pub fn cloud_database_name(meta: DriverMeta, id: &ClusterId, encore_name: &str) -> String {
    if meta.cluster_isolation {
        return encore_name.to_string();
    }
    let mut name = format!(
        "{}-{}-{}",
        shorten(encore_name, 12),
        shorten(&id.name, 16),
        id.typ.as_str()
    );
    if !id.is_default_namespace() {
        name.push('-');
        name.push_str(&id.namespace);
    }
    name
}

/// A `Driver` abstracts away how a Postgres cluster is actually operated.
#[async_trait]
pub trait Driver: Send + Sync {
    /// Creates (if necessary) and starts (if necessary) a cluster, returning
    /// its status once it is running.
    async fn create_cluster(&self, params: &CreateParams) -> Result<ClusterStatus>;

    /// Reports the current status of a cluster.
    async fn cluster_status(&self, id: &ClusterId) -> Result<ClusterStatus>;

    /// Whether there is anything of the cluster to destroy: the cluster, or
    /// data it left behind that a new one of the same id would start with.
    async fn has_data(&self, id: &ClusterId) -> Result<bool> {
        Ok(self.cluster_status(id).await?.status != Status::NotFound)
    }

    /// Reports whether the cluster could be destroyed, if desired.
    ///
    /// Returns [`Error::Unsupported`] if the driver does not support destroying
    /// the cluster.
    async fn can_destroy_cluster(&self, id: &ClusterId) -> Result<()>;

    /// Destroys the cluster with the given id, and its data. One that does
    /// not exist is not an error, and what data it left is removed.
    ///
    /// Returns [`Error::Unsupported`] if the driver does not support destroying
    /// the cluster.
    async fn destroy_cluster(&self, id: &ClusterId) -> Result<()>;

    /// Stops the cluster without destroying it: its data stays, and
    /// [`create_cluster`](Self::create_cluster) starts it again. What an idle
    /// cluster is stopped with (see [`usage`]).
    ///
    /// Returns [`Error::Unsupported`] if the cluster is not the driver's to
    /// stop, which is the default.
    async fn stop_cluster(&self, _id: &ClusterId) -> Result<()> {
        Err(Error::Unsupported)
    }

    /// Makes the cluster `to` a fork of the running cluster `from` reaches:
    /// a copy of its data as it is now, which shares storage with it until
    /// either is written to, and is its own from then on. `to` must not
    /// exist. It is left stopped, and [`create_cluster`](Self::create_cluster)
    /// starts it like any other.
    ///
    /// Returns [`Error::Unsupported`] if the driver can't fork its clusters
    /// (see [`forks_clusters`](Self::forks_clusters)), which is the default.
    async fn fork_cluster(&self, _from: &ConnConfig, _to: &ClusterId) -> Result<()> {
        Err(Error::Unsupported)
    }

    /// Whether [`fork_cluster`](Self::fork_cluster) forks this driver's
    /// clusters.
    fn forks_clusters(&self) -> bool {
        false
    }

    /// Checks whether all the requirements are met to use the driver.
    async fn check_requirements(&self) -> Result<()>;

    /// Reports whether the cluster clones a database by sharing its storage —
    /// its blocks (reflinks), or its files (the page store) — which makes a
    /// clone instant and free until written to. `false` when the driver cannot
    /// tell.
    async fn clones_by_reflink(&self, _id: &ClusterId) -> bool {
        false
    }

    /// Reports driver metadata.
    fn meta(&self) -> DriverMeta;

    /// What kind of driver it is ("docker", "native"): what tells its
    /// cluster of an id from another kind's, which the same id names after
    /// the app's driver is changed.
    fn kind(&self) -> &'static str;
}

/// A cluster host string that could not be parsed into a connectable address.
#[derive(Debug, thiserror::Error)]
#[cfg_attr(unix, error("invalid cluster host {0:?}"))]
#[cfg_attr(
    not(unix),
    error("invalid cluster host {0:?}; use a TCP host such as localhost:5432 on this platform")
)]
pub(crate) struct InvalidHost(pub String);

/// Points `config` at the cluster server `host` (see [`apply_host`]), over TLS
/// when `tls` is set. As libpq's `sslmode=require`, TLS is required but the
/// server's certificate isn't checked, and a unix socket goes without it.
/// Every connection the daemon makes to a cluster it doesn't run itself is
/// made this way, with [`cluster_tls`].
pub(crate) fn apply_server(
    config: &mut Config,
    host: &str,
    tls: bool,
) -> std::result::Result<(), InvalidHost> {
    apply_host(config, host)?;
    config.ssl_mode(match uses_tls(host, tls) {
        true => tokio_postgres::config::SslMode::Require,
        false => tokio_postgres::config::SslMode::Disable,
    });
    Ok(())
}

/// The `sslmode` a libpq URI for the cluster server `host` has, as
/// [`apply_server`] connects to it: `require` or `disable`.
pub(crate) fn libpq_sslmode(host: &str, tls: bool) -> &'static str {
    match uses_tls(host, tls) {
        true => "require",
        false => "disable",
    }
}

/// Whether a cluster's `host` is connected to over TLS when `tls` is set: not
/// over a unix socket, which Postgres has no TLS on.
fn uses_tls(host: &str, tls: bool) -> bool {
    tls && !host.starts_with('/')
}

/// The TLS connector for a cluster's server, which a config made by
/// [`apply_server`] uses only when it requires TLS.
pub(crate) fn cluster_tls() -> tls::ClusterTls {
    tls::ClusterTls
}

/// Points `config` at `host`, which is a unix socket directory (a leading `/`),
/// a `host:port`, or a bare host (the port defaults at connect time). Socket
/// directories are supported only on Unix; other platforms require TCP. Shared by
/// the database provisioner ([`setup`]) and the [`proxy`], which both turn a
/// cluster host string into a [`tokio_postgres::Config`].
pub(crate) fn apply_host(config: &mut Config, host: &str) -> std::result::Result<(), InvalidHost> {
    if host.starts_with('/') {
        #[cfg(unix)]
        config.host_path(host);
        #[cfg(not(unix))]
        return Err(InvalidHost(host.to_string()));
    } else if let Some((h, port)) = split_host_port(host) {
        let port: u16 = port.parse().map_err(|_| InvalidHost(host.to_string()))?;
        config.host(h).port(port);
    } else {
        config.host(host);
    }
    Ok(())
}

/// Splits a `host:port` string into its host and port parts, returning `None`
/// when there is no port (e.g. a bare hostname or an unbracketed IPv6 literal
/// like `::1`).
pub(super) fn split_host_port(s: &str) -> Option<(&str, &str)> {
    // Bracketed IPv6 literal: "[::1]:5432".
    if let Some(rest) = s.strip_prefix('[') {
        let close = rest.find(']')?;
        let host = &rest[..close];
        let port = rest[close + 1..].strip_prefix(':')?;
        if host.is_empty() || port.is_empty() {
            return None;
        }
        return Some((host, port));
    }

    // Unbracketed: only treat as host:port when there is exactly one colon.
    // More than one colon means an unbracketed IPv6 address with no port.
    let (host, port) = s.split_once(':')?;
    if host.is_empty() || port.is_empty() || port.contains(':') {
        return None;
    }
    Some((host, port))
}

#[cfg(test)]
mod tests {
    use super::{
        ClusterId, ClusterType, CreateParams, Driver, DriverMeta, ExternalDriver, Role, RoleType,
        cloud_database_name, split_host_port,
    };

    fn superuser(password: &str) -> Role {
        Role {
            typ: RoleType::Superuser,
            username: "postgres".to_string(),
            password: password.to_string(),
        }
    }

    #[tokio::test]
    async fn conn_uri_formats_host_port_unix_and_hostname() {
        let role = superuser("pw");
        let id = ClusterId::new("myapp", ClusterType::Run);

        // host:port
        let st = ExternalDriver::new("127.0.0.1:5432")
            .cluster_status(&id)
            .await
            .unwrap();
        assert_eq!(
            st.conn_uri("mydb", &role).unwrap(),
            "user=postgres password=pw dbname=mydb host=127.0.0.1 port=5432"
        );

        // unix socket
        let st = ExternalDriver::new("/var/run/postgresql")
            .cluster_status(&id)
            .await
            .unwrap();
        assert_eq!(
            st.conn_uri("mydb", &role).unwrap(),
            "user=postgres password=pw dbname=mydb host=/var/run/postgresql"
        );

        // bare hostname
        let st = ExternalDriver::new("db.internal")
            .cluster_status(&id)
            .await
            .unwrap();
        assert_eq!(
            st.conn_uri("mydb", &role).unwrap(),
            "user=postgres password=pw dbname=mydb host=db.internal"
        );

        // bracketed IPv6 with a port
        let st = ExternalDriver::new("[::1]:5432")
            .cluster_status(&id)
            .await
            .unwrap();
        assert_eq!(
            st.conn_uri("mydb", &role).unwrap(),
            "user=postgres password=pw dbname=mydb host=::1 port=5432"
        );
    }

    #[test]
    fn split_host_port_handles_edge_cases() {
        assert_eq!(
            split_host_port("127.0.0.1:5432"),
            Some(("127.0.0.1", "5432"))
        );
        assert_eq!(split_host_port("db.internal"), None);
        // Unbracketed IPv6 literal: a host with no port.
        assert_eq!(split_host_port("::1"), None);
        // Bracketed IPv6 literal with a port.
        assert_eq!(split_host_port("[::1]:5432"), Some(("::1", "5432")));
        assert_eq!(split_host_port("[::1]"), None);
    }

    #[test]
    fn cloud_database_name_isolates_per_app_and_namespace() {
        let isolated = DriverMeta {
            cluster_isolation: true,
        };
        let shared = DriverMeta {
            cluster_isolation: false,
        };

        // An isolating driver (e.g. Docker) keeps the plain Encore name, since
        // the container already isolates the (app, namespace).
        let id = ClusterId::new("myapp", ClusterType::Run);
        assert_eq!(cloud_database_name(isolated, &id, "users"), "users");

        // A shared driver (e.g. external) suffixes the app id and type so apps
        // sharing one server don't collide. The default namespace is omitted.
        assert_eq!(cloud_database_name(shared, &id, "users"), "users-myapp-run");

        // A non-default namespace is appended so two namespaces stay isolated.
        let staging = ClusterId::with_namespace("myapp", "staging", ClusterType::Run);
        assert_eq!(
            cloud_database_name(shared, &staging, "users"),
            "users-myapp-run-staging"
        );

        // The cluster type is part of the suffix too.
        let shadow = ClusterId::with_namespace("myapp", "staging", ClusterType::Shadow);
        assert_eq!(
            cloud_database_name(shared, &shadow, "users"),
            "users-myapp-shadow-staging"
        );
    }

    #[test]
    fn cluster_type_memfs_defaults() {
        assert!(!ClusterType::Run.memfs());
        assert!(ClusterType::Shadow.memfs());
        assert!(ClusterType::Test.memfs());
        assert!(!CreateParams::new(ClusterId::new("a", ClusterType::Run)).memfs);
        assert!(CreateParams::new(ClusterId::new("a", ClusterType::Test)).memfs);
    }
}
