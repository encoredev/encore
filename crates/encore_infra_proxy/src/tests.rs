use pgdog::embed::pgdog_config::{
    AuthType, PoolerMode, QueryParserLevel, ServerAuth, TlsVerifyMode,
};

use super::*;

fn embedded(value: &str) -> pb::SecretData {
    pb::SecretData {
        source: Some(pb::secret_data::Source::Embedded(value.as_bytes().to_vec())),
        ..Default::default()
    }
}

/// A runtime config with `users` (as `users_prod`, up to 20 connections) on
/// `host`, reached as the role `app` over the given TLS settings.
fn runtime(host: &str, tls: Option<pb::TlsConfig>) -> pb::RuntimeConfig {
    pb::RuntimeConfig {
        infra: Some(pb::Infrastructure {
            resources: Some(pb::infrastructure::Resources {
                sql_clusters: vec![pb::SqlCluster {
                    rid: "cluster".into(),
                    servers: vec![pb::SqlServer {
                        rid: "server".into(),
                        host: host.into(),
                        kind: pb::ServerKind::Primary as i32,
                        tls_config: tls,
                    }],
                    databases: vec![pb::SqlDatabase {
                        rid: "db".into(),
                        encore_name: "users".into(),
                        cloud_name: "users_prod".into(),
                        conn_pools: vec![pb::SqlConnectionPool {
                            role_rid: "role".into(),
                            min_connections: 2,
                            max_connections: 20,
                            ..Default::default()
                        }],
                    }],
                }],
                ..Default::default()
            }),
            credentials: Some(pb::infrastructure::Credentials {
                sql_roles: vec![pb::SqlRole {
                    rid: "role".into(),
                    username: "app".into(),
                    password: Some(embedded("hunter2")),
                    client_cert_rid: None,
                    ..Default::default()
                }],
                ..Default::default()
            }),
        }),
        ..Default::default()
    }
}

fn mapped(cfg: &pb::RuntimeConfig) -> (ConfigAndUsers, tempfile::TempDir) {
    let files = tempfile::tempdir().unwrap();
    let config = pgdog_config(cfg, files.path()).unwrap();
    (config, files)
}

#[test]
fn a_database_is_served_under_its_encore_name_as_its_role() {
    let (config, _files) = mapped(&runtime("db.internal:6543", None));

    let db = &config.config.databases[0];
    assert_eq!(db.name, "users");
    assert_eq!((db.host.as_str(), db.port), ("db.internal", 6543));
    assert_eq!(db.database_name.as_deref(), Some("users_prod"));
    // One of the 20 is PgDog's LISTEN connection.
    assert_eq!((db.min_pool_size, db.pool_size), (Some(2), Some(19)));

    let user = &config.users.users[0];
    assert_eq!(user.name, PLACEHOLDER_SQL_USERNAME);
    assert_eq!(user.database, "users");
    assert_eq!(user.server_user.as_deref(), Some("app"));
    assert_eq!(user.server_password.as_deref(), Some("hunter2"));
}

#[test]
fn logical_pools_share_the_writers_upstream_budget() {
    let mut cfg = runtime("db.internal", None);
    let resources = cfg.infra.as_mut().unwrap().resources.as_mut().unwrap();
    let pools = &mut resources.sql_clusters[0].databases[0].conn_pools;
    pools[0].access_mode = pb::SqlAccessMode::Write as i32;
    for mode in [pb::SqlAccessMode::Read, pb::SqlAccessMode::Admin] {
        pools.insert(
            0,
            pb::SqlConnectionPool {
                access_mode: mode as i32,
                role_rid: "role".into(),
                ..Default::default()
            },
        );
    }
    let (config, _files) = mapped(&cfg);
    assert_eq!(config.config.databases.len(), 1);
    assert_eq!(config.users.users.len(), 1);
    assert_eq!(config.config.databases[0].pool_size, Some(19));
}

#[test]
fn replica_has_its_own_route_and_reader_budget() {
    let mut cfg = runtime("primary.internal", None);
    let cluster = &mut cfg
        .infra
        .as_mut()
        .unwrap()
        .resources
        .as_mut()
        .unwrap()
        .sql_clusters[0];
    cluster.servers.push(pb::SqlServer {
        kind: pb::ServerKind::ReadReplica as i32,
        host: "read.internal".into(),
        ..Default::default()
    });
    let pools = &mut cluster.databases[0].conn_pools;
    pools[0].access_mode = pb::SqlAccessMode::Write as i32;
    pools.push(pb::SqlConnectionPool {
        role_rid: "role".into(),
        access_mode: pb::SqlAccessMode::Read as i32,
        max_connections: 5,
        ..Default::default()
    });
    let (config, _files) = mapped(&cfg);
    let routes = &config.config.databases;
    assert_eq!(routes.len(), 2);
    assert_eq!(routes[0].pool_size, Some(19));
    assert_eq!(routes[1].pool_size, Some(4));
    assert_eq!(routes[1].name, "replica:users");
    assert_eq!(routes[1].host, "read.internal");
    assert_eq!(routes[1].database_name.as_deref(), Some("users_prod"));
    assert_eq!(config.users.users[1].database, "replica:users");
}

