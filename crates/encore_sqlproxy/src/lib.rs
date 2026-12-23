//! Reaching an Encore SQL database the way the runtime config describes it.
//!
//! [`target`] resolves one database into plain values: the server, the
//! database's name on it, the role's credentials, TLS and any client
//! certificate, and the connection limits of the database's read-write pool;
//! [`read_only_target`] does the same for its read-only pool, if it has one.
//! [`Backend::new`] turns that into what tokio-postgres dials with; the infra
//! proxy hands the same values to its pooler. Every process that connects to a
//! database resolves it here, so they agree on how.
//!
//! `Backend` needs the `backend` feature, on by default, which brings
//! tokio-postgres and rustls; the infra proxy goes without.

use anyhow::Context;
use encore_runtimecfg::pb;
use std::time::Duration;

#[cfg(feature = "backend")]
use tokio_postgres::config::SslMode;

/// The port a server address without one is dialed on.
pub const DEFAULT_PORT: u16 = 5432;

/// How long a connection to a server is idle before it is probed, how often
/// it is probed then, and how many probes go unanswered before it is given up
/// on: about two and a half minutes for one whose server is gone. These are
/// Go's defaults, which Encore v1's Go runtime connected with. Unset, the
/// first probe waits two hours (tokio-postgres's default, and Linux's, which
/// PgDog keeps), and so does a query whose reply is lost. The infra proxy
/// gives PgDog these too.
pub const KEEPALIVE_IDLE: Duration = Duration::from_secs(15);
pub const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);
pub const KEEPALIVE_RETRIES: u32 = 9;

/// How long connecting to each of a server's addresses may take, the socket
/// alone; tokio-postgres sets no limit. A Unix socket is limited too, which
/// is moot: connecting to one succeeds or fails at once.
#[cfg(feature = "backend")]
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Resolves secret material the config references, such as a role's password.
pub type ResolveSecret<'a> = dyn Fn(&pb::SecretData) -> anyhow::Result<Vec<u8>> + 'a;

/// How to reach one database, resolved from the runtime config.
#[derive(Clone)]
pub struct Target {
    /// The server's host name or IP address, or the directory of its Unix
    /// socket (see [`Target::is_unix_socket`]).
    pub host: String,
    /// The server's port. For a Unix socket, the one its file is named for.
    pub port: u16,
    /// The database's name on the server: its cloud name.
    pub dbname: String,
    pub user: String,
    pub auth: Auth,
    /// How connections are encrypted; `None` when they are not.
    pub tls: Option<Tls>,
    /// The limits of the pool it was resolved for.
    pub pool: PoolLimits,
}

impl std::fmt::Debug for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Target")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("dbname", &self.dbname)
            .field("user", &self.user)
            .field("auth", &self.auth)
            .field("tls", &self.tls)
            .field("pool", &self.pool)
            .finish_non_exhaustive()
    }
}

/// How a role authenticates to the server.
#[derive(Clone, PartialEq, Eq)]
pub enum Auth {
    /// With its password, if it has one.
    Password(Option<Vec<u8>>),
    /// With an OAuth2 access token of the Google Cloud service account the
    /// workload runs as: Cloud SQL's IAM database authentication. Only the
    /// infra proxy fetches such tokens; it only sends them over TLS.
    GcpIam,
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Auth::Password(Some(_)) => f.write_str("Password(..)"),
            Auth::Password(None) => f.write_str("Password(None)"),
            Auth::GcpIam => f.write_str("GcpIam"),
        }
    }
}

impl Target {
    /// Whether the server is reached on a Unix socket rather than over TCP.
    pub fn is_unix_socket(&self) -> bool {
        self.host.starts_with('/')
    }
}

/// How connections to a server are encrypted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tls {
    /// The CA the server's certificate must chain to, as PEM. With one, TLS is
    /// required; without one, it is used when the server offers it, unless
    /// [`required`](Self::required).
    pub server_ca: Option<String>,
    /// Whether TLS is required without a CA too: a server that doesn't offer
    /// it is refused, rather than connected to in plaintext.
    pub required: bool,
    pub verify_hostname: bool,
    pub verify_ca: bool,
    /// The certificate the role presents, if it has one.
    pub client_identity: Option<ClientIdentity>,
}

/// A client certificate and its private key, both PEM as the config has them:
/// the key in PKCS#8, or PKCS#1.
#[derive(Clone, PartialEq, Eq)]
pub struct ClientIdentity {
    pub cert: String,
    pub key: Vec<u8>,
}

impl std::fmt::Debug for ClientIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientIdentity")
            .field("cert", &self.cert)
            .finish_non_exhaustive()
    }
}

