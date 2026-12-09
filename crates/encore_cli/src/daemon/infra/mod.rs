//! Local infrastructure management for the Encore daemon.
//!
//! The daemon is responsible for provisioning and managing the local
//! infrastructure required to run Encore applications, such as SQL database
//! clusters. Each kind of infrastructure is managed by a driver-based
//! submodule (see [`postgres`]); the local Redis servers runs share are
//! managed by [`redis`].

pub mod clickhouse;
pub mod postgres;
pub mod pubsub;
pub mod redis;

use std::sync::Arc;

use encore_lib::settings::{ClickHouseDriver, PostgresDriver, RedisMaxMemory, SslMode};

use postgres::{
    ClusterId, ClusterStatus, CreateParams, DatabaseProvisioner, DatabaseSetup, DockerDriver,
    Driver, ExternalDriver, NativeDriver, PostgresProvisioner, SetupError,
};

/// Manages the local infrastructure required to run Encore applications.
///
/// Currently this manages Postgres clusters via a pluggable [`postgres::Driver`]
/// (Docker, native or external) and creates the application's databases through a
/// pluggable [`postgres::DatabaseProvisioner`]. Additional infrastructure can be
/// added over time.
#[derive(Clone)]
pub struct InfraManager {
    postgres: Arc<dyn Driver>,
    provisioner: Arc<dyn DatabaseProvisioner>,
    /// How the app's ClickHouse server is run (`clickhouse.driver`).
    clickhouse: Arc<dyn clickhouse::Driver>,
    /// What the data of a Redis server started for the app may take up, in
    /// bytes; `None` for no limit.
    redis_max_memory: Option<u64>,
}

impl InfraManager {
    /// Creates a new infrastructure manager using the given Postgres driver and
    /// the production database provisioner.
    pub fn new(postgres: Arc<dyn Driver>) -> Self {
        Self::with_provisioner(postgres, Arc::new(PostgresProvisioner))
    }

    /// Creates an infrastructure manager with an explicit database provisioner.
    /// Used by tests to exercise the unit graph without a real Postgres server.
    pub fn with_provisioner(
        postgres: Arc<dyn Driver>,
        provisioner: Arc<dyn DatabaseProvisioner>,
    ) -> Self {
        Self {
            postgres,
            provisioner,
            clickhouse: clickhouse::driver(ClickHouseDriver::platform_default()),
            redis_max_memory: Some(encore_infra_emu::redis::DEFAULT_MAX_MEMORY),
        }
    }

    /// Runs the app's ClickHouse server as the `clickhouse.driver` setting
    /// says.
    pub fn with_clickhouse_driver(mut self, setting: ClickHouseDriver) -> Self {
        self.clickhouse = clickhouse::driver(setting);
        self
    }

    /// Runs the app's ClickHouse server with `driver`: for tests.
    #[cfg(test)]
    pub fn with_clickhouse(mut self, driver: Arc<dyn clickhouse::Driver>) -> Self {
        self.clickhouse = driver;
        self
    }

    /// How the app's ClickHouse server is run.
    pub fn clickhouse(&self) -> &Arc<dyn clickhouse::Driver> {
        &self.clickhouse
    }

    /// Bounds the data of the Redis servers started for the app as the
    /// `redis.max-memory` setting says.
    pub fn with_redis_max_memory(mut self, setting: RedisMaxMemory) -> Self {
        self.redis_max_memory = match setting {
            RedisMaxMemory::Default => Some(encore_infra_emu::redis::DEFAULT_MAX_MEMORY),
            RedisMaxMemory::Unlimited => None,
            RedisMaxMemory::Bytes(bytes) => Some(bytes),
        };
        self
    }

    /// What the data of a Redis server started for the app may take up, in
    /// bytes; `None` for no limit.
    pub fn redis_max_memory(&self) -> Option<u64> {
        self.redis_max_memory
    }

    /// Creates an infrastructure manager whose Postgres driver is the one
    /// selected by the resolved application config (an implicit native driver
    /// when `postgres.default-driver` is unset).
    pub fn from_config(driver: &PostgresDriver) -> Self {
        Self::new(postgres_driver(driver))
    }

    /// Returns the configured Postgres driver.
    pub fn postgres(&self) -> &Arc<dyn Driver> {
        &self.postgres
    }

    /// Reports whether the infrastructure requirements are met (e.g. Docker is
    /// installed and running, when using the Docker driver).
    pub async fn ready(&self) -> postgres::Result<()> {
        self.postgres.check_requirements().await
    }