#[test]
fn clients_are_trusted_and_pooled_per_transaction() {
    let (config, _files) = mapped(&runtime("db.internal", None));

    let general = &config.config.general;
    assert_eq!(general.auth_type, AuthType::Trust);
    assert_eq!(general.pooler_mode, PoolerMode::Transaction);
    assert!(general.pub_sub_channel_size > 0, "LISTEN/NOTIFY is on");
    // What finds a session advisory lock, so its client keeps its server
    // connection.
    assert_eq!(
        general.query_parser,
        QueryParserLevel::SessionControlAndLocks
    );
}

#[test]
fn a_server_connection_whose_server_is_gone_is_given_up_on() {
    let (config, _files) = mapped(&runtime("db.internal", None));

    let tcp = &config.config.tcp;
    assert!(tcp.keepalive());
    assert_eq!(tcp.time(), Some(std::time::Duration::from_secs(15)));
    assert_eq!(tcp.interval(), Some(std::time::Duration::from_secs(15)));
    assert_eq!(tcp.retries(), Some(9));
}

#[test]
fn the_config_passes_pgdogs_own_checks() {
    let (mut config, _files) = mapped(&runtime("db.internal", None));
    config.check().unwrap();
}

#[test]
fn a_gcp_iam_role_has_pgdog_fetch_its_token() {
    let mut cfg = runtime(
        "10.0.0.3",
        Some(pb::TlsConfig {
            server_ca_cert: Some("-----BEGIN CERTIFICATE-----\n".into()),
            disable_tls_hostname_verification: true,
            ..Default::default()
        }),
    );
    let role = &mut cfg
        .infra
        .as_mut()
        .unwrap()
        .credentials
        .as_mut()
        .unwrap()
        .sql_roles[0];
    role.username = "app@project.iam".into();
    role.auth_method = pb::SqlAuthMethod::GcpIam as i32;

    let (mut config, _files) = mapped(&cfg);

    let user = &config.users.users[0];
    assert_eq!(user.server_user.as_deref(), Some("app@project.iam"));
    assert_eq!(user.server_auth, ServerAuth::GcpIam);
    assert_eq!(user.server_password, None);
    assert_eq!(
        config.config.databases[0].tls.tls_verify,
        Some(TlsVerifyMode::VerifyCa)
    );
    config.check().unwrap();
}

/// Without a CA, the server a token is sent to is verified against the
/// system's roots: PgDog loads them for a verifying mode with no CA file.
/// Only a config that turns CA validation off sends it to a server nothing
/// vouches for.
#[test]
fn a_gcp_iam_role_without_a_ca_verifies_its_server_against_the_systems_roots() {
    let mode = |tls: pb::TlsConfig| {
        let mut cfg = runtime("10.0.0.3", Some(tls));
        let role = &mut cfg
            .infra
            .as_mut()
            .unwrap()
            .credentials
            .as_mut()
            .unwrap()
            .sql_roles[0];
        role.auth_method = pb::SqlAuthMethod::GcpIam as i32;

        let (config, _files) = mapped(&cfg);
        let tls = &config.config.databases[0].tls;
        assert_eq!(tls.tls_server_ca_certificate, None);
        tls.tls_verify
    };

    assert_eq!(
        mode(pb::TlsConfig::default()),
        Some(TlsVerifyMode::VerifyFull)
    );
    assert_eq!(
        mode(pb::TlsConfig {
            disable_tls_hostname_verification: true,
            ..Default::default()
        }),
        Some(TlsVerifyMode::VerifyCa)
    );
    assert_eq!(
        mode(pb::TlsConfig {
            disable_ca_validation: true,
            ..Default::default()
        }),
        Some(TlsVerifyMode::Require)
    );
}

#[test]
fn a_gcp_iam_role_without_tls_is_refused() {
    let mut cfg = runtime("10.0.0.3", None);
    let role = &mut cfg
        .infra
        .as_mut()
        .unwrap()
        .credentials
        .as_mut()
        .unwrap()
        .sql_roles[0];
    role.auth_method = pb::SqlAuthMethod::GcpIam as i32;

    let files = tempfile::tempdir().unwrap();
    let err = format!("{:#}", pgdog_config(&cfg, files.path()).unwrap_err());
    assert!(err.contains("takes TLS"), "{err}");
}

#[test]
fn every_database_gets_its_own_pool_and_user() {
    let mut cfg = runtime("db.internal", None);
    let resources = cfg.infra.as_mut().unwrap().resources.as_mut().unwrap();
    let mut billing = resources.sql_clusters[0].databases[0].clone();
    billing.encore_name = "billing".into();
    billing.cloud_name = "billing_prod".into();
    resources.sql_clusters[0].databases.push(billing);

    let (mut config, _files) = mapped(&cfg);

    let names: Vec<_> = config.config.databases.iter().map(|d| &d.name).collect();
    assert_eq!(names, ["users", "billing"]);
    let users: Vec<_> = config
        .users
        .users
        .iter()
        .map(|u| (u.name.as_str(), u.database.as_str()))
        .collect();
    assert_eq!(users, [("encore", "users"), ("encore", "billing")]);
    config.check().unwrap();
}