/// What tokio-postgres dials one database with.
#[cfg(feature = "backend")]
pub struct Backend {
    /// Where to connect, as whom, to which database.
    pub config: tokio_postgres::Config,
    pub tls: postgres_rustls::MakeTlsConnector,
}

/// How many connections a pool keeps open, and may open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolLimits {
    pub min_conns: u32,
    pub max_conns: u32,
}

/// The server connections to `cluster` go to: its primary.
pub fn primary_server(cluster: &pb::SqlCluster) -> Option<&pb::SqlServer> {
    cluster
        .servers
        .iter()
        .find(|s| s.kind() == pb::ServerKind::Primary)
}

/// The server a read-only pool of `cluster` connects to, if it has one that
/// serves only reads: its first read replica, or else its first hot standby.
/// Without either, a read-only pool connects to the primary.
pub fn read_only_server(cluster: &pb::SqlCluster) -> Option<&pb::SqlServer> {
    let of_kind = |kind| cluster.servers.iter().find(|s| s.kind() == kind);
    of_kind(pb::ServerKind::ReadReplica).or_else(|| of_kind(pb::ServerKind::HotStandby))
}

#[allow(deprecated)]
fn legacy_replica(pool: &pb::SqlConnectionPool) -> bool {
    pool.access_mode == 0 && pool.is_readonly
}

pub fn primary_pool(
    db: &pb::SqlDatabase,
    mode: pb::SqlAccessMode,
) -> Option<&pb::SqlConnectionPool> {
    db.conn_pools
        .iter()
        .find(|p| p.access_mode == mode as i32)
        .or_else(|| {
            if mode != pb::SqlAccessMode::Write {
                return None;
            }
            db.conn_pools
                .iter()
                .find(|p| p.access_mode == 0 && !legacy_replica(p))
        })
}

/// The upstream login and budget are shared across primary handles.
pub fn default_pool(db: &pb::SqlDatabase) -> Option<&pb::SqlConnectionPool> {
    use pb::SqlAccessMode::*;
    [Write, Admin, Read]
        .into_iter()
        .find_map(|mode| primary_pool(db, mode))
        .or_else(|| read_only_pool(db))
}

/// A legacy replica pool may have independent credentials and limits.
pub fn read_only_pool(db: &pb::SqlDatabase) -> Option<&pb::SqlConnectionPool> {
    db.conn_pools.iter().find(|p| legacy_replica(p))
}

pub fn replica_pool(db: &pb::SqlDatabase) -> Option<&pb::SqlConnectionPool> {
    read_only_pool(db)
        .or_else(|| primary_pool(db, pb::SqlAccessMode::Read))
        .or_else(|| default_pool(db))
}

/// Distinct PgDog routes on one listener. ':' cannot occur in an Encore database name.
pub fn replica_name(name: &str) -> String {
    format!("replica:{name}")
}

/// How to reach the primary, if the database has any configured access.
pub fn target(
    server: &pb::SqlServer,
    db: &pb::SqlDatabase,
    creds: &pb::infrastructure::Credentials,
    secrets: &ResolveSecret,
) -> anyhow::Result<Option<Target>> {
    let Some(pool) = default_pool(db) else {
        return Ok(None);
    };
    for mode in [pb::SqlAccessMode::Read, pb::SqlAccessMode::Admin] {
        if let Some(logical) = primary_pool(db, mode) {
            anyhow::ensure!(
                logical.role_rid == pool.role_rid,
                "database {}: primary pools must share a login",
                db.encore_name
            );
        }
    }
    pool_target(server, db, pool, creds, secrets).map(Some)
}

/// How to reach `db` on `server` as the role of its read-only pool, with that
/// pool's limits: `None` when it has none. `server` is the one
/// [`read_only_server`] picks, or the primary.
pub fn read_only_target(
    server: &pb::SqlServer,
    db: &pb::SqlDatabase,
    creds: &pb::infrastructure::Credentials,
    secrets: &ResolveSecret,
) -> anyhow::Result<Option<Target>> {
    read_only_pool(db)
        .map(|pool| pool_target(server, db, pool, creds, secrets))
        .transpose()
}

