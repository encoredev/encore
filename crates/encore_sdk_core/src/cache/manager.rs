use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use anyhow::Context;
use bb8_redis::redis;
use redis::{ConnectionAddr, IntoConnectionInfo, RedisConnectionInfo, TlsCertificates};

use crate::cache::client::{Client, ReadOnlyPoolConfig, TestKeys};
use crate::cache::noop::NoopCluster;
use crate::encore::runtime::v1 as pb;
use crate::names::EncoreName;
use crate::resolver::{ResourceKind, ResourceResolver};
use crate::resource_lifecycle::Lifecycle;
use crate::secrets;
use crate::telemetry;

/// Manager manages cache cluster connections.
pub struct Manager {
    lifecycle: Lifecycle,
    clusters: Arc<HashMap<EncoreName, Arc<ClusterImpl>>>,

    /// Clusters resolved lazily through the test/exec orchestration stream,
    /// keyed by `(logical name, instance id)`. In test mode several instances
    /// of one cluster coexist (each isolated by a key prefix); otherwise only
    /// the "default" instance is ever used.
    resolved: RwLock<HashMap<(EncoreName, String), Arc<dyn Cluster>>>,

    /// Set in `encore test` / `encore exec`: resolves cluster instances on
    /// demand.
    resolver: Option<Arc<dyn ResourceResolver>>,

    /// The unique instance id used for name-only (`cluster(name)`) access in
    /// test mode, so this process gets its own isolated key namespace. `None`
    /// outside test mode.
    implicit_instance: Option<String>,

    telemetry: telemetry::Pipeline,
    /// Whether cache spans record the keys operated on.
    capture_keys: bool,
}

/// Configuration for creating a Manager.
pub struct ManagerConfig<'a> {
    pub clusters: Vec<pb::RedisCluster>,
    pub creds: &'a pb::infrastructure::Credentials,
    pub secrets: &'a secrets::Manager,
    pub telemetry: telemetry::Pipeline,
    /// Whether cache spans record the keys operated on: the runtime config's
    /// `capture_cache_keys`.
    pub capture_keys: bool,
    /// Set in test/exec mode to resolve cluster instances lazily; `None`
    /// otherwise.
    pub resolver: Option<Arc<dyn ResourceResolver>>,
    /// How the manager picks its implicit instance id when a resolver is set.
    pub instance_strategy: crate::resolver::InstanceStrategy,
    /// Set in a service of a test session: where the instances of a test's
    /// own data are asked for (see [`crate::test_data`]). What the service
    /// does for a test is then stored under the test's own keys.
    pub test_data: Option<Arc<dyn ResourceResolver>>,
}

impl ManagerConfig<'_> {
    pub fn build(self) -> anyhow::Result<Manager> {
        let lifecycle = Lifecycle::new();
        let clusters = clusters_from_cfg(
            &lifecycle,
            self.clusters,
            self.creds,
            self.secrets,
            self.telemetry.clone(),
            self.capture_keys,
            self.test_data.as_ref(),
        )
        .context("failed to parse Redis clusters")?;

        let implicit_instance = self
            .resolver
            .as_ref()
            .map(|_| self.instance_strategy.implicit_instance());

        Ok(Manager {
            lifecycle,
            clusters: Arc::new(clusters),
            resolved: RwLock::default(),
            resolver: self.resolver,
            implicit_instance,
            telemetry: self.telemetry,
            capture_keys: self.capture_keys,
        })
    }
}

impl Manager {
    pub async fn shutdown(&self) {
        self.lifecycle.shutdown().await;
        self.resolved.write().unwrap().clear();
    }

    /// Returns the cluster for name-only access. In test mode this is this
    /// process's own unique instance; otherwise the configured cluster.
    pub fn cluster(&self, name: &EncoreName) -> Arc<dyn Cluster> {
        let instance = self.implicit_instance.as_deref().unwrap_or("default");
        self.cluster_instance(name, instance)
    }

