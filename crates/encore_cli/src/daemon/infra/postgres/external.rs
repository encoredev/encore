//! A [`Driver`] for an externally-managed Postgres cluster.
//!
//! The external driver does not provision anything itself; it simply reports
//! how to connect to a cluster that already exists: a
//! `[postgres.driver.<name>]` section of `type = "external"` in the settings.

use async_trait::async_trait;

use super::{
    ClusterId, ClusterStatus, ConnConfig, CreateParams, DEFAULT_ROOT_DATABASE,
    DEFAULT_SUPERUSER_PASSWORD, DEFAULT_SUPERUSER_USERNAME, Driver, DriverMeta, Result, Role,
    RoleType, Status,
};

/// A driver pointing at an externally-managed Postgres cluster.
#[derive(Debug, Clone, Default)]
pub struct ExternalDriver {
    /// The host to connect to: `host`, `host:port`, or `/path/to/unix.socket`.
    pub host: String,
    /// The root database name. Defaults to `postgres` if empty.
    pub database: Option<String>,
    /// The superuser username. Defaults to `postgres` if empty.
    pub superuser_username: Option<String>,
    /// The superuser password. Defaults to `postgres` if empty.
    pub superuser_password: Option<String>,
    /// Whether to connect with TLS (`sslmode = "require"`).
    pub tls: bool,
}

impl ExternalDriver {
    /// Creates a new external driver pointing at the given host.
    pub fn new(host: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            ..Default::default()
        }
    }
}

#[async_trait]
impl Driver for ExternalDriver {
    async fn create_cluster(&self, params: &CreateParams) -> Result<ClusterStatus> {
        // The external driver does not create the cluster; just report status.
        self.cluster_status(&params.cluster_id).await
    }

    async fn cluster_status(&self, _id: &ClusterId) -> Result<ClusterStatus> {
        Ok(ClusterStatus {
            status: Status::Running,
            config: Some(ConnConfig {
                host: self.host.clone(),
                superuser: Role {
                    typ: RoleType::Superuser,
                    username: or_default(&self.superuser_username, DEFAULT_SUPERUSER_USERNAME),
                    password: or_default(&self.superuser_password, DEFAULT_SUPERUSER_PASSWORD),
                },
                root_database: or_default(&self.database, DEFAULT_ROOT_DATABASE),
                tls: self.tls,
            }),
        })
    }

    async fn can_destroy_cluster(&self, _id: &ClusterId) -> Result<()> {
        Err(super::Error::Unsupported)
    }

    async fn destroy_cluster(&self, _id: &ClusterId) -> Result<()> {
        Err(super::Error::Unsupported)
    }

    async fn check_requirements(&self) -> Result<()> {
        Ok(())
    }

    fn meta(&self) -> DriverMeta {
        DriverMeta {
            cluster_isolation: false,
        }
    }

    fn kind(&self) -> &'static str {
        "external"
    }
}

fn or_default(val: &Option<String>, default: &str) -> String {
    match val {
        Some(v) if !v.is_empty() => v.clone(),
        _ => default.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::ExternalDriver;
    use crate::daemon::infra::postgres::{
        ClusterId, ClusterType, CreateParams, Driver, Error, RoleType, Status,
    };

    #[tokio::test]
    async fn reports_running_with_defaults() {
        let driver = ExternalDriver::new("db.example.com:5432");
        let id = ClusterId::new("myapp", ClusterType::Run);

        let status = driver.cluster_status(&id).await.unwrap();
        assert_eq!(status.status, Status::Running);

        let cfg = status.config.clone().expect("running cluster has config");
        assert_eq!(cfg.host, "db.example.com:5432");
        assert_eq!(cfg.root_database, "postgres");
        assert_eq!(cfg.superuser.typ, RoleType::Superuser);
        assert_eq!(cfg.superuser.username, "postgres");
        assert_eq!(cfg.superuser.password, "postgres");

        // create_cluster is a no-op that just reports status.
        let created = driver.create_cluster(&CreateParams::new(id)).await.unwrap();
        assert_eq!(created, status);
    }

    #[tokio::test]
    async fn honours_overrides() {
        let driver = ExternalDriver {
            host: "/var/run/postgresql".to_string(),
            database: Some("appdb".to_string()),
            superuser_username: Some("root".to_string()),
            superuser_password: Some("hunter2".to_string()),
            tls: true,
        };
        let id = ClusterId::new("myapp", ClusterType::Run);

        let cfg = driver
            .cluster_status(&id)
            .await
            .unwrap()
            .config
            .expect("config");
        assert_eq!(cfg.host, "/var/run/postgresql");
        assert_eq!(cfg.root_database, "appdb");
        assert_eq!(cfg.superuser.username, "root");
        assert_eq!(cfg.superuser.password, "hunter2");
        assert!(cfg.tls);
    }

    #[tokio::test]
    async fn cannot_be_destroyed() {
        let driver = ExternalDriver::new("db.example.com:5432");
        let id = ClusterId::new("myapp", ClusterType::Run);

        assert!(matches!(
            driver.can_destroy_cluster(&id).await,
            Err(Error::Unsupported)
        ));
        assert!(matches!(
            driver.destroy_cluster(&id).await,
            Err(Error::Unsupported)
        ));
        driver.check_requirements().await.unwrap();
        assert!(!driver.meta().cluster_isolation);
    }
}