/// How to reach `db` on `server` as the role of `pool`, with its limits.
pub fn pool_target(
    server: &pb::SqlServer,
    db: &pb::SqlDatabase,
    pool: &pb::SqlConnectionPool,
    creds: &pb::infrastructure::Credentials,
    secrets: &ResolveSecret,
) -> anyhow::Result<Target> {
    let role = creds
        .sql_roles
        .iter()
        .find(|r| r.rid == pool.role_rid)
        .with_context(|| {
            format!(
                "no role found with rid {} for database {}",
                pool.role_rid, db.encore_name
            )
        })?;

    let (host, port) = host_and_port(&server.host)?;

    let auth = match role.auth_method() {
        pb::SqlAuthMethod::Password => Auth::Password(
            role.password
                .as_ref()
                .map(|password| secrets(password).context("failed to resolve password"))
                .transpose()?,
        ),
        pb::SqlAuthMethod::GcpIam => Auth::GcpIam,
    };

    let client_identity = match &role.client_cert_rid {
        Some(rid) => {
            let client_cert = creds
                .client_certs
                .iter()
                .find(|c| c.rid == *rid)
                .with_context(|| {
                    format!(
                        "no client certificate found with rid {} for database {}",
                        rid, db.encore_name
                    )
                })?;
            let key = client_cert
                .key
                .as_ref()
                .context("client certificate has no key")?;
            let key = secrets(key).context("failed to resolve client key")?;
            Some(ClientIdentity {
                cert: client_cert.cert.clone(),
                key,
            })
        }
        None => None,
    };

    let tls = server.tls_config.as_ref().map(|tls| Tls {
        server_ca: tls.server_ca_cert.clone(),
        verify_hostname: !tls.disable_tls_hostname_verification,
        verify_ca: !tls.disable_ca_validation,
        required: tls.require_tls,
        client_identity,
    });

    Ok(Target {
        host,
        port,
        dbname: db.cloud_name.clone(),
        user: role.username.clone(),
        auth,
        tls,
        pool: PoolLimits {
            // Negative limits are as unset as zero ones.
            min_conns: pool.min_connections.max(0) as u32,
            max_conns: pool.max_connections.max(0) as u32,
        },
    })
}

/// A server address's host and port: `host`, `host:port`, an IPv6 address
/// bare or in brackets (`[::1]:5432`), or the directory of a Unix socket. A
/// missing port is the Postgres default.
fn host_and_port(addr: &str) -> anyhow::Result<(String, u16)> {
    let port = |port: &str| port.parse::<u16>().context("invalid port");
    if addr.starts_with('/') {
        return Ok((addr.to_string(), DEFAULT_PORT));
    }
    if let Some(rest) = addr.strip_prefix('[') {
        let (host, rest) = rest
            .split_once(']')
            .context("invalid address: an unclosed '['")?;
        return match rest {
            "" => Ok((host.to_string(), DEFAULT_PORT)),
            _ => {
                let rest = rest
                    .strip_prefix(':')
                    .context("invalid address: expected ':' after ']'")?;
                Ok((host.to_string(), port(rest)?))
            }
        };
    }
    match addr.split_once(':') {
        // More than one colon, unbracketed: a bare IPv6 address.
        Some((_, rest)) if rest.contains(':') => Ok((addr.to_string(), DEFAULT_PORT)),
        Some((host, rest)) => Ok((host.to_string(), port(rest)?)),
        None => Ok((addr.to_string(), DEFAULT_PORT)),
    }
}

#[cfg(feature = "backend")]
impl Backend {
    /// What tokio-postgres dials `target` with.
    pub fn new(target: &Target) -> anyhow::Result<Backend> {
        let mut config = tokio_postgres::Config::new();
        config.host(&target.host);
        if !target.is_unix_socket() {
            config.port(target.port);
        }
        config.user(&target.user);
        match &target.auth {
            Auth::Password(Some(password)) => {
                config.password(password);
            }
            Auth::Password(None) => {}
            Auth::GcpIam => anyhow::bail!(
                "database {:?} is reached with Google Cloud IAM authentication, which only the \
                 infra proxy does",
                target.dbname
            ),
        }
        config.dbname(&target.dbname);
        config.application_name("encore");
        // A Unix socket ignores the keepalives.
        config
            .keepalives(true)
            .keepalives_idle(KEEPALIVE_IDLE)
            .keepalives_interval(KEEPALIVE_INTERVAL)
            .keepalives_retries(KEEPALIVE_RETRIES)
            .connect_timeout(CONNECT_TIMEOUT);

        let tls = match &target.tls {
            Some(tls) => {
                // With a CA to check the server against, or when the config
                // says so, TLS is required; otherwise, it is used when the
                // server offers it.
                config.ssl_mode(if tls.server_ca.is_some() || tls.required {
                    SslMode::Require
                } else {
                    SslMode::Prefer
                });
                tls::client_config(tls)?
            }
            None => {
                config.ssl_mode(SslMode::Disable);
                // Never used: tokio-postgres connects in plain text.
                tls::client_config(&Tls {
                    server_ca: None,
                    verify_hostname: true,
                    verify_ca: true,
                    required: false,
                    client_identity: None,
                })?
            }
        };

        Ok(Backend {
            config,
            tls: postgres_rustls::MakeTlsConnector::new(std::sync::Arc::new(tls)),
        })
    }
}

#[cfg(feature = "backend")]
pub mod tls;

// The tests build backends too.
#[cfg(all(test, feature = "backend"))]
mod tests;