    /// Returns the given instance of the named cluster, resolving
    /// (provisioning) it via the test/exec-mode resolver on a cache miss.
    ///
    /// Without a resolver an unconfigured cluster is a [`NoopCluster`] that
    /// errors on all operations. Tests get theirs from the daemon, which
    /// serves each its own Redis namespace.
    pub fn cluster_instance(&self, name: &EncoreName, instance_id: &str) -> Arc<dyn Cluster> {
        self.cluster_instance_from(name, instance_id, "")
    }

    /// [`Self::cluster_instance`], for an instance that — if it is provisioned
    /// by this call — starts from what the fixture `fixture` saved for the
    /// cluster rather than empty. An empty `fixture` is none.
    pub fn cluster_instance_from(
        &self,
        name: &EncoreName,
        instance_id: &str,
        fixture: &str,
    ) -> Arc<dyn Cluster> {
        if self.lifecycle.is_closed() {
            return Arc::new(NoopCluster::new(name.clone()));
        }
        if let Some(cluster) = self.clusters.get(name) {
            return cluster.clone();
        }

        let key = (name.clone(), instance_id.to_string());
        if let Some(cluster) = self.resolved.read().unwrap().get(&key) {
            return cluster.clone();
        }

        if let Some(resolver) = &self.resolver {
            // A failed resolution is cached as a noop, like a missing
            // configuration: retrying on every operation would hammer the
            // daemon with requests that already failed once.
            let cluster = self
                .resolve_cluster(resolver.as_ref(), name, instance_id, fixture)
                .unwrap_or_else(|| Arc::new(NoopCluster::new(name.clone())));
            if self.lifecycle.is_closed() {
                return Arc::new(NoopCluster::new(name.clone()));
            }
            self.resolved.write().unwrap().insert(key, cluster.clone());
            return cluster;
        }

        Arc::new(NoopCluster::new(name.clone()))
    }

    /// Releases a cluster instance (test mode): drops it locally and tells the
    /// daemon to release it. A no-op without a resolver.
    pub fn release_instance(&self, name: &EncoreName, instance_id: &str) {
        self.resolved
            .write()
            .unwrap()
            .remove(&(name.clone(), instance_id.to_string()));
        if let Some(resolver) = &self.resolver {
            resolver.release_instance(ResourceKind::CacheCluster, name, instance_id);
        }
    }

    /// Resolves a cluster instance through the orchestration stream and builds
    /// its client from the returned delta: one Redis cluster carrying one
    /// database (with the instance's key prefix), plus the role its pool
    /// references.
    fn resolve_cluster(
        &self,
        resolver: &dyn ResourceResolver,
        name: &EncoreName,
        instance_id: &str,
        fixture: &str,
    ) -> Option<Arc<dyn Cluster>> {
        let delta = resolver
            .create_instance_from(ResourceKind::CacheCluster, name, None, instance_id, fixture)
            .map_err(|e| tracing::error!("failed to resolve cache cluster instance {name}: {e:#}"))
            .ok()?;
        let infra = delta.infra?;
        let creds = infra.credentials.unwrap_or_default();
        let clusters = infra.resources?.redis_clusters;
        // A local delta role's password, if it has one, is embedded plaintext,
        // so an empty secrets manager resolves it.
        let secrets = secrets::Manager::new(vec![], &[]);
        let resolved = clusters_from_cfg(
            &self.lifecycle,
            clusters,
            &creds,
            &secrets,
            self.telemetry.clone(),
            self.capture_keys,
            None,
        )
        .map_err(|e| tracing::error!("failed to parse cache cluster delta for {name}: {e:#}"))
        .ok()?;
        resolved.get(name).cloned().map(|c| c as Arc<dyn Cluster>)
    }
}

/// Trait representing a cache cluster.
pub trait Cluster: Send + Sync {
    /// Returns the name of the cluster.
    fn name(&self) -> &EncoreName;

    /// Creates a new cache client for this cluster.
    fn client(&self) -> anyhow::Result<Client>;
}