#[test]
fn a_pool_without_a_maximum_takes_pgdogs_default() {
    let mut cfg = runtime("db.internal", None);
    let resources = cfg.infra.as_mut().unwrap().resources.as_mut().unwrap();
    resources.sql_clusters[0].databases[0].conn_pools[0].max_connections = 0;

    let (config, _files) = mapped(&cfg);

    assert_eq!(config.config.databases[0].pool_size, None);
}

#[test]
fn a_server_without_tls_config_is_reached_in_the_clear() {
    let (config, _files) = mapped(&runtime("db.internal", None));
    assert_eq!(
        config.config.databases[0].tls.tls_verify,
        Some(TlsVerifyMode::Disabled)
    );
}

#[test]
fn a_server_ca_is_verified_against_and_written_for_pgdog_to_read() {
    let tls = pb::TlsConfig {
        server_ca_cert: Some("ca pem".into()),
        ..Default::default()
    };
    let (config, _files) = mapped(&runtime("db.internal", Some(tls)));

    let tls = &config.config.databases[0].tls;
    assert_eq!(tls.tls_verify, Some(TlsVerifyMode::VerifyFull));
    let ca = tls.tls_server_ca_certificate.as_ref().unwrap();
    assert_eq!(std::fs::read_to_string(ca).unwrap(), "ca pem");
}

#[test]
fn tls_verification_follows_the_servers_tls_config() {
    let mode = |tls: pb::TlsConfig| {
        let (config, _files) = mapped(&runtime("db.internal", Some(tls)));
        let tls = &config.config.databases[0].tls;
        (tls.tls_verify, tls.tls_server_ca_certificate.is_some())
    };
    let ca = || Some("ca pem".to_string());

    assert_eq!(
        mode(pb::TlsConfig {
            server_ca_cert: ca(),
            disable_tls_hostname_verification: true,
            ..Default::default()
        }),
        (Some(TlsVerifyMode::VerifyCa), true)
    );
    // An unchecked CA is not handed to PgDog, which would still parse it.
    assert_eq!(
        mode(pb::TlsConfig {
            server_ca_cert: ca(),
            disable_ca_validation: true,
            ..Default::default()
        }),
        (Some(TlsVerifyMode::Require), false)
    );
    // Without a CA, TLS when the server offers it, as libpq's `prefer`.
    assert_eq!(
        mode(pb::TlsConfig::default()),
        (Some(TlsVerifyMode::Prefer), false)
    );
    // ...unless the config requires it, as libpq's `require`.
    assert_eq!(
        mode(pb::TlsConfig {
            require_tls: true,
            ..Default::default()
        }),
        (Some(TlsVerifyMode::Require), false)
    );
}

#[cfg(unix)]
#[test]
fn the_roles_client_key_is_readable_by_the_proxy_alone() {
    use std::os::unix::fs::PermissionsExt;

    let mut cfg = runtime("db.internal", Some(pb::TlsConfig::default()));
    let creds = cfg.infra.as_mut().unwrap().credentials.as_mut().unwrap();
    creds.sql_roles[0].client_cert_rid = Some("cert".into());
    creds.client_certs.push(pb::ClientCert {
        rid: "cert".into(),
        cert: "cert pem".into(),
        key: Some(embedded("-----BEGIN PRIVATE KEY-----\nkey\n")),
    });

    let (config, _files) = mapped(&cfg);

    let tls = &config.config.databases[0].tls;
    let cert = tls.tls_server_certificate.as_ref().unwrap();
    let key = tls.tls_server_private_key.as_ref().unwrap();
    assert_eq!(std::fs::read_to_string(cert).unwrap(), "cert pem");
    let mode = std::fs::metadata(key).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let dir_mode = std::fs::metadata(key.parent().unwrap())
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(dir_mode & 0o777, 0o700);
}

#[test]
fn a_unix_socket_server_is_refused() {
    let files = tempfile::tempdir().unwrap();
    let err = pgdog_config(&runtime("/var/run/postgresql", None), files.path())
        .unwrap_err()
        .to_string();
    assert!(err.contains("TCP only"), "{err}");
}

#[test]
fn a_password_that_does_not_resolve_is_an_error_naming_the_database() {
    let mut cfg = runtime("db.internal", None);
    let creds = cfg.infra.as_mut().unwrap().credentials.as_mut().unwrap();
    creds.sql_roles[0].password = Some(pb::SecretData {
        source: Some(pb::secret_data::Source::Env("NO_SUCH_VARIABLE_42".into())),
        ..Default::default()
    });
    let files = tempfile::tempdir().unwrap();

    let err = format!("{:#}", pgdog_config(&cfg, files.path()).unwrap_err());

    assert!(err.contains("database \"users\""), "{err}");
    assert!(err.contains("password"), "{err}");
}
