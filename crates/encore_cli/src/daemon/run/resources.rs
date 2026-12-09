//! Infrastructure resources as units in the run graph.
//!
//! Each kind of local infrastructure a run needs is modelled as an
//! [`encore_procmgr`] unit with a custom [`UnitExecutor`], so it participates in
//! a procmgr dependency graph: each database `requires` the shared cluster, and
//! procmgr brings them up in dependency order (and tears them down in reverse).
//! A database is started on demand by the run's database proxy when a service
//! first connects to it (see [`super::state`]), which then pulls in the cluster.
//!
//! Activation results that downstream units need — chiefly the running cluster's
//! connection details and each database's resolved physical name — are published
//! into a shared [`ResourceOutputs`] that the orchestrator reads when it resolves
//! a database backend for the proxy.
//!
//! Scope: this wires up Postgres (via the existing [`InfraManager`]), the local
//! object-storage (GCS) emulator, the local NSQ (pubsub) server, and the local
//! Redis server backing the app's Redis databases, each as its own executor.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use encore_infra_emu::gcs::{
    Autoclass, BucketSettings, Error as GcsError, FileStore, Lifecycle, LifecycleAction,
    LifecycleCondition, LifecycleRule, ObjectRetentionConfig, Options, RetentionPolicy, Server,
    Store,
};
use encore_infra_emu::nsq;
use encore_infra_emu::redis;
use encore_lib::metapb;
use encore_lib::settings::ResourceBindings;
use encore_parser::AppProto;
use encore_procmgr::{ExecError, Running, StartContext, Unit, UnitExecutor, UnitName};

use crate::daemon::pb::{
    RunInfraChild, RunInfraKind, RunInfraState, RunMessage, RunUnitState, run_message,
};
use crate::daemon::trace::TraceStore;

use super::proc::stamped;
use super::runtime_config::SqlDatabaseConn;
use crate::daemon::infra::clickhouse;
use crate::daemon::infra::postgres::claims::AccessClaim;
use crate::daemon::infra::postgres::roles::DatabaseRoles;
use crate::daemon::infra::postgres::setup::{
    Migrations, ahead_of_migrations, drop_database_force, migrations_for,
};
use crate::daemon::infra::postgres::{ClusterId, CreateParams, DatabaseSetup, cloud_database_name};
use crate::daemon::infra::redis::RedisServers;
use crate::daemon::infra::{InfraManager, pubsub};

/// The unit name of the shared local Postgres cluster.
pub const SQL_CLUSTER_UNIT: &str = "infra:sql-cluster";

/// The unit name of the local object-storage (GCS) emulator.
pub const OBJECTS_UNIT: &str = "infra:objects";

/// The unit name of the local NSQ (pubsub) server.
pub const PUBSUB_UNIT: &str = "infra:pubsub";

/// The unit name of the local Redis server backing the app's Redis databases.
pub const CACHE_UNIT: &str = "infra:cache";

/// The unit name of the local telemetry receiver.
pub const TRACE_UNIT: &str = "trace:collector";

/// The unit name of the app's local ClickHouse server.
pub const CLICKHOUSE_UNIT: &str = "infra:clickhouse";

/// The unit name of the ClickHouse database `db` on the app's server.
pub fn clickhouse_unit_name(db: &str) -> String {
    format!("infra:clickhouse-db:{db}")
}

/// The unit name of the database `db` within the shared cluster.
pub fn database_unit_name(db: &str) -> String {
    format!("infra:db:{db}")
}

/// Connection details of the shared local Postgres cluster, resolved once it is
/// running.
#[derive(Debug, Clone)]
pub struct SqlClusterOutput {
    /// The host to connect to: `host`, `host:port`, or a unix socket path.
    pub host: String,
    /// The cluster superuser's username.
    pub superuser_username: String,
    /// The cluster superuser's password.
    pub superuser_password: String,
    /// The maintenance database to connect to when creating databases.
    pub root_database: String,
    /// Whether the cluster is reached over TLS.
    pub tls: bool,
}

/// The running object-storage emulator's endpoint, resolved once its unit is
/// active.
#[derive(Debug, Clone)]
pub struct ObjectStorageOutput {
    /// The base endpoint the GCS-compatible emulator serves on, e.g.
    /// `http://127.0.0.1:54321`.
    pub endpoint: String,
    /// The base URL public buckets are reachable at. The emulator serves public
    /// objects from its own endpoint, so this is the endpoint itself.
    pub public_base_url: String,
    /// The directory the emulator keeps its buckets in, each a directory of
    /// its own (see `encore_infra_emu::gcs`).
    pub data_dir: PathBuf,
}

/// The running NSQ (pubsub) server's address, resolved once its unit is active.
#[derive(Debug, Clone)]
pub struct PubSubOutput {
    /// The `host:port` the NSQ daemon serves its TCP protocol on, e.g.
    /// `127.0.0.1:54321`.
    pub host: String,
}

/// The running local Redis server's address, resolved once its unit is active,
/// and the app's Redis databases mounted on it.
#[derive(Debug, Clone)]
pub struct CacheOutput {
    /// The `host:port` the Redis server listens on, e.g. `127.0.0.1:54321`.
    pub host: String,
    /// The logical database each of the app's Redis databases is mounted as,
    /// by name. The server hands the numbers out, and keeps each for as long as
    /// it runs (see `encore_infra_emu::redis`).
    pub databases: BTreeMap<String, i32>,
}

/// The local telemetry receiver, resolved once its unit is active.
#[derive(Debug, Clone)]
pub struct TelemetryReceiverOutput {
    /// The receiver's OTLP/gRPC endpoint, `http://127.0.0.1:<port>`.
    pub endpoint: String,
    /// The store the receiver delivers to.
    pub store: TraceStore,
}

/// Activation outputs published by infrastructure units for the orchestrator to
/// consume when building runtime configs. Shared (behind a mutex) between the
/// executors and the orchestrator; held only for brief, await-free critical
/// sections.
#[derive(Debug, Default)]
pub struct ResourceOutputs {
    /// The running SQL cluster's connection details, once its unit has activated.
    pub sql_cluster: Option<SqlClusterOutput>,
    /// Resolved per-database connections, keyed by encore database name, once
    /// each database unit has activated.
    pub sql_databases: BTreeMap<String, SqlDatabaseConn>,
    /// The run's claim on its cluster's roles: which services use which
    /// databases, as the latest parse says. A database unit grants the
    /// services' roles the union of every claim on the cluster as it
    /// activates. Kept current by the run.
    pub sql_access: Option<Arc<AccessClaim>>,
    /// The object-storage emulator's endpoint, once its unit has activated.
    pub objects: Option<ObjectStorageOutput>,
    /// The NSQ (pubsub) server's address, once its unit has activated.
    pub pubsub: Option<PubSubOutput>,
    /// The namespace's broker, which the NSQ server serves, while it does.
    pub pubsub_nsqd: Option<Arc<nsq::Nsqd>>,
    /// The local Redis server's address, once its unit has activated.
    pub cache: Option<CacheOutput>,
    /// A handle for looking at what the local Redis server holds, while it
    /// runs.
    pub redis: Option<redis::Handle>,
    /// The local telemetry receiver's endpoints, once its unit has activated.
    pub trace: Option<TelemetryReceiverOutput>,
    /// The app's ClickHouse server, once its unit has activated.
    pub clickhouse: Option<clickhouse::Server>,
    /// Which server that is, for its database units to keep a fork of it
    /// from coming while they change a database
    /// ([`changing`](clickhouse::servers::ClickHouseServers::changing)).
    pub clickhouse_id: Option<ClusterId>,
    /// The URL of the session's ClickHouse proxy, once it listens.
    pub clickhouse_proxy: Option<String>,
    /// The ClickHouse databases whose units have activated: created, their
    /// roles granted, and migrated.
    pub clickhouse_databases: BTreeSet<String>,
    /// The run's claim on its ClickHouse server's roles, as
    /// [`sql_access`](Self::sql_access) is on its cluster's.
    pub clickhouse_access: Option<Arc<AccessClaim>>,
    /// What the units have found that the developer should be told, for the
    /// run to say as each activates (see `run::state::forward_events`).
    pub warnings: Vec<String>,
}

/// A handle to the shared resource outputs.
pub type SharedOutputs = Arc<Mutex<ResourceOutputs>>;

/// Creates an empty shared outputs handle.
pub fn shared_outputs() -> SharedOutputs {
    Arc::new(Mutex::new(ResourceOutputs::default()))
}

/// The executor for the shared local Postgres cluster unit. Activation ensures
/// the cluster is running (via the [`InfraManager`]) and records its connection
/// details into the shared outputs. Deactivation is a no-op: the local run
/// cluster persists across runs, matching the Go daemon.
#[derive(Clone)]
pub struct SqlClusterExec {
    infra: InfraManager,
    cluster_id: ClusterId,
    outputs: SharedOutputs,
}

impl std::fmt::Debug for SqlClusterExec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `InfraManager` is not `Debug`; identify the unit by its cluster instead.
        f.debug_struct("SqlClusterExec")
            .field("cluster_id", &self.cluster_id)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl UnitExecutor for SqlClusterExec {
    async fn start(&self, cx: StartContext<'_>) -> Result<Running, ExecError> {
        let params = CreateParams::new(self.cluster_id.clone());
        let status = self
            .infra
            .ensure_postgres_cluster(&params)
            .await
            .map_err(|e| ExecError::with_source("failed to ensure local Postgres cluster", e))?;
        let config = status
            .config
            .ok_or_else(|| ExecError::new("local Postgres cluster is not running"))?;

        {
            let mut out = self.outputs.lock().unwrap();
            out.sql_cluster = Some(SqlClusterOutput {
                host: config.host,
                superuser_username: config.superuser.username,
                superuser_password: config.superuser.password,
                root_database: config.root_database,
                tls: config.tls,
            });
        }

        // The local Run cluster is deliberately left running for the next run.
        Ok(Running::resource_with(cx.incarnation, || async {}))
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// The executor for a single SQL database unit. It depends on the cluster unit,
/// so by the time it activates the cluster's connection details are available; it
/// creates the physical database (if missing) and records the database's
/// connection into the shared outputs for the runtime config.
#[derive(Clone)]
pub struct SqlDatabaseExec {
    db_name: String,
    cluster_id: ClusterId,
    /// The database's on-disk migrations directory, if it declares one.
    migrations: Option<Migrations>,
    /// Whether the run starts from an empty, migrated database, whatever an
    /// earlier run left of this name: a test session's does.
    fresh: bool,
    infra: InfraManager,
    outputs: SharedOutputs,
}

impl std::fmt::Debug for SqlDatabaseExec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // `InfraManager` is not `Debug`; identify the unit by its database.
        f.debug_struct("SqlDatabaseExec")
            .field("db_name", &self.db_name)
            .finish_non_exhaustive()
    }
}