/// Implementation of a configured cache cluster.
pub struct ClusterImpl {
    lifecycle: Lifecycle,
    name: EncoreName,
    client: redis::Client,
    key_prefix: Option<String>,
    /// Where each test's keys are, for a cluster of a service of a test
    /// session: its clients do what is done for a test on the test's own.
    test_keys: Option<Arc<TestKeys>>,
    telemetry: telemetry::Pipeline,
    capture_keys: bool,
    min_conns: u32,
    max_conns: u32,
    /// The database's read-only pool, when its runtime config has one: what
    /// its read handles connect through ([`Client::with_access`]).
    read_only_pool: Option<ReadOnlyPoolConfig>,
}

impl ClusterImpl {
    #[allow(clippy::too_many_arguments)]
    fn new(
        lifecycle: Lifecycle,
        name: EncoreName,
        client: redis::Client,
        key_prefix: Option<String>,
        telemetry: telemetry::Pipeline,
        capture_keys: bool,
        min_conns: u32,
        max_conns: u32,
    ) -> Self {
        Self {
            lifecycle,
            name,
            client,
            key_prefix,
            test_keys: None,
            telemetry,
            capture_keys,
            min_conns,
            max_conns,
            read_only_pool: None,
        }
    }
}

impl Cluster for ClusterImpl {
    fn name(&self) -> &EncoreName {
        &self.name
    }

    fn client(&self) -> anyhow::Result<Client> {
        Client::new_managed(
            self.client.clone(),
            &self.name,
            self.key_prefix.clone(),
            self.telemetry.clone(),
            self.capture_keys,
            self.min_conns,
            self.max_conns,
            self.lifecycle.clone(),
        )
        .map(|client| {
            client
                .with_test_keys(self.test_keys.clone())
                .with_read_only_pool(self.read_only_pool.clone())
        })
    }
}

/// Builds cluster configurations from proto config.
fn clusters_from_cfg(
    lifecycle: &Lifecycle,
    clusters: Vec<pb::RedisCluster>,
    creds: &pb::infrastructure::Credentials,
    secrets: &secrets::Manager,
    telemetry: telemetry::Pipeline,
    capture_keys: bool,
    test_data: Option<&Arc<dyn ResourceResolver>>,
) -> anyhow::Result<HashMap<EncoreName, Arc<ClusterImpl>>> {
    let mut result = HashMap::new();

    // Build role lookup
    let roles: HashMap<&str, &pb::RedisRole> = creds
        .redis_roles
        .iter()
        .map(|r| (r.rid.as_str(), r))
        .collect();

    for cluster in clusters {
        // The runtime no longer embeds a Redis server to serve these from.
        if cluster.in_memory {
            tracing::error!(
                "Redis cluster {} is configured as in-memory, which this runtime does not \
                 support; its caches are unavailable",
                cluster.rid
            );
            continue;
        }

        // Get the primary server
        let server = cluster
            .servers
            .iter()
            .find(|s| s.kind() == pb::ServerKind::Primary);

        let Some(server) = server else {
            tracing::warn!(
                "no primary server found for Redis cluster {}, skipping",
                cluster.rid
            );
            continue;
        };
        let read_only_server = read_only_server(&cluster);

        // Process each database in the cluster
        for db in &cluster.databases {
            // Get the read-write pool for this db
            let Some(pool) = db.conn_pools.iter().find(|p| !p.is_readonly) else {
                tracing::warn!(
                    "no read-write pool found for Redis database {}, skipping",
                    db.encore_name
                );
                continue;
            };

            let role = |pool: &pb::RedisConnectionPool| {
                roles.get(pool.role_rid.as_str()).copied().with_context(|| {
                    format!(
                        "no role found with rid {} for Redis database {}",
                        pool.role_rid, db.encore_name
                    )
                })
            };
            let client = build_redis_client(server, db, role(pool)?, secrets)?;

            // Its read-only pool connects as its own role, to a server that
            // serves only reads if the cluster has one.
            let read_only_pool = db
                .conn_pools
                .iter()
                .find(|p| p.is_readonly)
                .map(|ro| -> anyhow::Result<_> {
                    let on = read_only_server.unwrap_or(server);
                    Ok(ReadOnlyPoolConfig {
                        client: build_redis_client(on, db, role(ro)?, secrets).with_context(
                            || format!("Redis database {}: its read-only pool", db.encore_name),
                        )?,
                        min_conns: ro.min_connections as u32,
                        max_conns: ro.max_connections as u32,
                        on_primary: read_only_server.is_none(),
                    })
                })
                .transpose()?;

            let name: EncoreName = db.encore_name.clone().into();
            let mut cluster = ClusterImpl::new(
                lifecycle.clone(),
                name.clone(),
                client,
                db.key_prefix.clone(),
                telemetry.clone(),
                capture_keys,
                pool.min_connections as u32,
                pool.max_connections as u32,
            );
            cluster.test_keys =
                test_data.map(|resolver| Arc::new(TestKeys::new(resolver.clone(), name.clone())));
            cluster.read_only_pool = read_only_pool;
            result.insert(name, Arc::new(cluster));
        }
    }

    Ok(result)
}

