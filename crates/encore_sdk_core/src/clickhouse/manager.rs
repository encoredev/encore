use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use anyhow::Context as _;
use dashmap::DashMap;
use encore_clickhouse::{Client, ClientConfig, Credentials};

use super::database::{Database, Instruments, Reach};
use crate::encore::runtime::v1 as pb;
use crate::names::EncoreName;
use crate::resolver::{ResourceKind, ResourceResolver};
use crate::resource_lifecycle::Lifecycle;
use crate::secrets;
use crate::telemetry;

/// The app's ClickHouse databases, by Encore name. In `encore test` test mode
/// instances are made on demand, each under a routing name of its own.
pub struct Manager {
    lifecycle: Lifecycle,
    databases: DashMap<EncoreName, Arc<Database>>,
    instruments: Instruments,
    resolver: Option<Arc<dyn ResourceResolver>>,
    implicit_instance: Option<String>,
    isolates_instances: bool,
    hosted_service: Option<String>,
    reported_unavailable: Mutex<HashSet<EncoreName>>,
}

pub struct ManagerConfig<'a> {
    pub clusters: Vec<pb::ClickHouseCluster>,
    pub creds: &'a pb::infrastructure::Credentials,
    pub secrets: &'a secrets::Manager,
    pub telemetry: telemetry::Pipeline,
    /// What call durations are recorded through, when metrics are exported.
    pub meters: Option<telemetry::MeterProvider>,
    /// Set in test mode to resolve database instances lazily.
    pub resolver: Option<Arc<dyn ResourceResolver>>,
    pub instance_strategy: crate::resolver::InstanceStrategy,
    /// The one service this process hosts: its requests act as the role
    /// each database's `service_roles` names for it. `None` (exec mode, or
    /// several services): as the user's default roles.
    pub hosted_service: Option<String>,
}

impl ManagerConfig<'_> {
    pub fn build(self) -> anyhow::Result<Manager> {
        let lifecycle = Lifecycle::new();
        let instruments = Instruments::new(&self.telemetry, self.meters.as_ref());
        let databases = DashMap::new();
        let hosted_service = self.hosted_service.filter(|s| !s.is_empty());
        for cluster in self.clusters {
            for (name, db) in databases_of(
                cluster,
                self.creds,
                self.secrets,
                &instruments,
                &lifecycle,
                hosted_service.as_deref(),
            )? {
                databases.insert(name, Arc::new(db));
            }
        }
        let implicit_instance = self
            .resolver
            .as_ref()
            .map(|_| self.instance_strategy.implicit_instance());
        let isolates_instances = self.resolver.is_some()
            && self.instance_strategy == crate::resolver::InstanceStrategy::UniquePerManager;
        Ok(Manager {
            lifecycle,
            databases,
            instruments,
            resolver: self.resolver,
            implicit_instance,
            isolates_instances,
            hosted_service,
            reported_unavailable: Mutex::new(HashSet::new()),
        })
    }
}

impl Manager {
    /// Whether each instance id names an isolated database of its own, as in
    /// `encore test` test mode.
    pub fn isolates_instances(&self) -> bool {
        self.isolates_instances
    }

    /// The resolver instances are provisioned through, in test mode.
    pub fn resolver(&self) -> Option<&Arc<dyn ResourceResolver>> {
        self.resolver.as_ref()
    }

    /// The database for name-only access: in test mode this process's own
    /// instance, otherwise the configured one. One that isn't available fails
    /// each call with why.
    pub fn database(&self, name: &EncoreName) -> Arc<Database> {
        let instance = self.implicit_instance.as_deref().unwrap_or("");
        match self.try_database_instance(name, instance) {
            Ok(db) => db,
            Err(err) => {
                let reason = format!("{err:#}");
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
                Arc::new(Database::unavailable(
                    name.clone(),
                    reason,
                    self.instruments.clone(),
                    self.lifecycle.clone(),
                ))
            }
        }
    }

    /// The given instance of the named database, provisioned through the
    /// test-mode resolver on first use. Blocks while the daemon provisions it.
    pub fn try_database_instance(
        &self,
        name: &EncoreName,
        instance_id: &str,
    ) -> anyhow::Result<Arc<Database>> {
        self.try_database_instance_from(name, instance_id, "")
    }