    /// Ensures the given Postgres cluster exists and is running, returning its
    /// status.
    ///
    /// Everything that needs a cluster comes through here, so this is also
    /// where a cluster is noted as used: one that nothing makes sure of or
    /// holds a connection to for a while is stopped (see
    /// [`postgres::usage`]), and where starting it waits for anything else
    /// starting or stopping it.
    pub async fn ensure_postgres_cluster(
        &self,
        params: &CreateParams,
    ) -> postgres::Result<ClusterStatus> {
        postgres::usage::ClusterUsage::global()
            .ensure(params, &self.postgres)
            .await
    }

    /// Claims the cluster as in use for as long as the returned hold lives:
    /// for a caller with a connection open that nothing else can see.
    pub fn hold_postgres_cluster(&self, id: &ClusterId) -> postgres::usage::Hold {
        postgres::usage::ClusterUsage::global().hold(id, &self.postgres)
    }

    /// Stops the given Postgres cluster now, unless something holds it. See
    /// [`postgres::usage::ClusterUsage::stop_now`].
    pub async fn stop_postgres_cluster(
        &self,
        id: &ClusterId,
    ) -> postgres::Result<postgres::usage::StopOutcome> {
        postgres::usage::ClusterUsage::global()
            .stop_now(id, &self.postgres)
            .await
    }

    /// Reports the status of the given Postgres cluster.
    pub async fn postgres_cluster_status(&self, id: &ClusterId) -> postgres::Result<ClusterStatus> {
        self.postgres.cluster_status(id).await
    }

    /// Ensures `setup`'s database exists in the cluster, creating it if needed.
    pub async fn provision_database(&self, setup: &DatabaseSetup<'_>) -> Result<(), SetupError> {
        self.provisioner.provision(setup).await
    }

    /// Ensures the cluster `setup` connects to has a role for each of the
    /// app's services, granted what `access` says it uses (see
    /// [`postgres::roles`]). `setup.cloud_name` is not used.
    pub async fn grant_services(
        &self,
        setup: &DatabaseSetup<'_>,
        access: &postgres::roles::AppAccess,
    ) -> Result<(), SetupError> {
        self.provisioner.grant_services(setup, access).await
    }
}

/// Builds the concrete Postgres [`Driver`] a resolved [`PostgresDriver`] config
/// selection describes. This is the one place the config schema (in
/// `encore_lib`) is mapped to a driver implementation.
fn postgres_driver(driver: &PostgresDriver) -> Arc<dyn Driver> {
    match driver {
        PostgresDriver::Docker => Arc::new(DockerDriver::new()),
        PostgresDriver::Native => Arc::new(NativeDriver::new()),
        PostgresDriver::External {
            host,
            database,
            superuser_username,
            superuser_password,
            sslmode,
        } => Arc::new(ExternalDriver {
            host: host.clone(),
            database: database.clone(),
            superuser_username: superuser_username.clone(),
            superuser_password: superuser_password.clone(),
            tls: *sslmode == Some(SslMode::Require),
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use encore_lib::settings::{PostgresDriver, SslMode};

    use super::InfraManager;
    use super::postgres::{ClusterId, ClusterType, ExternalDriver, Status};

    #[tokio::test]
    async fn delegates_to_postgres_driver() {
        let mgr = InfraManager::new(Arc::new(ExternalDriver::new("db.example.com:5432")));
        mgr.ready().await.unwrap();

        let id = ClusterId::new("myapp", ClusterType::Run);
        let status = mgr.postgres_cluster_status(&id).await.unwrap();
        assert_eq!(status.status, Status::Running);
        assert!(!mgr.postgres().meta().cluster_isolation);
    }

    #[test]
    fn from_config_builds_a_docker_driver() {
        // Docker isolates clusters per app, which distinguishes it from the
        // external driver without needing Docker to be installed.
        let mgr = InfraManager::from_config(&PostgresDriver::Docker);
        assert!(mgr.postgres().meta().cluster_isolation);
    }

    #[tokio::test]
    async fn from_config_builds_an_external_driver_with_settings() {
        let mgr = InfraManager::from_config(&PostgresDriver::External {
            host: "db.example.com:5432".to_string(),
            database: None,
            superuser_username: Some("root".to_string()),
            superuser_password: None,
            sslmode: Some(SslMode::Require),
        });
        assert!(!mgr.postgres().meta().cluster_isolation);

        // The configured host, superuser and TLS flow through to the
        // connection.
        let id = ClusterId::new("myapp", ClusterType::Run);
        let cfg = mgr
            .postgres_cluster_status(&id)
            .await
            .unwrap()
            .config
            .expect("running cluster has config");
        assert_eq!(cfg.host, "db.example.com:5432");
        assert_eq!(cfg.superuser.username, "root");
        assert!(cfg.tls);
    }
}