/// The server a read-only pool of `cluster` connects to, if it has one that
/// serves only reads: its first read replica, or else its first hot standby.
/// Without either, a read-only pool connects to the primary.
fn read_only_server(cluster: &pb::RedisCluster) -> Option<&pb::RedisServer> {
    let of_kind = |kind| cluster.servers.iter().find(|s| s.kind() == kind);
    of_kind(pb::ServerKind::ReadReplica).or_else(|| of_kind(pb::ServerKind::HotStandby))
}

/// Builds a Redis client with proper TLS configuration.
fn build_redis_client(
    server: &pb::RedisServer,
    db: &pb::RedisDatabase,
    role: &pb::RedisRole,
    secrets: &secrets::Manager,
) -> anyhow::Result<redis::Client> {
    use pb::redis_role::Auth;

    // Parse host and port
    let (host, port) = if server.host.starts_with('/') {
        // Unix socket - use URL-based connection
        let url = build_unix_socket_url(&server.host, db.database_idx, role, secrets)?;
        return redis::Client::open(url).context("failed to create Redis client");
    } else if let Some((h, p)) = server.host.split_once(':') {
        (h.to_string(), p.parse::<u16>().context("invalid port")?)
    } else {
        (server.host.clone(), 6379)
    };

    let (username, password) = match &role.auth {
        Some(Auth::AuthString(secret_data)) => {
            let password = secrets.load(secret_data.clone());
            let password = password
                .get()
                .context("failed to resolve Redis auth string")?;
            let password_str = std::str::from_utf8(password).context("invalid auth string")?;
            // Trim whitespace/newlines that might be in the secret
            let password_str = password_str.trim().to_string();
            (None, Some(password_str))
        }
        Some(Auth::Acl(acl)) => {
            let password = acl
                .password
                .as_ref()
                .context("ACL auth requires password")?;
            let password = secrets.load(password.clone());
            let password = password.get().context("failed to resolve Redis password")?;
            let password_str = std::str::from_utf8(password).context("invalid password")?;
            let password_str = password_str.trim().to_string();
            // If username is empty, treat it as password-only auth (like AuthString)
            let username = if acl.username.is_empty() {
                None
            } else {
                Some(acl.username.clone())
            };
            (username, Some(password_str))
        }
        None => (None, None),
    };

    // Build connection address based on TLS config
    let mut addr = if let Some(tls_config) = &server.tls_config {
        // TLS enabled - check for insecure mode
        let insecure = tls_config.disable_ca_validation;
        ConnectionAddr::TcpTls {
            host,
            port,
            insecure,
            tls_params: None, // TLS params will be set via build_with_tls
        }
    } else {
        // No TLS
        ConnectionAddr::Tcp(host, port)
    };

    // Handle hostname verification separately from CA validation
    if let Some(tls_config) = &server.tls_config
        && tls_config.disable_tls_hostname_verification
    {
        addr.set_danger_accept_invalid_hostnames(true);
    }

    let mut redis_info = RedisConnectionInfo::default().set_db(db.database_idx as i64);
    if let Some(user) = username {
        redis_info = redis_info.set_username(user);
    }
    if let Some(pass) = password {
        redis_info = redis_info.set_password(pass);
    }

    // Build connection info using builder pattern
    let conn_info = addr
        .into_connection_info()
        .context("failed to create connection info")?
        .set_redis_settings(redis_info);

    // Create client with or without TLS certificates
    if let Some(tls_config) = &server.tls_config {
        // Build TLS certificates config
        let root_cert = tls_config
            .server_ca_cert
            .as_ref()
            .map(|cert| cert.as_bytes().to_vec());

        let tls_certs = TlsCertificates {
            client_tls: None, // No client cert support yet
            root_cert,
        };

        redis::Client::build_with_tls(conn_info, tls_certs)
            .context("failed to create Redis client with TLS")
    } else {
        redis::Client::open(conn_info).context("failed to create Redis client")
    }
}