impl SqlDatabaseExec {
    /// What to tell the developer of a database in a forked namespace that
    /// its parent migrated past this checkout's migrations: the schema is not
    /// the one its code expects. A database not in a fork is the developer's
    /// own doing, and left be.
    async fn schema_skew(&self, setup: &DatabaseSetup<'_>) -> Option<String> {
        let parent = crate::daemon::namespaces::installed()?.parent(&self.cluster_id)?;
        let (recorded, latest) = match ahead_of_migrations(setup).await {
            Ok(ahead) => ahead?,
            Err(err) => {
                tracing::debug!(database = %self.db_name, error = %err, "could not compare the database's schema with its migrations");
                return None;
            }
        };
        let newest = match latest {
            Some(latest) => format!("its newest migration is {latest}"),
            None => "it has no migrations".to_string(),
        };
        Some(format!(
            "warning: database {} is at migration {recorded}, which does not exist in this \
             checkout ({newest}). Infra namespace `{}` was forked from `{parent}`, whose code \
             migrated it further. Run `encore namespace fork <parent> --replace` from a \
             namespace with a matching schema, or `encore namespace empty` to reset it.",
            self.db_name, self.cluster_id.namespace,
        ))
    }
}

#[async_trait]
impl UnitExecutor for SqlDatabaseExec {
    async fn start(&self, cx: StartContext<'_>) -> Result<Running, ExecError> {
        // The cluster unit is a required dependency, so it has already activated
        // and published its connection details.
        let cluster = {
            let out = self.outputs.lock().unwrap();
            out.sql_cluster.clone()
        };
        let cluster = cluster.ok_or_else(|| {
            ExecError::new(format!(
                "database {} cannot start: the SQL cluster is not available",
                self.db_name
            ))
        })?;

        // The physical ("cloud") database name. On an isolating driver (Docker)
        // it's just the Encore name; on a shared one (external) it's suffixed
        // with the (app, namespace) so databases don't collide on one server.
        let cloud_name = cloud_database_name(
            self.infra.postgres().meta(),
            &self.cluster_id,
            &self.db_name,
        );

        // Create the physical database if it does not exist, then apply any
        // pending migrations from its on-disk migrations directory. Where the
        // daemon keeps roles, the database is its roles', and each service's
        // role is granted what the service uses of it.
        let roles = DatabaseRoles::for_driver(self.infra.postgres().meta(), &self.db_name);
        let grants = roles.is_some();
        let setup = DatabaseSetup {
            host: &cluster.host,
            superuser_username: &cluster.superuser_username,
            superuser_password: &cluster.superuser_password,
            root_database: &cluster.root_database,
            tls: cluster.tls,
            cloud_name: &cloud_name,
            migrations: self.migrations.as_ref(),
            roles,
        };
        // A run that starts fresh drops what an earlier one left, the first
        // time it starts the database: after that the data is its own.
        let provisioned = self
            .outputs
            .lock()
            .unwrap()
            .sql_databases
            .contains_key(&self.db_name);
        if self.fresh && !provisioned {
            drop_database_force(&setup)
                .await
                .map_err(|e| ExecError::with_source(format!("database {}", self.db_name), e))?;
        }
        self.infra
            .provision_database(&setup)
            .await
            .map_err(|e| ExecError::with_source(format!("database {}", self.db_name), e))?;
        let claim = self.outputs.lock().unwrap().sql_access.clone();
        if let Some(claim) = claim.filter(|_| grants) {
            let grant = claim.union().await;
            self.infra
                .grant_services(&setup, &grant.access)
                .await
                .map_err(|e| ExecError::with_source(format!("database {}", self.db_name), e))?;
        }
        // A fresh database is at its own migrations, never a parent's.
        if !self.fresh
            && let Some(warning) = self.schema_skew(&setup).await
        {
            self.outputs.lock().unwrap().warnings.push(warning);
        }

        let conn = SqlDatabaseConn {
            encore_name: self.db_name.clone(),
            cloud_name,
            username: cluster.superuser_username,
            password: cluster.superuser_password,
        };
        {
            let mut out = self.outputs.lock().unwrap();
            out.sql_databases.insert(self.db_name.clone(), conn);
        }

        Ok(Running::resource_with(cx.incarnation, || async {}))
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// The executor for the app's local ClickHouse server unit. Activation makes
/// sure the server runs (see [`clickhouse::servers`]) and publishes how to
/// reach it. The server is not the unit's: it is stopped once nothing has
/// used it for a while, whoever started it.
#[derive(Clone)]
pub struct ClickHouseServerExec {
    driver: Arc<dyn clickhouse::Driver>,
    cluster_id: ClusterId,
    outputs: SharedOutputs,
}

impl std::fmt::Debug for ClickHouseServerExec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClickHouseServerExec")
            .field("cluster_id", &self.cluster_id)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl UnitExecutor for ClickHouseServerExec {
    async fn start(&self, cx: StartContext<'_>) -> Result<Running, ExecError> {
        let server = clickhouse::servers::ClickHouseServers::global()
            .ensure(&self.cluster_id, &self.driver)
            .await
            .map_err(|e| ExecError::with_source("failed to start ClickHouse server", e))?;
        {
            let mut out = self.outputs.lock().unwrap();
            out.clickhouse = Some(server);
            out.clickhouse_id = Some(self.cluster_id.clone());
        }
        Ok(Running::resource_with(cx.incarnation, || async {}))
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// The executor for one ClickHouse database's unit. It requires the server's
/// unit; it creates the database, makes the server's roles and users what
/// every claim on them says, and migrates it.
#[derive(Clone, Debug)]
pub struct ClickHouseDatabaseExec {
    db_name: String,
    migrations: Option<Migrations>,
    /// Whether the run starts from an empty, migrated database, as a test
    /// session's does.
    fresh: bool,
    outputs: SharedOutputs,
}

#[async_trait]
impl UnitExecutor for ClickHouseDatabaseExec {
    async fn start(&self, cx: StartContext<'_>) -> Result<Running, ExecError> {
        let (server, id, provisioned, claim) = {
            let out = self.outputs.lock().unwrap();
            (
                out.clickhouse.clone(),
                out.clickhouse_id.clone(),
                out.clickhouse_databases.contains(&self.db_name),
                out.clickhouse_access.clone(),
            )
        };
        let server = server.ok_or_else(|| {
            ExecError::new(format!(
                "ClickHouse database {} cannot start: ClickHouse server is not available",
                self.db_name
            ))
        })?;
        let failed = |e| ExecError::with_source(format!("ClickHouse database {}", self.db_name), e);
        let db = clickhouse::setup::Database {
            server: &server,
            encore_name: &self.db_name,
            cloud_name: &self.db_name,
            migrations: self.migrations.as_ref(),
        };
        let _changing = match &id {
            Some(id) => Some(
                clickhouse::servers::ClickHouseServers::global()
                    .changing(id)
                    .await,
            ),
            None => None,
        };
        let _database = clickhouse::setup::lock_database(&server, &self.db_name).await;
        if self.fresh && !provisioned {
            clickhouse::setup::drop_database(&server, &self.db_name)
                .await
                .map_err(failed)?;
        }
        if let Some(claim) = claim {
            let grant = claim.union().await;
            clickhouse::setup::grant_services(&server, &grant.access)
                .await
                .map_err(failed)?;
        }
        clickhouse::setup::provision(&db).await.map_err(failed)?;
        self.outputs
            .lock()
            .unwrap()
            .clickhouse_databases
            .insert(self.db_name.clone());
        Ok(Running::resource_with(cx.incarnation, || async {}))
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Builds the unit of the app's ClickHouse server.
pub fn build_clickhouse_unit(
    driver: Arc<dyn clickhouse::Driver>,
    cluster_id: ClusterId,
    outputs: SharedOutputs,
) -> Unit {
    Unit::with_exec(
        UnitName::from(CLICKHOUSE_UNIT),
        Arc::new(ClickHouseServerExec {
            driver,
            cluster_id,
            outputs,
        }),
    )
}

/// Builds the unit of ClickHouse database `db_name`, which requires the
/// server's.
pub fn build_clickhouse_database_unit(
    db_name: &str,
    migrations: Option<Migrations>,
    fresh: bool,
    outputs: SharedOutputs,
) -> Unit {
    let mut unit = Unit::with_exec(
        UnitName::from(clickhouse_unit_name(db_name).as_str()),
        Arc::new(ClickHouseDatabaseExec {
            db_name: db_name.to_string(),
            migrations,
            fresh,
            outputs,
        }),
    );
    unit.dependencies
        .requires
        .insert(UnitName::from(CLICKHOUSE_UNIT));
    unit
}

/// The executor for the local object-storage (GCS) emulator unit. Activation
/// starts an in-process emulator backed by an on-disk store under the run's
/// per-`(app, namespace)` data directory and publishes its endpoint into the
/// shared outputs. Unlike the Postgres cluster (an external process left
/// running), the emulator is in-process and tied to the run, so deactivation
/// shuts it down.
#[derive(Debug)]
pub struct ObjectStorageExec {
    data_dir: PathBuf,
    outputs: SharedOutputs,
}

/// How often a run's emulator applies its buckets' lifecycle rules, after it
/// does once as it starts.
const LIFECYCLE_SWEEP_EVERY: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Starts the in-process object-storage (GCS) emulator persisting to `data_dir`.
///
/// Shared by the run's [`ObjectStorageExec`], `encore exec` and `encore test`
/// test mode so they start the emulator identically. With `sweep`, it applies
/// the buckets' lifecycle rules as it starts and then hourly, as a run's
/// does; test buckets are not swept. Callers own the returned [`Server`] and
/// shut it down when done.
pub async fn start_objects_emulator(data_dir: PathBuf, sweep: bool) -> Result<Server, GcsError> {
    let store: Arc<dyn Store> = Arc::new(FileStore::new(data_dir));
    Server::start(Options {
        store: Some(store),
        verbose: false,
        lifecycle_sweep: sweep.then_some(LIFECYCLE_SWEEP_EVERY),
    })
    .await
}

/// Configures each of `buckets` (name, settings) in the object store at
/// `data_dir` as it is declared: whether it keeps versions, its class, its
/// lifecycle rules and its retention. The settings replace what the bucket
/// had (a bucket no longer versioned keeps what it kept). The emulator reads
/// a bucket's settings as it writes, so this holds for one that runs, too.
pub(crate) async fn apply_bucket_settings(
    data_dir: PathBuf,
    buckets: &[(String, BucketSettings)],
) -> Result<(), GcsError> {
    let store = FileStore::new(data_dir);
    for (bucket, settings) in buckets {
        store.set_bucket_settings(bucket, settings.clone()).await?;
    }
    Ok(())
}

/// The local emulator's settings for the bucket `bucket` declares: its
/// versioning, its class (`auto` as Autoclass), its retention, and its
/// lifecycle rules as Cloud Storage's, one GCS rule per action:
///
/// | Encore | GCS |
/// |---|---|
/// | `prefix` | `matchesPrefix` |
/// | `moveToInfrequentAfterDays: N` | `SetStorageClass: NEARLINE` if `age: N`, `isLive: true` |
/// | `moveToColdAfterDays: N` | `SetStorageClass: COLDLINE` if `age: N`, `isLive: true` |
/// | `deleteAfterDays: N` | `Delete` if `age: N`, `isLive: true` |
/// | `deleteNoncurrentAfterDays: N` | `Delete` if `daysSinceNoncurrentTime: N`, `isLive: false` |
/// | `keepNoncurrentVersions: N` | `numNewerVersions: N + 1` on that rule, or on its own `Delete` |
pub(crate) fn bucket_settings(bucket: &metapb::Bucket) -> BucketSettings {
    use metapb::bucket::StorageClass as Class;
    let class = Class::try_from(bucket.storage_class).unwrap_or(Class::Standard);
    let mut rules = Vec::new();
    for declared in &bucket.lifecycle {
        let prefixes: Vec<String> = declared.prefix.iter().cloned().collect();
        let live = |age: u32| LifecycleCondition {
            age: Some(age.into()),
            is_live: Some(true),
            matches_prefix: prefixes.clone(),
            ..Default::default()
        };
        let rule = |kind: &str, class: &str, condition| LifecycleRule {
            action: LifecycleAction {
                kind: kind.to_string(),
                storage_class: class.to_string(),
            },
            condition,
        };
        if let Some(days) = declared.move_to_infrequent_after_days {
            rules.push(rule("SetStorageClass", "NEARLINE", live(days)));
        }
        if let Some(days) = declared.move_to_cold_after_days {
            rules.push(rule("SetStorageClass", "COLDLINE", live(days)));
        }
        if let Some(days) = declared.delete_after_days {
            rules.push(rule("Delete", "", live(days)));
        }
        let noncurrent_days = declared.delete_noncurrent_after_days;
        let keep = declared.keep_noncurrent_versions;
        if noncurrent_days.is_some() || keep.is_some() {
            rules.push(rule(
                "Delete",
                "",
                LifecycleCondition {
                    is_live: Some(false),
                    days_since_noncurrent_time: noncurrent_days.map(i64::from),
                    num_newer_versions: keep.map(|n| i64::from(n) + 1),
                    matches_prefix: prefixes.clone(),
                    ..Default::default()
                },
            ));
        }
    }
    BucketSettings {
        versioning: Some(bucket.versioned),
        storage_class: match class {
            Class::Infrequent => "NEARLINE",
            Class::Cold => "COLDLINE",
            Class::Standard | Class::Auto => "STANDARD",
        }
        .to_string(),
        lifecycle: (!rules.is_empty()).then_some(Lifecycle { rule: rules }),
        retention_policy: bucket.retention_days.map(|days| RetentionPolicy {
            retention_period: i64::from(days) * 24 * 60 * 60,
            ..Default::default()
        }),
        object_retention: bucket.object_retention.then(ObjectRetentionConfig::enabled),
        autoclass: (class == Class::Auto).then(|| Autoclass {
            enabled: true,
            terminal_storage_class: "ARCHIVE".to_string(),
        }),
    }
}

/// Starts an NSQ (pubsub) server with a broker of its own, kept in memory,
/// and pre-creates the given `(cloud topic, cloud channel)` pairs (names
/// already mapped through [`ensure_valid_nsq_name`]). What `encore test` and
/// `encore exec` use: nothing they publish outlives them. It reads messages
/// as a namespace's broker does, which is how it knows their ordering keys.
pub async fn start_pubsub_server(channels: &[(String, String)]) -> Result<nsq::Server, nsq::Error> {
    let server = nsq::Server::start(nsq::Options {
        describe: Some(Arc::new(crate::daemon::infra::pubsub::describe)),
        ..Default::default()
    })
    .await?;
    for (topic, channel) in channels {
        server.nsqd().create_channel(topic, channel);
    }
    Ok(server)
}

#[async_trait]
impl UnitExecutor for ObjectStorageExec {
    async fn start(&self, cx: StartContext<'_>) -> Result<Running, ExecError> {
        let server = start_objects_emulator(self.data_dir.clone(), true)
            .await
            .map_err(|e| ExecError::with_source("failed to start object storage emulator", e))?;

        let endpoint = server.endpoint();
        {
            let mut out = self.outputs.lock().unwrap();
            out.objects = Some(ObjectStorageOutput {
                endpoint: endpoint.clone(),
                public_base_url: format!("{endpoint}/objects"),
                data_dir: self.data_dir.clone(),
            });
        }

        // The emulator lives for the run; the deactivation owns the server and
        // shuts it down when the unit stops.
        Ok(Running::resource_with(cx.incarnation, move || async move {
            server.shutdown().await;
        }))
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// The per-`(app, namespace)` directory the object-storage emulator persists to,
/// mirroring the Go daemon's `~/.cache/encore/objects/<namespace>`.
///
/// Shared with the `objects` commands so they read and write the same on-disk
/// store the run's emulator serves, whether or not a run is active.
///
/// The app's key and the namespace are directory names (see
/// [`data_dir_name`](super::namespace::data_dir_name)): one that is not a
/// plain name gets a directory of its own, rather than another's or one
/// somewhere else.
pub(crate) fn objects_data_dir(cluster_id: &ClusterId) -> PathBuf {
    use super::namespace::data_dir_name;
    encore_lib::paths::cache_dir()
        .unwrap_or_else(|| std::env::temp_dir().join("encore"))
        .join("objects")
        .join(data_dir_name(&cluster_id.name))
        .join(data_dir_name(&cluster_id.namespace))
}

/// Like [`objects_data_dir`] but segmented by cluster type, so an `encore test`
/// run's object store never shares on-disk data with an `encore run`'s (even if
/// they somehow resolved to the same name/namespace). Used by test mode.
pub(crate) fn objects_data_dir_for(cluster_id: &ClusterId) -> PathBuf {
    objects_data_dir(cluster_id).join(cluster_id.typ.as_str())
}

/// Builds the object-storage emulator unit, persisting to `data_dir`.
pub fn build_objects_unit(data_dir: PathBuf, outputs: SharedOutputs) -> Unit {
    Unit::with_exec(
        UnitName::from(OBJECTS_UNIT),
        Arc::new(ObjectStorageExec { data_dir, outputs }),
    )
}

/// The executor for the NSQ (pubsub) server unit. The broker it serves is the
/// namespace's, kept on disk and open for as long as the daemon runs (see
/// [`infra::pubsub`](crate::daemon::infra::pubsub)); the server is the
/// session's. Activation opens the broker if need be, creates a channel for
/// each declared subscription (so that messages published before a consumer
/// connects are kept for it) with the subscription's retry policy and
/// retention, serves the broker on a port of its own, and publishes that
/// address into the shared outputs. It then passes what the broker reports to
/// the session, starting with the channels left with messages waiting.
/// Deactivation stops serving; the broker and its messages stay.
///
/// This replaces the embedded `nsqd` the Go daemon ran for local pubsub.
pub struct PubSubExec {
    /// Where the namespace's broker is kept.
    dir: PathBuf,
    /// The app's subscriptions, by their NSQ names.
    subscriptions: Vec<pubsub::Subscription>,
    outputs: SharedOutputs,
    /// Told of everything the broker reports while the session serves it,
    /// in order: how the run starts a subscriber that isn't running when a
    /// message waits for it, and shows each delivery.
    on_event: Option<BrokerSink>,
}

/// Where a session's broker events go: each is handed over in turn, the next
/// once the last has been taken.
pub type BrokerSink = Arc<
    dyn Fn(nsq::Event) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        + Send
        + Sync,
>;

impl std::fmt::Debug for PubSubExec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PubSubExec")
            .field("dir", &self.dir)
            .field("subscriptions", &self.subscriptions)
            .field("observed", &self.on_event.is_some())
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl UnitExecutor for PubSubExec {
    async fn start(&self, cx: StartContext<'_>) -> Result<Running, ExecError> {
        let broker = pubsub::broker(&self.dir)
            .await
            .map_err(|e| ExecError::with_source("failed to open Pub/Sub broker", e))?;
        pubsub::configure(broker.nsqd(), &self.subscriptions).await;
        let server = nsq::Server::serve("127.0.0.1:0", broker.nsqd().clone())
            .await
            .map_err(|e| ExecError::with_source("failed to start NSQ server", e))?;

        // Listen first, then look: nothing reported in between is missed.
        let listener = self.on_event.clone().map(|on_event| {
            let mut events = broker.subscribe();
            let nsqd = broker.nsqd().clone();
            tokio::spawn(async move {
                // What was left waiting, by an earlier session or while none
                // was open, needs its subscribers now.
                for channel in nsqd.channels().await {
                    if !channel.is_paused() && channel.waiting > 0 && channel.consumers == 0 {
                        on_event(nsq::Event::Waiting {
                            topic: channel.topic,
                            channel: channel.channel,
                        })
                        .await;
                    }
                }
                loop {
                    match events.recv().await {
                        Ok(event) => on_event(event).await,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            })
        });

        {
            let mut out = self.outputs.lock().unwrap();
            out.pubsub = Some(PubSubOutput {
                host: server.endpoint(),
            });
            out.pubsub_nsqd = Some(broker.nsqd().clone());
        }

        // The server lives for the session; the deactivation owns it and
        // shuts it down when the unit stops. The broker stays open.
        Ok(Running::resource_with(cx.incarnation, move || async move {
            if let Some(listener) = listener {
                listener.abort();
            }
            server.shutdown().await;
        }))
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Builds the NSQ (pubsub) server unit, serving the broker kept in `dir`
/// with a channel for each of `subscriptions`.
pub fn build_pubsub_unit(
    dir: PathBuf,
    subscriptions: Vec<pubsub::Subscription>,
    outputs: SharedOutputs,
    on_event: Option<BrokerSink>,
) -> Unit {
    Unit::with_exec(
        UnitName::from(PUBSUB_UNIT),
        Arc::new(PubSubExec {
            dir,
            subscriptions,
            outputs,
            on_event,
        }),
    )
}

/// The executor for the local Redis server unit. Like the other emulators it
/// runs in-process: activation claims the server and publishes its address
/// into the shared outputs; deactivation releases it. Like the object-storage
/// emulator it keeps its data on disk, per `(app, namespace)` (see
/// [`redis_data_dir`]), so a run starts from what the last one stored.
///
/// Unlike the other emulators, the server is not the run's own: every run of
/// the app in the namespace shares one, which the last of them to stop stops
/// (see [`RedisServers`](crate::daemon::infra::redis::RedisServers)).
///
/// One server serves every Redis database the app declares — the runtime
/// config gives each its own logical database on it (see
/// `runtime_config::redis_config`). This replaces the `miniredis-encore` binary
/// the Go daemon ran.
#[derive(Debug)]
pub struct CacheExec {
    outputs: SharedOutputs,
    /// Where the server keeps its data.
    data_dir: PathBuf,
    /// The app's Redis databases to mount, each with whether it is persistent
    /// (see [`runtime_config::redis_databases`](super::runtime_config::redis_databases)).
    databases: Vec<(String, bool)>,
    /// What the server's data may take up, in bytes, if it starts it; `None`
    /// for no limit.
    max_memory: Option<u64>,
}

#[async_trait]
impl UnitExecutor for CacheExec {
    async fn start(&self, cx: StartContext<'_>) -> Result<Running, ExecError> {
        let hold = RedisServers::global()
            .acquire(self.data_dir.clone(), self.max_memory)
            .await
            .map_err(|e| ExecError::with_source("failed to start Redis server", e))?;
        let databases = mount_databases(&hold.handle(), &self.databases);

        {
            let mut out = self.outputs.lock().unwrap();
            out.cache = Some(CacheOutput {
                host: hold.endpoint().to_owned(),
                databases,
            });
            out.redis = Some(hold.handle());
        }

        // The run holds the server for as long as the unit runs; the
        // deactivation owns the hold and releases it when the unit stops.
        let outputs = self.outputs.clone();
        Ok(Running::resource_with(cx.incarnation, move || async move {
            outputs.lock().unwrap().redis = None;
            hold.release().await;
        }))
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// The per-`(app, namespace)` directory the local Redis server keeps its data
/// in, beside the object-storage emulator's (see [`objects_data_dir`]).
pub(crate) fn redis_data_dir(cluster_id: &ClusterId) -> PathBuf {
    use super::namespace::data_dir_name;
    encore_lib::paths::cache_dir()
        .unwrap_or_else(|| std::env::temp_dir().join("encore"))
        .join("redis")
        .join(data_dir_name(&cluster_id.name))
        .join(data_dir_name(&cluster_id.namespace))
}

/// Mounts each of `databases` — names, each with whether it is persistent — on
/// the server `handle` reaches, returning the logical database each is.
pub(crate) fn mount_databases(
    handle: &redis::Handle,
    databases: &[(String, bool)],
) -> BTreeMap<String, i32> {
    databases
        .iter()
        .map(|(name, persistent)| (name.clone(), handle.mount(name, *persistent) as i32))
        .collect()
}

/// Builds the local Redis server unit, keeping its data in `data_dir` and
/// mounting `databases` on it: the app's Redis databases, each with whether it
/// is persistent. A server it starts keeps its data within `max_memory`
/// bytes, or does not limit it if `None`.
pub fn build_cache_unit(
    outputs: SharedOutputs,
    data_dir: PathBuf,
    databases: Vec<(String, bool)>,
    max_memory: Option<u64>,
) -> Unit {
    Unit::with_exec(
        UnitName::from(CACHE_UNIT),
        Arc::new(CacheExec {
            outputs,
            data_dir,
            databases,
            max_memory,
        }),
    )
}

/// The executor for local telemetry collection. Activation opens the run's
/// persistent store and starts a direct OTLP telemetry receiver. Publishes its
/// endpoint into the shared outputs; deactivation shuts it down.
#[derive(Debug)]
pub struct TelemetryReceiverExec {
    /// The trace database file for this `(app, namespace)`.
    db_path: PathBuf,
    /// The checkout whose session this is: what the traces it collects are
    /// attributed to, in a database other checkouts may share.
    workspace: String,
    outputs: SharedOutputs,
}

#[async_trait]
impl UnitExecutor for TelemetryReceiverExec {
    async fn start(&self, cx: StartContext<'_>) -> Result<Running, ExecError> {
        let store = TraceStore::open(&self.db_path)
            .await
            .map_err(|e| ExecError::with_source("failed to open trace store", e))?;
        let receiver =
            crate::daemon::trace::spawn_local_receiver(store.clone(), self.workspace.clone())
                .await
                .map_err(|e| ExecError::with_source("failed to start telemetry receiver", e))?;

        {
            let mut out = self.outputs.lock().unwrap();
            out.trace = Some(TelemetryReceiverOutput {
                endpoint: receiver.endpoint(),
                store,
            });
        }

        Ok(Self::running(cx, receiver))
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl TelemetryReceiverExec {
    fn running(
        cx: StartContext<'_>,
        receiver: crate::daemon::trace::LocalTelemetryReceiver,
    ) -> Running {
        let failure = receiver.failure();
        let report = cx.exit_reporter();
        let monitor = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
            let error = failure.await;
            tracing::error!(%error, "local telemetry receiver terminated");
            report(encore_procmgr::ExitInfo {
                code: Some(1),
                reason: encore_procmgr::ExitReason::Exited,
                at: std::time::SystemTime::now(),
            })
            .await;
        }));
        Running::resource_with(cx.incarnation, move || async move {
            monitor.abort();
            let _ = monitor.await;
            receiver.stop().await;
        })
    }
}

/// The app's declared bucket names, sorted, for infra stats.
pub(crate) fn bucket_names_of(meta: &AppProto) -> Vec<String> {
    let mut names: Vec<String> = meta
        .data
        .resources
        .as_ref()
        .map(|r| r.buckets.keys().cloned().collect())
        .unwrap_or_default();
    names.sort();
    names
}

/// Walks the on-disk object store and builds a live [`RunInfraState`] for the
/// objects resource: per-bucket object counts and total sizes. Called
/// periodically (a snapshot at activation would read zero).
pub(crate) async fn objects_stats_message(
    endpoint: String,
    buckets: Vec<String>,
    data_dir: PathBuf,
) -> RunMessage {
    let store = FileStore::new(data_dir);
    let mut children = Vec::new();
    for name in buckets {
        let entries = store.walk(&name, false).await.unwrap_or_default();
        let count = entries.len();
        let size: u64 = entries.iter().map(|e| e.size).sum();
        children.push(RunInfraChild {
            name,
            status: format!("{count} objs · {}", human_size(size)),
            warn: None,
            active: true,
            uri: None,
        });
    }
    let n = children.len();
    stamped(run_message::Msg::InfraState(RunInfraState {
        kind: RunInfraKind::Objects as i32,
        state: RunUnitState::Active as i32,
        endpoint: Some(endpoint),
        summary: format!("{n} bucket(s)"),
        uri: None,
        children,
    }))
}

/// Builds a live [`RunInfraState`] for pubsub from the broker: one child per
/// subscription with what waits on it, and whether it is paused.
pub(crate) async fn pubsub_stats_message(nsqd: &nsq::Nsqd, endpoint: String) -> RunMessage {
    let mut children = Vec::new();
    for channel in nsqd.channels().await {
        let backlog = channel.waiting + channel.retrying;
        let mut status = format!("{} · {backlog} pending", channel.topic);
        if channel.in_flight > 0 {
            status.push_str(&format!(" · {} in flight", channel.in_flight));
        }
        if channel.dead > 0 {
            status.push_str(&format!(" · {} dead", channel.dead));
        }
        if channel.is_paused() {
            status.push_str(" · paused");
        }
        let warn = match (channel.dead, backlog) {
            (0, 0) => None,
            (0, backlog) => Some(format!("{backlog} backlog")),
            (dead, _) => Some(format!("{dead} dead")),
        };
        children.push(RunInfraChild {
            name: channel.channel.clone(),
            status,
            warn,
            active: !channel.is_paused(),
            uri: None,
        });
    }
    let n = children.len();
    stamped(run_message::Msg::InfraState(RunInfraState {
        kind: RunInfraKind::Pubsub as i32,
        state: RunUnitState::Active as i32,
        endpoint: Some(endpoint),
        summary: format!("{n} subscription(s)"),
        uri: None,
        children,
    }))
}

/// Formats a byte count as a short human string (`45 MB`).
fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.0} {}", UNITS[unit])
    }
}

/// The per-`(app, namespace)` trace database this run's receiver persists to.
pub(crate) fn trace_db_path_for(cluster_id: &ClusterId) -> PathBuf {
    crate::daemon::trace::trace_db_path(&cluster_id.name, &cluster_id.namespace)
}

/// Builds the local telemetry receiver unit, persisting to `db_path` the
/// traces of the checkout `workspace`.
pub fn build_trace_unit(db_path: PathBuf, workspace: &str, outputs: SharedOutputs) -> Unit {
    Unit::with_exec(
        UnitName::from(TRACE_UNIT),
        Arc::new(TelemetryReceiverExec {
            db_path,
            workspace: workspace.to_string(),
            outputs,
        }),
    )
}

/// Builds the shared-cluster unit for the given `(app, namespace)` cluster.
pub fn build_cluster_unit(
    infra: InfraManager,
    cluster_id: ClusterId,
    outputs: SharedOutputs,
) -> Unit {
    Unit::with_exec(
        UnitName::from(SQL_CLUSTER_UNIT),
        Arc::new(SqlClusterExec {
            infra,
            cluster_id,
            outputs,
        }),
    )
}

/// Builds a database unit that requires the shared cluster. `fresh` has the
/// database start empty and migrated, whatever was there (see
/// [`RunData::fresh_databases`]).
pub fn build_database_unit(
    db_name: &str,
    cluster_id: ClusterId,
    migrations: Option<Migrations>,
    fresh: bool,
    infra: InfraManager,
    outputs: SharedOutputs,
) -> Unit {
    let mut unit = Unit::with_exec(
        UnitName::from(database_unit_name(db_name).as_str()),
        Arc::new(SqlDatabaseExec {
            db_name: db_name.to_string(),
            cluster_id,
            migrations,
            fresh,
            infra,
            outputs,
        }),
    );
    unit.dependencies
        .requires
        .insert(UnitName::from(SQL_CLUSTER_UNIT));
    unit
}

/// Builds the infrastructure units an application needs from its parsed metadata,
/// returning the units to install and the set of database unit names that
/// services should depend on.
///
/// SQL: if the app declares any databases, one shared cluster unit plus one
/// unit per database (each requiring the cluster).
pub fn build_infra_units(
    meta: &AppProto,
    infra: &InfraManager,
    cluster_id: &ClusterId,
    outputs: &SharedOutputs,
) -> (Vec<Unit>, BTreeSet<UnitName>) {
    build_infra_units_with(
        meta,
        infra,
        cluster_id,
        &RunData::of_namespace(cluster_id),
        outputs,
        None,
        "",
    )
}

/// Where a run keeps what it stores outside Postgres, and whether its
/// databases are its own.
#[derive(Debug, Clone)]
pub struct RunData {
    /// The object-storage emulator's files.
    pub objects: PathBuf,
    /// The Pub/Sub broker's.
    pub pubsub: PathBuf,
    /// The Redis server's.
    pub redis: PathBuf,
    /// The telemetry store.
    pub traces: PathBuf,
    /// Whether each database starts empty and migrated when the run first
    /// starts it, rather than as an earlier run left it.
    pub fresh_databases: bool,
    /// What the run remaps the app's resources to: a topic on an NSQ Encore
    /// doesn't run has no channels on the broker. None, unless the run says.
    pub resource_bindings: Arc<ResourceBindings>,
}

impl RunData {
    /// The data of the namespace of `cluster_id`: what `encore run` reads and
    /// writes, kept between runs.
    pub fn of_namespace(cluster_id: &ClusterId) -> Self {
        RunData {
            objects: objects_data_dir(cluster_id),
            pubsub: pubsub::data_dir(cluster_id),
            redis: redis_data_dir(cluster_id),
            traces: trace_db_path_for(cluster_id),
            fresh_databases: false,
            resource_bindings: Default::default(),
        }
    }

    /// A test session's: stores of its own under `dir`, which is the
    /// session's to remove when it ends, and databases that start fresh. Its
    /// telemetry outlives it, beside the namespace's (see
    /// [`test_trace_db_path`]).
    pub fn of_test_session(cluster_id: &ClusterId, dir: &Path) -> Self {
        RunData {
            objects: dir.join("objects"),
            pubsub: dir.join("pubsub"),
            redis: dir.join("redis"),
            traces: test_trace_db_path(cluster_id),
            fresh_databases: true,
            resource_bindings: Default::default(),
        }
    }
}

/// The telemetry store of the test session of the namespace of `cluster_id`:
/// beside the namespace's own, so that what system tests did is read apart
/// from what the app did under `encore run`, and goes with the namespace.
pub(crate) fn test_trace_db_path(cluster_id: &ClusterId) -> PathBuf {
    let run = trace_db_path_for(cluster_id);
    run.with_file_name("test-traces.db")
}

/// Like [`build_infra_units`], with an optional observer of what the Pub/Sub broker reports while the session
/// serves it, and the checkout the traces are attributed to.
#[allow(clippy::too_many_arguments)]
pub fn build_infra_units_with(
    meta: &AppProto,
    infra: &InfraManager,
    cluster_id: &ClusterId,
    data: &RunData,
    outputs: &SharedOutputs,
    on_event: Option<BrokerSink>,
    workspace: &str,
) -> (Vec<Unit>, BTreeSet<UnitName>) {
    let mut units = Vec::new();
    let mut database_units = BTreeSet::new();

    let mut databases: Vec<&String> = meta
        .data
        .resources
        .as_ref()
        .map(|r| r.sql_databases.keys().collect())
        .unwrap_or_default();
    databases.sort();

    // SQL: a shared cluster plus one unit per database, if any are declared.
    if !databases.is_empty() {
        units.push(build_cluster_unit(
            infra.clone(),
            cluster_id.clone(),
            outputs.clone(),
        ));
        for db in databases {
            units.push(build_database_unit(
                db,
                cluster_id.clone(),
                migrations_for(meta, db),
                data.fresh_databases,
                infra.clone(),
                outputs.clone(),
            ));
            database_units.insert(UnitName::from(database_unit_name(db).as_str()));
        }
    }

    // ClickHouse: the app's server plus one unit per database, if any are
    // declared. Started on a database's first request, like SQL's.
    let clickhouse_databases = clickhouse::database_names(meta);
    if !clickhouse_databases.is_empty() {
        units.push(build_clickhouse_unit(
            infra.clickhouse().clone(),
            cluster_id.clone(),
            outputs.clone(),
        ));
        for db in &clickhouse_databases {
            units.push(build_clickhouse_database_unit(
                db,
                clickhouse::setup::migrations_for(meta, db),
                data.fresh_databases,
                outputs.clone(),
            ));
        }
    }

    // Object storage: one emulator unit if the app declares any buckets.
    let has_buckets = meta
        .data
        .resources
        .as_ref()
        .map(|r| !r.buckets.is_empty())
        .unwrap_or(false);
    if has_buckets {
        units.push(build_objects_unit(data.objects.clone(), outputs.clone()));
    }

    // PubSub: one in-process NSQ server if the app declares any topics not
    // remapped to an NSQ of their own. Pre-create a channel per subscription
    // (cloud names mapped to valid NSQ names) so a message published before
    // its consumer connects is retained on the channel.
    if pubsub::has_local_topics(meta, &data.resource_bindings) {
        units.push(build_pubsub_unit(
            data.pubsub.clone(),
            pubsub::subscriptions(meta, &data.resource_bindings),
            outputs.clone(),
            on_event,
        ));
    }

    // Redis: one local server if the app declares any Redis databases or cache
    // clusters. All of them share it — the runtime config separates them by
    // logical database (see `runtime_config::redis_config`), which is what the
    // Go daemon did too.
    if let Some(resources) = meta.data.resources.as_ref()
        && !super::runtime_config::redis_names(resources).is_empty()
    {
        units.push(build_cache_unit(
            outputs.clone(),
            data.redis.clone(),
            super::runtime_config::redis_databases(resources),
            infra.redis_max_memory(),
        ));
    }

    // Telemetry receiver: always available, independent of declared resources.
    units.push(build_trace_unit(
        data.traces.clone(),
        workspace,
        outputs.clone(),
    ));

    (units, database_units)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::infra::postgres::setup::NoopProvisioner;
    use crate::daemon::infra::postgres::{ClusterType, ExternalDriver};
    use encore_lib::metapb::{
        Bucket as MetaBucket, PubSubSubscription as MetaSub, PubSubTopic as MetaTopic, Resources,
        SqlDatabase as MetaSqlDatabase,
    };
    use encore_procmgr::{Manager, ProcessLogs, UnitName as PmUnitName, UnitState};
    use std::collections::BTreeMap;

    fn meta_with_buckets(buckets: &[&str]) -> AppProto {
        let buckets = buckets
            .iter()
            .map(|n| {
                (
                    n.to_string(),
                    MetaBucket {
                        name: n.to_string(),
                        ..Default::default()
                    },
                )
            })
            .collect();
        AppProto {
            data: encore_lib::metapb::Data {
                resources: Some(Resources {
                    buckets,
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// Builds metadata declaring the given topics, each with one subscription
    /// named `<topic>-sub`.
    fn meta_with_topics(topics: &[&str]) -> AppProto {
        let pubsub_topics = topics
            .iter()
            .map(|n| {
                (
                    n.to_string(),
                    MetaTopic {
                        name: n.to_string(),
                        ..Default::default()
                    },
                )
            })
            .collect();
        let pubsub_subscriptions = topics
            .iter()
            .map(|n| {
                let sub = format!("{n}-sub");
                (
                    format!("{n}.{sub}"),
                    MetaSub {
                        topic: n.to_string(),
                        name: sub,
                        ..Default::default()
                    },
                )
            })
            .collect();
        AppProto {
            data: encore_lib::metapb::Data {
                resources: Some(Resources {
                    pubsub_topics,
                    pubsub_subscriptions,
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn meta_with_dbs(dbs: &[&str]) -> AppProto {
        let sql_databases = dbs
            .iter()
            .map(|n| {
                (
                    n.to_string(),
                    MetaSqlDatabase {
                        name: n.to_string(),
                        ..Default::default()
                    },
                )
            })
            .collect();
        AppProto {
            data: encore_lib::metapb::Data {
                resources: Some(Resources {
                    sql_databases,
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// A manager of `units`. Its process log files live as long as the
    /// directory.
    fn manager_for(units: Vec<Unit>) -> (Manager, tempfile::TempDir) {
        let map: BTreeMap<PmUnitName, Unit> =
            units.into_iter().map(|u| (u.name.clone(), u)).collect();
        let dir = tempfile::tempdir().unwrap();
        (Manager::new(map, ProcessLogs::new(dir.path())), dir)
    }

    async fn state_of(manager: &Manager, name: &str) -> Option<UnitState> {
        manager
            .status()
            .await
            .unwrap()
            .units
            .into_iter()
            .find(|u| u.name.as_str() == name)
            .map(|u| u.state)
    }

    #[derive(Debug, Default)]
    struct ControlledTelemetryExec {
        abort: Arc<Mutex<Option<tokio::task::AbortHandle>>>,
    }

    #[async_trait]
    impl UnitExecutor for ControlledTelemetryExec {
        async fn start(&self, cx: StartContext<'_>) -> Result<Running, ExecError> {
            let store = TraceStore::in_memory().await.unwrap();
            let receiver = crate::daemon::trace::spawn_local_receiver(store, "failure-test".into())
                .await
                .unwrap();
            *self.abort.lock().unwrap() = Some(receiver.abort_handle());
            Ok(TelemetryReceiverExec::running(cx, receiver))
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    #[tokio::test]
    async fn telemetry_receiver_stop_is_not_failure() {
        let exec = Arc::new(ControlledTelemetryExec::default());
        let (manager, _logs) = manager_for(vec![Unit::with_exec(TRACE_UNIT, exec)]);
        manager.start(TRACE_UNIT).await.unwrap();
        manager.stop(TRACE_UNIT).await.unwrap();
        assert_eq!(
            state_of(&manager, TRACE_UNIT).await,
            Some(UnitState::Inactive)
        );
        manager.start(TRACE_UNIT).await.unwrap();
        assert_eq!(
            state_of(&manager, TRACE_UNIT).await,
            Some(UnitState::Active)
        );
        manager.shutdown().await.unwrap();
        assert_eq!(
            state_of(&manager, TRACE_UNIT).await,
            Some(UnitState::Inactive)
        );
    }

    #[tokio::test]
    async fn telemetry_receiver_task_exit_fails_its_unit() {
        let exec = Arc::new(ControlledTelemetryExec::default());
        let (manager, _logs) = manager_for(vec![Unit::with_exec(TRACE_UNIT, exec.clone())]);
        manager.start(TRACE_UNIT).await.unwrap();
        assert_eq!(
            state_of(&manager, TRACE_UNIT).await,
            Some(UnitState::Active)
        );
        exec.abort.lock().unwrap().as_ref().unwrap().abort();
        let failed = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while state_of(&manager, TRACE_UNIT).await != Some(UnitState::Failed) {
                tokio::task::yield_now().await;
            }
        })
        .await;
        manager.shutdown().await.unwrap();
        assert!(failed.is_ok(), "a dead receiver must not remain Active");
    }

    #[test]
    fn no_databases_yields_only_the_trace_unit() {
        let infra = InfraManager::new(Arc::new(ExternalDriver::new("127.0.0.1:5432")));
        let outputs = shared_outputs();
        let (units, db_units) = build_infra_units(
            &meta_with_dbs(&[]),
            &infra,
            &ClusterId::new("app", ClusterType::Run),
            &outputs,
        );
        // The telemetry receiver is always present, independent of resources.
        let names: Vec<&str> = units.iter().map(|u| u.name.as_str()).collect();
        assert_eq!(names, [TRACE_UNIT]);
        assert!(db_units.is_empty());
    }

    #[test]
    fn builds_cluster_plus_one_unit_per_database() {
        let infra = InfraManager::new(Arc::new(ExternalDriver::new("127.0.0.1:5432")));
        let outputs = shared_outputs();
        let (units, db_units) = build_infra_units(
            &meta_with_dbs(&["orders-db", "users-db"]),
            &infra,
            &ClusterId::new("app", ClusterType::Run),
            &outputs,
        );

        let names: Vec<&str> = units.iter().map(|u| u.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "infra:sql-cluster",
                "infra:db:orders-db",
                "infra:db:users-db",
                TRACE_UNIT,
            ]
        );
        // Each database unit requires the shared cluster.
        for unit in &units {
            if unit.name.as_str().starts_with("infra:db:") {
                assert!(
                    unit.dependencies
                        .requires
                        .contains(&UnitName::from(SQL_CLUSTER_UNIT))
                );
            }
        }
        assert_eq!(db_units.len(), 2);
        assert!(db_units.contains(&UnitName::from("infra:db:users-db")));
    }

    #[tokio::test]
    async fn starting_a_database_pulls_in_the_cluster_and_records_outputs() {
        // A no-op provisioner so starting the database unit doesn't touch a real
        // Postgres server.
        let infra = InfraManager::with_provisioner(
            Arc::new(ExternalDriver::new("127.0.0.1:5432")),
            Arc::new(NoopProvisioner),
        );
        let outputs = shared_outputs();
        let (units, _) = build_infra_units(
            &meta_with_dbs(&["users-db", "orders-db"]),
            &infra,
            &ClusterId::new("app", ClusterType::Run),
            &outputs,
        );
        let (manager, _logs) = manager_for(units);

        // Starting one database brings up the cluster (its required dependency)
        // first, then the database; both record their outputs.
        manager.start("infra:db:users-db").await.unwrap();

        assert_eq!(
            state_of(&manager, SQL_CLUSTER_UNIT).await,
            Some(UnitState::Active)
        );
        assert_eq!(
            state_of(&manager, "infra:db:users-db").await,
            Some(UnitState::Active)
        );

        let out = outputs.lock().unwrap();
        let cluster = out.sql_cluster.as_ref().expect("cluster output recorded");
        assert_eq!(cluster.host, "127.0.0.1:5432");
        assert_eq!(cluster.superuser_username, "postgres");
        // Only the started database is recorded; the other stays dormant.
        assert!(out.sql_databases.contains_key("users-db"));
        assert!(!out.sql_databases.contains_key("orders-db"));
        let users = &out.sql_databases["users-db"];
        // The external (non-isolating) driver shares one server across apps, so
        // the physical name is suffixed with the (app, type) to stay isolated;
        // the Encore name the app uses is unchanged.
        assert_eq!(users.encore_name, "users-db");
        assert_eq!(users.cloud_name, "users-db-app-run");
        assert_eq!(users.username, "postgres");
    }

    #[tokio::test]
    async fn external_driver_namespaces_the_cloud_name() {
        let infra = InfraManager::with_provisioner(
            Arc::new(ExternalDriver::new("127.0.0.1:5432")),
            Arc::new(NoopProvisioner),
        );
        let outputs = shared_outputs();
        // A non-default namespace, so the physical name carries it too.
        let cluster = ClusterId::with_namespace("myapp", "staging", ClusterType::Run);
        let (units, _) =
            build_infra_units(&meta_with_dbs(&["users-db"]), &infra, &cluster, &outputs);
        let (manager, _logs) = manager_for(units);

        manager.start("infra:db:users-db").await.unwrap();

        let out = outputs.lock().unwrap();
        let users = &out.sql_databases["users-db"];
        assert_eq!(users.encore_name, "users-db");
        assert_eq!(users.cloud_name, "users-db-myapp-run-staging");
    }

    #[tokio::test]
    async fn shared_cluster_serves_multiple_databases() {
        let infra = InfraManager::with_provisioner(
            Arc::new(ExternalDriver::new("127.0.0.1:5432")),
            Arc::new(NoopProvisioner),
        );
        let outputs = shared_outputs();
        let (units, _) = build_infra_units(
            &meta_with_dbs(&["users-db", "orders-db"]),
            &infra,
            &ClusterId::new("app", ClusterType::Run),
            &outputs,
        );
        let (manager, _logs) = manager_for(units);

        manager.start("infra:db:users-db").await.unwrap();
        manager.start("infra:db:orders-db").await.unwrap();

        let out = outputs.lock().unwrap();
        assert!(out.sql_cluster.is_some());
        assert!(out.sql_databases.contains_key("users-db"));
        assert!(out.sql_databases.contains_key("orders-db"));
    }

    #[test]
    fn buckets_yield_an_objects_unit() {
        let infra = InfraManager::new(Arc::new(ExternalDriver::new("127.0.0.1:5432")));
        let outputs = shared_outputs();
        let (units, _) = build_infra_units(
            &meta_with_buckets(&["images"]),
            &infra,
            &ClusterId::new("app", ClusterType::Run),
            &outputs,
        );
        let names: Vec<&str> = units.iter().map(|u| u.name.as_str()).collect();
        // No databases declared, so the only infra unit is the objects
        // emulator (plus the always-present telemetry receiver).
        assert_eq!(names, [OBJECTS_UNIT, TRACE_UNIT]);
    }

    #[test]
    fn no_objects_unit_without_buckets() {
        let infra = InfraManager::new(Arc::new(ExternalDriver::new("127.0.0.1:5432")));
        let outputs = shared_outputs();
        let (units, _) = build_infra_units(
            &meta_with_dbs(&["users-db"]),
            &infra,
            &ClusterId::new("app", ClusterType::Run),
            &outputs,
        );
        assert!(units.iter().all(|u| u.name.as_str() != OBJECTS_UNIT));
    }

    #[tokio::test]
    async fn objects_unit_starts_and_records_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = shared_outputs();
        let unit = build_objects_unit(dir.path().to_path_buf(), outputs.clone());
        let (manager, _logs) = manager_for(vec![unit]);

        manager.start(OBJECTS_UNIT).await.unwrap();
        assert_eq!(
            state_of(&manager, OBJECTS_UNIT).await,
            Some(UnitState::Active)
        );

        let objects = outputs
            .lock()
            .unwrap()
            .objects
            .clone()
            .expect("objects endpoint recorded");
        let endpoint = objects.endpoint;
        assert_eq!(objects.public_base_url, format!("{endpoint}/objects"));
        assert!(
            endpoint.starts_with("http://127.0.0.1:"),
            "endpoint: {endpoint}"
        );
    }

    #[tokio::test]
    async fn buckets_keep_versions_as_declared() {
        use encore_infra_emu::gcs::BaseUrl;
        let dir = tempfile::tempdir().unwrap();
        let store = FileStore::new(dir.path());
        let versioning = |bucket: &'static str| {
            let store = &store;
            async move {
                store
                    .get_bucket_meta(&BaseUrl::none(), bucket)
                    .await
                    .unwrap()
                    .and_then(|b| b.versioning)
                    .map(|v| v.enabled)
            }
        };
        let declared = |name: &str, versioned: bool| {
            (
                name.to_string(),
                bucket_settings(&MetaBucket {
                    name: name.to_string(),
                    versioned,
                    ..Default::default()
                }),
            )
        };

        let buckets = [declared("kept", true), declared("plain", false)];
        apply_bucket_settings(dir.path().to_path_buf(), &buckets)
            .await
            .unwrap();
        assert_eq!(versioning("kept").await, Some(true));
        assert_eq!(versioning("plain").await, Some(false));

        // Declared otherwise on a later parse.
        let buckets = [declared("kept", false)];
        apply_bucket_settings(dir.path().to_path_buf(), &buckets)
            .await
            .unwrap();
        assert_eq!(versioning("kept").await, Some(false));
    }

    #[test]
    fn declared_buckets_become_gcs_settings() {
        use encore_lib::metapb::bucket::{LifecycleRule as MetaRule, StorageClass};
        let bucket = MetaBucket {
            name: "uploads".into(),
            versioned: true,
            storage_class: StorageClass::Infrequent as i32,
            lifecycle: vec![
                MetaRule {
                    prefix: Some("tmp/".into()),
                    delete_after_days: Some(1),
                    ..Default::default()
                },
                MetaRule {
                    prefix: Some("logs/".into()),
                    move_to_infrequent_after_days: Some(30),
                    move_to_cold_after_days: Some(90),
                    delete_after_days: Some(365),
                    ..Default::default()
                },
                MetaRule {
                    delete_noncurrent_after_days: Some(30),
                    keep_noncurrent_versions: Some(5),
                    ..Default::default()
                },
                MetaRule {
                    keep_noncurrent_versions: Some(2),
                    ..Default::default()
                },
            ],
            retention_days: Some(7),
            object_retention: true,
            ..Default::default()
        };
        let settings = bucket_settings(&bucket);
        assert_eq!(settings.versioning, Some(true));
        assert_eq!(settings.storage_class, "NEARLINE");
        assert_eq!(
            settings.retention_policy.as_ref().unwrap().retention_period,
            7 * 86400
        );
        assert!(settings.object_retention_enabled());
        assert!(!settings.autoclass_enabled());
        let rules = serde_json::to_value(settings.lifecycle.unwrap().rule).unwrap();
        assert_eq!(
            rules,
            serde_json::json!([
                {"action": {"type": "Delete"}, "condition": {"age": 1, "isLive": true, "matchesPrefix": ["tmp/"]}},
                {"action": {"type": "SetStorageClass", "storageClass": "NEARLINE"}, "condition": {"age": 30, "isLive": true, "matchesPrefix": ["logs/"]}},
                {"action": {"type": "SetStorageClass", "storageClass": "COLDLINE"}, "condition": {"age": 90, "isLive": true, "matchesPrefix": ["logs/"]}},
                {"action": {"type": "Delete"}, "condition": {"age": 365, "isLive": true, "matchesPrefix": ["logs/"]}},
                {"action": {"type": "Delete"}, "condition": {"isLive": false, "daysSinceNoncurrentTime": 30, "numNewerVersions": 6}},
                {"action": {"type": "Delete"}, "condition": {"isLive": false, "numNewerVersions": 3}},
            ])
        );

        // Auto is Autoclass, in the standard class.
        let auto = bucket_settings(&MetaBucket {
            name: "media".into(),
            storage_class: StorageClass::Auto as i32,
            ..Default::default()
        });
        assert!(auto.autoclass_enabled());
        assert_eq!(auto.storage_class, "STANDARD");
        assert_eq!(auto.lifecycle, None);
        assert_eq!(auto.retention_policy, None);
        assert_eq!(auto.versioning, Some(false));
    }

    #[test]
    fn topics_yield_a_pubsub_unit() {
        let infra = InfraManager::new(Arc::new(ExternalDriver::new("127.0.0.1:5432")));
        let outputs = shared_outputs();
        let (units, _) = build_infra_units(
            &meta_with_topics(&["events"]),
            &infra,
            &ClusterId::new("app", ClusterType::Run),
            &outputs,
        );
        let names: Vec<&str> = units.iter().map(|u| u.name.as_str()).collect();
        // No databases or buckets declared, so the only infra unit is pubsub
        // (plus the always-present telemetry receiver).
        assert_eq!(names, [PUBSUB_UNIT, TRACE_UNIT]);
    }

    /// Metadata declaring `names` as caches: Redis databases that are not
    /// persistent, as the metadata describes an SDK's cache cluster.
    fn meta_with_caches(names: &[&str]) -> AppProto {
        use encore_lib::metapb::RedisDatabase as MetaRedis;
        let redis_databases = names
            .iter()
            .map(|n| {
                (
                    n.to_string(),
                    MetaRedis {
                        name: n.to_string(),
                        ..Default::default()
                    },
                )
            })
            .collect();
        AppProto {
            data: encore_lib::metapb::Data {
                resources: Some(Resources {
                    redis_databases,
                    ..Default::default()
                }),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn redis_databases_yield_one_cache_unit() {
        let infra = InfraManager::new(Arc::new(ExternalDriver::new("127.0.0.1:5432")));
        let outputs = shared_outputs();
        let (units, _) = build_infra_units(
            &meta_with_caches(&["sessions", "profiles"]),
            &infra,
            &ClusterId::new("app", ClusterType::Run),
            &outputs,
        );
        let names: Vec<&str> = units.iter().map(|u| u.name.as_str()).collect();
        // Both share one local Redis server, so there is one unit however
        // many Redis databases the app declares.
        assert_eq!(names, [CACHE_UNIT, TRACE_UNIT]);
    }

    /// The cache unit starts its server with the limit `redis.max-memory`
    /// gives: the default unless set, none for 0.
    #[test]
    fn the_cache_unit_takes_its_memory_limit_from_the_settings() {
        use encore_lib::settings::RedisMaxMemory;

        let limit_of = |setting| {
            let infra = InfraManager::new(Arc::new(ExternalDriver::new("127.0.0.1:5432")))
                .with_redis_max_memory(setting);
            let (units, _) = build_infra_units(
                &meta_with_caches(&["sessions"]),
                &infra,
                &ClusterId::new("app", ClusterType::Run),
                &shared_outputs(),
            );
            let unit = units
                .into_iter()
                .find(|u| u.name.as_str() == CACHE_UNIT)
                .unwrap();
            let exec = unit.exec.as_any().downcast_ref::<CacheExec>().unwrap();
            exec.max_memory
        };
        assert_eq!(
            limit_of(RedisMaxMemory::Default),
            Some(redis::DEFAULT_MAX_MEMORY)
        );
        assert_eq!(limit_of(RedisMaxMemory::Bytes(1 << 20)), Some(1 << 20));
        assert_eq!(limit_of(RedisMaxMemory::Unlimited), None);
    }

    #[test]
    fn no_cache_unit_without_redis_databases() {
        let infra = InfraManager::new(Arc::new(ExternalDriver::new("127.0.0.1:5432")));
        let outputs = shared_outputs();
        let (units, _) = build_infra_units(
            &meta_with_dbs(&["users-db"]),
            &infra,
            &ClusterId::new("app", ClusterType::Run),
            &outputs,
        );
        assert!(units.iter().all(|u| u.name.as_str() != CACHE_UNIT));
    }

    #[tokio::test]
    async fn cache_unit_starts_and_records_its_address() {
        let outputs = shared_outputs();
        let dir = tempfile::tempdir().unwrap();
        let unit = build_cache_unit(outputs.clone(), dir.path().to_owned(), Vec::new(), None);
        let (manager, _logs) = manager_for(vec![unit]);

        manager.start(CACHE_UNIT).await.unwrap();
        assert_eq!(
            state_of(&manager, CACHE_UNIT).await,
            Some(UnitState::Active)
        );

        let host = outputs
            .lock()
            .unwrap()
            .cache
            .clone()
            .expect("cache address recorded")
            .host;
        // `host:port`, which is what a runtime config's RedisServer takes.
        assert!(host.starts_with("127.0.0.1:"), "host: {host}");
    }

    /// Two runs of one app in one namespace — each with a manager of its own —
    /// get the same server, which outlives the first to stop.
    #[tokio::test]
    async fn two_runs_cache_units_share_one_server() {
        let dir = tempfile::tempdir().unwrap();
        let host = |outputs: &SharedOutputs| outputs.lock().unwrap().cache.clone().unwrap().host;
        let mounted =
            |outputs: &SharedOutputs| outputs.lock().unwrap().cache.clone().unwrap().databases;
        let databases = |names: &[(&str, bool)]| {
            names
                .iter()
                .map(|(name, persistent)| (name.to_string(), *persistent))
                .collect::<Vec<_>>()
        };

        // Two checkouts in one namespace, declaring different databases.
        let first_outputs = shared_outputs();
        let (first, _first_logs) = manager_for(vec![build_cache_unit(
            first_outputs.clone(),
            dir.path().to_owned(),
            databases(&[("ledger", true), ("sessions", false)]),
            None,
        )]);
        first.start(CACHE_UNIT).await.unwrap();
        let second_outputs = shared_outputs();
        let (second, _second_logs) = manager_for(vec![build_cache_unit(
            second_outputs.clone(),
            dir.path().to_owned(),
            databases(&[("audit", false), ("sessions", false)]),
            None,
        )]);
        second.start(CACHE_UNIT).await.unwrap();
        assert_eq!(host(&first_outputs), host(&second_outputs));
        // A database both declare is the same logical database for both.
        assert_eq!(
            mounted(&first_outputs)["sessions"],
            mounted(&second_outputs)["sessions"]
        );
        assert_ne!(
            mounted(&second_outputs)["audit"],
            mounted(&first_outputs)["ledger"]
        );

        first.shutdown().await.unwrap();
        assert_eq!(state_of(&second, CACHE_UNIT).await, Some(UnitState::Active));
        let shared = host(&second_outputs);
        assert!(tokio::net::TcpStream::connect(&shared).await.is_ok());

        // The last to stop stops the server, whose listener closes soon after.
        second.shutdown().await.unwrap();
        for _ in 0..100 {
            if tokio::net::TcpStream::connect(&shared).await.is_err() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the shared server outlived the last run");
    }

    #[test]
    fn no_pubsub_unit_without_topics() {
        let infra = InfraManager::new(Arc::new(ExternalDriver::new("127.0.0.1:5432")));
        let outputs = shared_outputs();
        let (units, _) = build_infra_units(
            &meta_with_dbs(&["users-db"]),
            &infra,
            &ClusterId::new("app", ClusterType::Run),
            &outputs,
        );
        assert!(units.iter().all(|u| u.name.as_str() != PUBSUB_UNIT));
    }

    #[test]
    fn test_session_telemetry_uses_its_own_store() {
        let dir = tempfile::tempdir().unwrap();
        let id = ClusterId::new("app", ClusterType::Run);
        let data = RunData::of_test_session(&id, dir.path());
        assert_eq!(data.traces, test_trace_db_path(&id));
        assert_ne!(data.traces, RunData::of_namespace(&id).traces);

        let infra = InfraManager::new(Arc::new(ExternalDriver::new("127.0.0.1:5432")));
        let (units, _) = build_infra_units_with(
            &meta_with_dbs(&[]),
            &infra,
            &id,
            &data,
            &shared_outputs(),
            None,
            "default",
        );
        let unit = units
            .iter()
            .find(|unit| unit.name.as_str() == TRACE_UNIT)
            .unwrap();
        let receiver = unit
            .exec
            .as_any()
            .downcast_ref::<TelemetryReceiverExec>()
            .unwrap();
        assert_eq!(receiver.db_path, data.traces);
    }

    #[tokio::test]
    async fn trace_unit_starts_and_records_endpoints() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = shared_outputs();
        let unit = build_trace_unit(dir.path().join("traces.db"), "default", outputs.clone());
        let (manager, _logs) = manager_for(vec![unit]);

        manager.start(TRACE_UNIT).await.unwrap();
        assert_eq!(
            state_of(&manager, TRACE_UNIT).await,
            Some(UnitState::Active)
        );

        let trace = outputs
            .lock()
            .unwrap()
            .trace
            .clone()
            .expect("telemetry receiver endpoints recorded");
        assert!(trace.endpoint.starts_with("http://127.0.0.1:"));
    }

    fn otlp_span(trace: u8, end: u64, error: bool) -> encore_telemetry::otlp::trace::v1::Span {
        use encore_telemetry::otlp::trace::v1::{Span, Status, status};
        Span {
            trace_id: vec![trace; 16],
            span_id: 42u64.to_be_bytes().to_vec(),
            name: "external work".into(),
            start_time_unix_nano: 100,
            end_time_unix_nano: end,
            status: error.then(|| Status {
                code: status::StatusCode::Error as i32,
                message: String::new(),
            }),
            ..Default::default()
        }
    }

    /// Exports spans the way an instrumented service would.
    async fn export_spans(endpoint: &str, spans: Vec<encore_telemetry::otlp::trace::v1::Span>) {
        use encore_telemetry::otlp::collector::trace::v1::ExportTraceServiceRequest;
        use encore_telemetry::otlp::collector::trace::v1::trace_service_client::TraceServiceClient;
        use encore_telemetry::otlp::trace::v1::{ResourceSpans, ScopeSpans};
        let req = ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                scope_spans: vec![ScopeSpans {
                    spans,
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        TraceServiceClient::connect(endpoint.to_string())
            .await
            .unwrap()
            .export(req)
            .await
            .unwrap();
    }

    /// Polls `store` until `done` holds for its trace list.
    async fn wait_for(
        store: &TraceStore,
        what: &str,
        done: impl Fn(&[crate::daemon::trace::TraceSummaryRow]) -> bool,
    ) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !done(&store.list_traces(&Default::default()).unwrap().traces) {
            assert!(std::time::Instant::now() < deadline, "timed out: {what}");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn trace_unit_ingests_otlp_into_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = shared_outputs();
        let unit = build_trace_unit(dir.path().join("traces.db"), "default", outputs.clone());
        let (manager, _logs) = manager_for(vec![unit]);
        manager.start(TRACE_UNIT).await.unwrap();
        let trace = outputs.lock().unwrap().trace.clone().unwrap();

        export_spans(&trace.endpoint, vec![otlp_span(6, 200, false)]).await;
        wait_for(&trace.store, "trace stored", |t| !t.is_empty()).await;

        let t = &trace.store.list_traces(&Default::default()).unwrap().traces[0];
        assert_eq!(t.trace_id, encore_telemetry::otlp::items::TraceId([6; 16]));
        assert_eq!(t.root_name, "external work");
        assert!(!t.is_error);
    }

    #[tokio::test]
    async fn trace_unit_stores_payload_events_with_their_trace() {
        use encore_telemetry::otlp::collector::logs::v1::ExportLogsServiceRequest;
        use encore_telemetry::otlp::collector::logs::v1::logs_service_client::LogsServiceClient;
        use encore_telemetry::otlp::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};

        let dir = tempfile::tempdir().unwrap();
        let outputs = shared_outputs();
        let unit = build_trace_unit(dir.path().join("traces.db"), "default", outputs.clone());
        let (manager, _logs) = manager_for(vec![unit]);
        manager.start(TRACE_UNIT).await.unwrap();
        let trace = outputs.lock().unwrap().trace.clone().unwrap();

        let req = ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                scope_logs: vec![ScopeLogs {
                    log_records: vec![LogRecord {
                        trace_id: vec![6; 16],
                        span_id: vec![1; 8],
                        event_name: encore_telemetry::semconv::event::ENCORE_PAYLOAD.into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        LogsServiceClient::connect(trace.endpoint.clone())
            .await
            .unwrap()
            .export(req)
            .await
            .unwrap();
        export_spans(&trace.endpoint, vec![otlp_span(6, 200, false)]).await;
        wait_for(&trace.store, "payload event stored", |t| {
            t.len() == 1 && t[0].payload_count == 1
        })
        .await;
    }

    fn events_sub() -> Vec<pubsub::Subscription> {
        vec![pubsub::Subscription {
            topic: "events".to_string(),
            channel: "events-sub".to_string(),
            config: nsq::ChannelConfig::default(),
            filter: None,
        }]
    }

    #[tokio::test]
    async fn the_broker_outlives_the_pubsub_unit_and_says_what_was_left_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let (seen_tx, mut seen) = tokio::sync::mpsc::unbounded_channel();
        let on_event: BrokerSink = Arc::new(move |event| {
            let _ = seen_tx.send(event);
            Box::pin(async {})
        });
        let outputs = shared_outputs();
        let unit = build_pubsub_unit(
            dir.path().to_path_buf(),
            events_sub(),
            outputs.clone(),
            Some(on_event),
        );
        let (manager, _logs) = manager_for(vec![unit]);

        manager.start(PUBSUB_UNIT).await.unwrap();
        let nsqd = outputs.lock().unwrap().pubsub_nsqd.clone().unwrap();
        nsqd.publish("events", b"{}".to_vec().into()).await.unwrap();
        manager.stop(PUBSUB_UNIT).await.unwrap();

        // Started again, it serves the same broker, and the message left
        // waiting with no consumer is reported straight away.
        manager.start(PUBSUB_UNIT).await.unwrap();
        let again = outputs.lock().unwrap().pubsub_nsqd.clone().unwrap();
        assert!(Arc::ptr_eq(&nsqd, &again));
        let waiting = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(nsq::Event::Waiting { topic, channel }) = seen.recv().await {
                    break (topic, channel);
                }
            }
        })
        .await
        .expect("told what was waiting");
        assert_eq!(waiting, ("events".to_string(), "events-sub".to_string()));
    }

    #[tokio::test]
    async fn pubsub_unit_starts_and_records_host() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = shared_outputs();
        let unit = build_pubsub_unit(
            dir.path().to_path_buf(),
            events_sub(),
            outputs.clone(),
            None,
        );
        let (manager, _logs) = manager_for(vec![unit]);

        manager.start(PUBSUB_UNIT).await.unwrap();
        assert_eq!(
            state_of(&manager, PUBSUB_UNIT).await,
            Some(UnitState::Active)
        );

        let host = outputs
            .lock()
            .unwrap()
            .pubsub
            .clone()
            .expect("pubsub host recorded")
            .host;
        assert!(host.starts_with("127.0.0.1:"), "host: {host}");
    }
}