    /// [`Self::try_database_instance`], starting from what the fixture
    /// `fixture` saved if this call provisions it. Empty is none.
    pub fn try_database_instance_from(
        &self,
        name: &EncoreName,
        instance_id: &str,
        fixture: &str,
    ) -> anyhow::Result<Arc<Database>> {
        anyhow::ensure!(
            !self.lifecycle.is_closed(),
            "ClickHouse manager is shut down"
        );
        let routing = routing_name(name, instance_id);
        if let Some(db) = self.databases.get(&routing) {
            return Ok(db.value().clone());
        }
        let resolver = self.resolver.as_ref().with_context(|| {
            format!("ClickHouse database {name} is not configured for use by this process")
        })?;
        let delta = resolver
            .create_instance_from(
                ResourceKind::ClickHouseDatabase,
                name,
                None,
                instance_id,
                fixture,
            )
            .with_context(|| format!("could not provision ClickHouse database {name}"))?;
        let infra = delta.infra.unwrap_or_default();
        let resources = infra.resources.unwrap_or_default();
        let creds = infra.credentials.unwrap_or_default();
        // The delta's passwords are embedded plaintext.
        let secrets = crate::secrets::Manager::new(vec![], &[]);
        let mut found = None;
        for cluster in resources.clickhouse_clusters {
            if let Some((_, db)) = databases_of(
                cluster,
                &creds,
                &secrets,
                &self.instruments,
                &self.lifecycle,
                self.hosted_service.as_deref(),
            )?
            .into_iter()
            .next()
            {
                found = Some(db);
                break;
            }
        }
        let db = Arc::new(found.context("test orchestration returned no ClickHouse database")?);
        anyhow::ensure!(
            !self.lifecycle.is_closed(),
            "ClickHouse manager is shut down"
        );
        self.databases.insert(routing, db.clone());
        Ok(db)
    }

    /// Releases a test-mode instance: the daemon drops it. A no-op without a
    /// resolver.
    pub fn release_instance(&self, name: &EncoreName, instance_id: &str) {
        self.databases.remove(&routing_name(name, instance_id));
        if let Some(resolver) = &self.resolver {
            resolver.release_instance(ResourceKind::ClickHouseDatabase, name, instance_id);
        }
    }

    /// Fails calls from now on, and ends the ones in flight.
    pub async fn shutdown(&self) {
        self.lifecycle.shutdown().await;
        self.databases.clear();
    }
}

fn routing_name(name: &EncoreName, instance_id: &str) -> EncoreName {
    if instance_id.is_empty() {
        name.clone()
    } else {
        format!("{name}__{instance_id}").into()
    }
}

/// How a server with `config` is verified, and the certificate and key a
/// database's users present: the server's CA is trusted beside the system's
/// roots. The issuer's check and the name's are turned off apart, as for a
/// SQL server with the same config.
fn tls(
    config: Option<&pb::TlsConfig>,
    client_cert: Option<(String, String)>,
) -> encore_sqlproxy::Tls {
    encore_sqlproxy::Tls {
        server_ca: config.and_then(|t| t.server_ca_cert.clone()),
        required: true,
        verify_hostname: !config.is_some_and(|t| t.disable_tls_hostname_verification),
        verify_ca: !config.is_some_and(|t| t.disable_ca_validation),
        client_identity: client_cert.map(|(cert, key)| encore_sqlproxy::ClientIdentity {
            cert,
            key: key.into_bytes(),
        }),
    }
}