/// Builds a Unix socket connection URL.
fn build_unix_socket_url(
    socket_path: &str,
    db_idx: i32,
    role: &pb::RedisRole,
    secrets: &secrets::Manager,
) -> anyhow::Result<String> {
    use pb::redis_role::Auth;

    // Build auth portion for query string
    let auth_params = match &role.auth {
        Some(Auth::AuthString(secret_data)) => {
            let password = secrets.load(secret_data.clone());
            let password = password
                .get()
                .context("failed to resolve Redis auth string")?;
            let password_str = std::str::from_utf8(password).context("invalid auth string")?;
            format!("&password={}", urlencoding::encode(password_str))
        }
        Some(Auth::Acl(acl)) => {
            let password = acl
                .password
                .as_ref()
                .context("ACL auth requires password")?;
            let password = secrets.load(password.clone());
            let password = password.get().context("failed to resolve Redis password")?;
            let password_str = std::str::from_utf8(password).context("invalid password")?;
            format!(
                "&username={}&password={}",
                urlencoding::encode(&acl.username),
                urlencoding::encode(password_str)
            )
        }
        None => String::new(),
    };

    Ok(format!(
        "redis+unix://{}?db={db_idx}{auth_params}",
        socket_path
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::cache::miniredis::MiniredisServer;
    use crate::resolver::InstanceStrategy;

    /// A resolver standing in for the daemon: returns deltas pointing at an
    /// in-process miniredis, prefixing keys per (instance, cluster) the way
    /// the daemon does, and recording every create call.
    struct FakeResolver {
        host: String,
        calls: Mutex<Vec<(ResourceKind, String, String)>>,
    }

    impl ResourceResolver for FakeResolver {
        fn create_instance(
            &self,
            kind: ResourceKind,
            encore_name: &str,
            _subscription_name: Option<&str>,
            instance_id: &str,
        ) -> anyhow::Result<pb::RuntimeConfig> {
            self.calls.lock().unwrap().push((
                kind,
                encore_name.to_string(),
                instance_id.to_string(),
            ));
            let role_rid = "redis-role:test".to_string();
            Ok(pb::RuntimeConfig {
                infra: Some(pb::Infrastructure {
                    resources: Some(pb::infrastructure::Resources {
                        redis_clusters: vec![pb::RedisCluster {
                            rid: "redis-cluster:test".to_string(),
                            servers: vec![pb::RedisServer {
                                rid: "redis-server:test".to_string(),
                                host: self.host.clone(),
                                kind: pb::ServerKind::Primary as i32,
                                tls_config: None,
                            }],
                            databases: vec![pb::RedisDatabase {
                                rid: format!("redis-db:{encore_name}"),
                                encore_name: encore_name.to_string(),
                                database_idx: 0,
                                key_prefix: Some(format!("{instance_id}/{encore_name}/")),
                                conn_pools: vec![pb::RedisConnectionPool {
                                    is_readonly: false,
                                    role_rid: role_rid.clone(),
                                    min_connections: 0,
                                    max_connections: 0,
                                }],
                            }],
                            in_memory: false,
                        }],
                        ..Default::default()
                    }),
                    credentials: Some(pb::infrastructure::Credentials {
                        redis_roles: vec![pb::RedisRole {
                            rid: role_rid,
                            client_cert_rid: None,
                            auth: None,
                        }],
                        ..Default::default()
                    }),
                }),
                ..Default::default()
            })
        }

        fn release_instance(&self, _kind: ResourceKind, _encore_name: &str, _instance_id: &str) {}
    }

    fn manager_with(resolver: Option<Arc<dyn ResourceResolver>>) -> Manager {
        manager_with_clusters(vec![], resolver)
    }

    fn manager_with_clusters(
        clusters: Vec<pb::RedisCluster>,
        resolver: Option<Arc<dyn ResourceResolver>>,
    ) -> Manager {
        let creds = pb::infrastructure::Credentials::default();
        let secrets = secrets::Manager::new(vec![], &[]);
        ManagerConfig {
            clusters,
            creds: &creds,
            secrets: &secrets,
            telemetry: telemetry::Pipeline::noop(),
            capture_keys: true,
            resolver,
            instance_strategy: InstanceStrategy::UniquePerManager,
            test_data: None,
        }
        .build()
        .expect("build cache manager")
    }

    /// With a resolver installed (test mode), an unconfigured cluster resolves
    /// through the daemon once per (name, instance) — repeated name-only
    /// access reuses the process's implicit instance — and distinct instances
    /// are isolated from each other by their key prefixes.
    #[test]
    fn resolves_cluster_instances_through_the_resolver() {
        let rt = tokio::runtime::Runtime::new().expect("runtime");
        let server = rt.block_on(MiniredisServer::start()).expect("miniredis");

        let fake = Arc::new(FakeResolver {
            host: server.addr().to_string(),
            calls: Mutex::new(Vec::new()),
        });
        let mgr = manager_with(Some(fake.clone()));

        let name = EncoreName::from("sessions".to_string());
        let a = mgr.cluster(&name);
        let _again = mgr.cluster(&name);
        let b = mgr.cluster_instance(&name, "other");

        let calls = fake.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 2, "one resolution per (name, instance)");
        assert!(
            calls
                .iter()
                .all(|(kind, n, _)| *kind == ResourceKind::CacheCluster && n == "sessions")
        );
        assert_ne!(calls[0].2, "other", "implicit instance id expected");
        assert_eq!(calls[1].2, "other");

        // The instances are real, working clusters isolated by prefix.
        rt.block_on(async {
            let ca = a.client().expect("client a");
            let cb = b.client().expect("client b");
            ca.execute(&set("k", "from-a")).await.expect("set");
            assert_eq!(get(&ca, "k").await.as_deref(), Some("from-a"));
            assert_eq!(
                get(&cb, "k").await,
                None,
                "instance b must not see instance a's keys"
            );
        });
    }

    /// Without a resolver an unconfigured cluster has nothing to serve it: the
    /// runtime embeds no Redis server.
    #[test]
    fn an_unconfigured_cluster_without_a_resolver_is_unavailable() {
        let mgr = manager_with(None);
        let cluster = mgr.cluster(&EncoreName::from("anything".to_string()));
        assert!(cluster.client().is_err());
    }

    /// An in-memory cluster, which the runtime used to serve from an embedded
    /// server, is now unavailable rather than a failure to start.
    #[test]
    fn an_in_memory_cluster_is_unavailable() {
        let mgr = manager_with_clusters(
            vec![pb::RedisCluster {
                rid: "redis-cluster:mem".to_string(),
                databases: vec![pb::RedisDatabase {
                    rid: "redis-db:sessions".to_string(),
                    encore_name: "sessions".to_string(),
                    ..Default::default()
                }],
                in_memory: true,
                ..Default::default()
            }],
            None,
        );
        let cluster = mgr.cluster(&EncoreName::from("sessions".to_string()));
        assert!(cluster.client().is_err());
    }

    /// A cluster `sessions` on `primary`, with a read replica at `replica` if
    /// given, whose database has a read-only pool if `read_only_pool`.
    fn manager_on(primary: &str, replica: Option<&str>, read_only_pool: bool) -> Manager {
        let server = |rid: &str, host: &str, kind: pb::ServerKind| pb::RedisServer {
            rid: rid.to_string(),
            host: host.to_string(),
            kind: kind as i32,
            tls_config: None,
        };
        let pool = |is_readonly: bool, role_rid: &str| pb::RedisConnectionPool {
            is_readonly,
            role_rid: role_rid.to_string(),
            min_connections: 0,
            max_connections: 2,
        };
        let mut servers = vec![server("primary", primary, pb::ServerKind::Primary)];
        servers.extend(replica.map(|host| server("replica", host, pb::ServerKind::ReadReplica)));
        let mut conn_pools = vec![pool(false, "writer")];
        if read_only_pool {
            conn_pools.push(pool(true, "reader"));
        }
        let role = |rid: &str| pb::RedisRole {
            rid: rid.to_string(),
            client_cert_rid: None,
            auth: None,
        };
        let creds = pb::infrastructure::Credentials {
            redis_roles: vec![role("writer"), role("reader")],
            ..Default::default()
        };
        let secrets = secrets::Manager::new(vec![], &[]);
        ManagerConfig {
            clusters: vec![pb::RedisCluster {
                rid: "cluster".to_string(),
                servers,
                databases: vec![pb::RedisDatabase {
                    rid: "db".to_string(),
                    encore_name: "sessions".to_string(),
                    database_idx: 0,
                    key_prefix: None,
                    conn_pools,
                }],
                in_memory: false,
            }],
            creds: &creds,
            secrets: &secrets,
            telemetry: telemetry::Pipeline::noop(),
            capture_keys: false,
            resolver: None,
            instance_strategy: InstanceStrategy::UniquePerManager,
            test_data: None,
        }
        .build()
        .expect("manager")
    }

    async fn get(client: &Client, key: &str) -> Option<String> {
        let reply = client
            .execute(&crate::cache::Command::new("get", "GET", false).key(key))
            .await
            .expect("GET");
        match reply {
            redis::Value::BulkString(bytes) => Some(String::from_utf8(bytes).unwrap()),
            redis::Value::Nil => None,
            other => panic!("GET replied {other:?}"),
        }
    }

    fn set(key: &str, value: &str) -> crate::cache::Command {
        crate::cache::Command::new("set", "SET", true)
            .key(key)
            .arg(value)
    }

    /// Read handles read from the read-only pool's server, the replica, and
    /// read-primary ones from the primary; both refuse writes.
    #[test]
    fn a_read_only_pool_on_a_replica_serves_read_handles() {
        use crate::cache::{Access, Error};
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let primary = MiniredisServer::start().await.unwrap();
            let replica = MiniredisServer::start().await.unwrap();
            let mgr = manager_on(
                &primary.addr().to_string(),
                Some(&replica.addr().to_string()),
                true,
            );
            let writer = mgr.cluster(&"sessions".into()).client().unwrap();
            writer.execute(&set("k", "on-primary")).await.unwrap();
            // What a replica would have been sent, set on it directly.
            let on_replica =
                Client::connect("sessions", &format!("redis://{}", replica.addr()), None).unwrap();
            on_replica.execute(&set("k", "on-replica")).await.unwrap();

            let read = writer.with_access(Access::Read).unwrap();
            let read_primary = writer.with_access(Access::ReadPrimary).unwrap();
            assert!(read.is_read_only() && read_primary.is_read_only());
            assert!(!writer.is_read_only());
            assert_eq!(get(&read, "k").await.as_deref(), Some("on-replica"));
            assert_eq!(get(&read_primary, "k").await.as_deref(), Some("on-primary"));
            assert_eq!(get(&writer, "k").await.as_deref(), Some("on-primary"));

            for reader in [&read, &read_primary] {
                let err = reader.execute(&set("k", "x")).await.unwrap_err();
                assert!(
                    matches!(&err.source, Error::Refused(why) if why.contains("can only read")),
                    "{err}"
                );
                let err = reader
                    .execute_all(&[set("k", "x")], true)
                    .await
                    .unwrap_err();
                assert!(matches!(err.source, Error::Refused(_)), "{err}");
                let mut conn = reader.acquire().await.unwrap();
                let err = conn.execute(&set("k", "x")).await.unwrap_err();
                assert!(matches!(err.source, Error::Refused(_)), "{err}");
                let raw = crate::cache::Command::raw("SET").key("k").arg("x");
                assert!(reader.execute(&raw).await.is_err());
            }
            assert_eq!(get(&writer, "k").await.as_deref(), Some("on-primary"));
            assert_eq!(get(&read, "k").await.as_deref(), Some("on-replica"));
            mgr.shutdown().await;
        });
    }

    /// Without a read-only pool every handle is on the primary, the read ones
    /// refusing writes; a replica without one is not read from.
    #[test]
    fn without_a_read_only_pool_read_handles_read_the_primary_read_only() {
        use crate::cache::{Access, Error};
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let primary = MiniredisServer::start().await.unwrap();
            let replica = MiniredisServer::start().await.unwrap();
            let mgr = manager_on(
                &primary.addr().to_string(),
                Some(&replica.addr().to_string()),
                false,
            );
            let writer = mgr.cluster(&"sessions".into()).client().unwrap();
            writer.execute(&set("k", "on-primary")).await.unwrap();
            for access in [Access::Read, Access::ReadPrimary] {
                let reader = writer.with_access(access).unwrap();
                assert_eq!(get(&reader, "k").await.as_deref(), Some("on-primary"));
                let err = reader.execute(&set("k", "x")).await.unwrap_err();
                assert!(matches!(err.source, Error::Refused(_)), "{err}");
            }
            assert_eq!(get(&writer, "k").await.as_deref(), Some("on-primary"));
            mgr.shutdown().await;
        });
    }

    /// A read-only pool on a cluster with no replica is on the primary, and
    /// read-primary handles use it too.
    #[test]
    fn a_read_only_pool_without_a_replica_is_on_the_primary() {
        use crate::cache::Access;
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let primary = MiniredisServer::start().await.unwrap();
            let mgr = manager_on(&primary.addr().to_string(), None, true);
            let writer = mgr.cluster(&"sessions".into()).client().unwrap();
            writer.execute(&set("k", "on-primary")).await.unwrap();
            for access in [Access::Read, Access::ReadPrimary] {
                let reader = writer.with_access(access).unwrap();
                assert_eq!(get(&reader, "k").await.as_deref(), Some("on-primary"));
                assert!(!Arc::ptr_eq(&reader.backend, &writer.backend));
            }
            mgr.shutdown().await;
        });
    }

    #[test]
    fn shutdown_closes_retained_clients_connections_and_subscriptions() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(MiniredisServer::start()).expect("miniredis");
        let addr = server.addr();
        let fake = Arc::new(FakeResolver {
            host: addr.to_string(),
            calls: Mutex::new(Vec::new()),
        });
        let mgr = manager_with(Some(fake));
        let cluster = mgr.cluster(&"test".into());
        rt.block_on(async {
            let client = cluster.client().unwrap();
            client.execute(&set("key", "value")).await.unwrap();
            let cloned = client.clone();
            let mut conn = client.acquire().await.unwrap();
            let mut subscription = client.subscribe(&[b"channel".to_vec()], &[]).await.unwrap();
            let command = crate::cache::Command::new("blocking pop", "BLPOP", true)
                .key("empty")
                .arg("0");
            let blocked = client.execute_blocking(&command);
            tokio::pin!(blocked);
            assert!(futures::poll!(&mut blocked).is_pending());
            tokio::task::yield_now().await;
            mgr.shutdown().await;
            mgr.shutdown().await;
            let get = crate::cache::Command::new("get", "GET", false).key("key");
            assert!(cloned.execute(&get).await.is_err());
            assert!(cluster.client().is_err());
            assert!(
                conn.execute(&crate::cache::Command::new("ping", "PING", false))
                    .await
                    .is_err()
            );
            assert!(blocked.await.is_err());
            assert!(subscription.next().await.is_none());
            server.shutdown().await;
        });
    }
}