/// The databases of a cluster, by Encore name.
fn databases_of(
    cluster: pb::ClickHouseCluster,
    creds: &pb::infrastructure::Credentials,
    secrets: &secrets::Manager,
    instruments: &Instruments,
    lifecycle: &Lifecycle,
    hosted_service: Option<&str>,
) -> anyhow::Result<Vec<(EncoreName, Database)>> {
    let server = cluster
        .servers
        .iter()
        .find(|s| s.kind() == pb::ServerKind::Primary)
        .or_else(|| cluster.servers.first());
    let Some(server) = server else {
        tracing::warn!(
            "ClickHouse cluster {} has no servers, skipping",
            cluster.rid
        );
        return Ok(Vec::new());
    };
    let url = url::Url::parse(&server.url)
        .with_context(|| format!("ClickHouse server {}: URL {:?}", server.rid, server.url))?;
    let host = url.host_str().unwrap_or_default().to_string();
    let port = url.port_or_known_default().unwrap_or(8123);

    let user = |rid: &str| -> anyhow::Result<Option<Credentials>> {
        if rid.is_empty() {
            return Ok(None);
        }
        let u = creds
            .clickhouse_users
            .iter()
            .find(|u| u.rid == rid)
            .with_context(|| format!("ClickHouse user {rid} not found in the credentials"))?;
        let password = match &u.password {
            Some(data) => {
                let secret = secrets.load(data.clone());
                let bytes = secret
                    .get()
                    .with_context(|| format!("resolve ClickHouse user {rid}'s password"))?;
                String::from_utf8(bytes.to_vec())
                    .with_context(|| format!("ClickHouse user {rid}'s password is not UTF-8"))?
            }
            None => String::new(),
        };
        Ok(Some(Credentials {
            user: u.username.clone(),
            password,
        }))
    };
    let client_cert = |users: &[&str]| -> anyhow::Result<Option<(String, String)>> {
        for rid in users.iter().filter(|r| !r.is_empty()) {
            let Some(u) = creds.clickhouse_users.iter().find(|u| u.rid == *rid) else {
                continue;
            };
            let Some(cert_rid) = &u.client_cert_rid else {
                continue;
            };
            let cert = creds
                .client_certs
                .iter()
                .find(|c| &c.rid == cert_rid)
                .with_context(|| format!("client certificate {cert_rid} not found"))?;
            let key = match &cert.key {
                Some(data) => {
                    let secret = secrets.load(data.clone());
                    String::from_utf8(secret.get()?.to_vec())?
                }
                None => String::new(),
            };
            return Ok(Some((cert.cert.clone(), key)));
        }
        Ok(None)
    };

    let mut out = Vec::new();
    for db in cluster.databases {
        let users = [
            user(&db.read_user_rid)?,
            user(&db.write_user_rid)?,
            user(&db.admin_user_rid)?,
        ];
        let tls = crate::tls::client_config(&tls(
            server.tls_config.as_ref(),
            client_cert(&[&db.read_user_rid, &db.write_user_rid, &db.admin_user_rid])?,
        ))
        .with_context(|| format!("ClickHouse database {}: its TLS", db.encore_name))?;
        let client = Client::new(ClientConfig {
            url: server.url.clone(),
            tls: Some(tls),
            max_connections: usize::try_from(db.max_connections).unwrap_or(0),
            credentials: None,
        })
        .with_context(|| format!("ClickHouse database {}", db.encore_name))?;
        let name: EncoreName = db.encore_name.clone().into();
        let role = hosted_service
            .and_then(|s| db.service_roles.get(s))
            .filter(|r| !r.is_empty())
            .cloned();
        out.push((
            name.clone(),
            Database::new(
                name,
                Reach {
                    client,
                    cloud_name: db.cloud_name,
                    users,
                    role,
                    host: host.clone(),
                    port,
                },
                instruments.clone(),
                lifecycle.clone(),
            ),
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tls_tests {
    use super::{pb, tls};

    #[test]
    fn a_server_without_a_tls_config_is_verified_in_full() {
        let tls = tls(None, None);
        assert!(tls.verify_ca && tls.verify_hostname);
        assert!(tls.server_ca.is_none() && tls.client_identity.is_none());
    }

    #[test]
    fn the_name_check_is_turned_off_alone() {
        let config = pb::TlsConfig {
            server_ca_cert: Some("ca".into()),
            disable_tls_hostname_verification: true,
            ..Default::default()
        };
        let tls = tls(Some(&config), None);
        assert!(tls.verify_ca && !tls.verify_hostname);
        assert_eq!(tls.server_ca.as_deref(), Some("ca"));
    }

    /// A certificate whatever issued it, but still for the server's name:
    /// one for any other name is refused unless that check is off too.
    #[test]
    fn the_issuer_check_is_turned_off_alone() {
        let config = pb::TlsConfig {
            disable_ca_validation: true,
            ..Default::default()
        };
        let tls = tls(Some(&config), None);
        assert!(!tls.verify_ca && tls.verify_hostname);
    }

    #[test]
    fn both_checks_are_turned_off_together() {
        let config = pb::TlsConfig {
            disable_ca_validation: true,
            disable_tls_hostname_verification: true,
            ..Default::default()
        };
        let tls = tls(Some(&config), None);
        assert!(!tls.verify_ca && !tls.verify_hostname);
    }

    #[test]
    fn the_users_certificate_is_presented() {
        let tls = tls(None, Some(("cert".into(), "key".into())));
        let identity = tls.client_identity.expect("a client identity");
        assert_eq!(identity.cert, "cert");
        assert_eq!(identity.key, b"key");
    }
}
