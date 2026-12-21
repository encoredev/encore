use std::cell::RefCell;

use tokio_postgres::config::Host;

use super::*;

fn embedded(value: &str) -> pb::SecretData {
    pb::SecretData {
        source: Some(pb::secret_data::Source::Embedded(value.as_bytes().to_vec())),
        ..Default::default()
    }
}

/// Resolves embedded secrets only, as a service's placeholder credentials are.
fn resolve_embedded(data: &pb::SecretData) -> anyhow::Result<Vec<u8>> {
    match &data.source {
        Some(pb::secret_data::Source::Embedded(bytes)) => Ok(bytes.clone()),
        _ => anyhow::bail!("not an embedded secret"),
    }
}

fn server(host: &str, tls_config: Option<pb::TlsConfig>) -> pb::SqlServer {
    pb::SqlServer {
        rid: "server".into(),
        host: host.into(),
        kind: pb::ServerKind::Primary as i32,
        tls_config,
    }
}

fn database(pools: Vec<pb::SqlConnectionPool>) -> pb::SqlDatabase {
    pb::SqlDatabase {
        rid: "db".into(),
        encore_name: "orders".into(),
        cloud_name: "orders_prod".into(),
        conn_pools: pools,
    }
}

#[allow(deprecated)] // legacy configuration fixtures
fn pool(role_rid: &str, is_readonly: bool) -> pb::SqlConnectionPool {
    pb::SqlConnectionPool {
        is_readonly,
        role_rid: role_rid.into(),
        min_connections: 2,
        max_connections: 20,
        ..Default::default()
    }
}

fn creds(roles: Vec<pb::SqlRole>) -> pb::infrastructure::Credentials {
    pb::infrastructure::Credentials {
        sql_roles: roles,
        ..Default::default()
    }
}

fn role(rid: &str, username: &str, password: Option<&str>) -> pb::SqlRole {
    pb::SqlRole {
        rid: rid.into(),
        username: username.into(),
        password: password.map(embedded),
        client_cert_rid: None,
        ..Default::default()
    }
}

/// What tokio-postgres dials `db` on `server` with, as the SDK core builds it.
fn backend(
    server: &pb::SqlServer,
    db: &pb::SqlDatabase,
    creds: &pb::infrastructure::Credentials,
    secrets: &ResolveSecret,
) -> anyhow::Result<Option<Backend>> {
    target(server, db, creds, secrets)?
        .map(|target| Backend::new(&target))
        .transpose()
}

/// The default single-pool, single-role setup, against `server`.
fn build(server: &pb::SqlServer) -> anyhow::Result<Option<Backend>> {
    backend(
        server,
        &database(vec![pool("writer", false)]),
        &creds(vec![role("writer", "app", Some("hunter2"))]),
        &resolve_embedded,
    )
}

fn built(server: &pb::SqlServer) -> Backend {
    build(server).unwrap().expect("a backend")
}

fn error(result: anyhow::Result<Option<Backend>>) -> String {
    match result {
        Ok(_) => panic!("expected an error"),
        Err(err) => format!("{err:#}"),
    }
}

#[test]
fn a_backend_connects_as_the_read_write_pools_role() {
    let db = database(vec![pool("reader", true), pool("writer", false)]);
    let creds = creds(vec![
        role("reader", "ro", Some("ro-password")),
        role("writer", "app", Some("hunter2")),
    ]);
    let resolved = RefCell::new(Vec::new());
    let secrets = |data: &pb::SecretData| {
        resolved.borrow_mut().push(data.clone());
        resolve_embedded(data)
    };

    let backend = backend(&server("db.internal", None), &db, &creds, &secrets)
        .unwrap()
        .unwrap();
    let config = &backend.config;
    assert_eq!(config.get_user(), Some("app"));
    assert_eq!(config.get_password(), Some(&b"hunter2"[..]));
    assert_eq!(config.get_dbname(), Some("orders_prod"));
    assert_eq!(config.get_application_name(), Some("encore"));
    assert_eq!(*resolved.borrow(), [embedded("hunter2")]);
}

#[test]
fn a_role_without_a_password_sends_none() {
    let backend = backend(
        &server("db.internal", None),
        &database(vec![pool("writer", false)]),
        &creds(vec![role("writer", "app", None)]),
        &resolve_embedded,
    )
    .unwrap()
    .unwrap();
    assert_eq!(backend.config.get_password(), None);
}

#[test]
fn a_legacy_reader_can_be_the_only_configured_login() {
    let result = backend(
        &server("db.internal", None),
        &database(vec![pool("reader", true)]),
        &creds(vec![role("reader", "ro", None)]),
        &resolve_embedded,
    );
    assert_eq!(result.unwrap().unwrap().config.get_user(), Some("ro"));
}

#[test]
fn admin_can_be_the_only_pool_but_cannot_change_a_shared_login() {
    let admin = pb::SqlConnectionPool {
        access_mode: pb::SqlAccessMode::Admin as i32,
        ..pool("other", false)
    };
    let mut db = database(vec![admin]);
    let server = server("db.internal", None);
    let creds = creds(vec![
        role("writer", "app", None),
        role("other", "other", None),
    ]);
    let admin = backend(&server, &db, &creds, &resolve_embedded)
        .unwrap()
        .unwrap();
    assert_eq!(admin.config.get_user(), Some("other"));

    db.conn_pools.push(pool("writer", false));
    assert_eq!(
        error(backend(&server, &db, &creds, &resolve_embedded)),
        "database orders: primary pools must share a login"
    );
}

#[test]
fn a_pool_whose_role_is_missing_is_an_error() {
    let result = backend(
        &server("db.internal", None),
        &database(vec![pool("writer", false)]),
        &creds(Vec::new()),
        &resolve_embedded,
    );
    assert_eq!(
        error(result),
        "no role found with rid writer for database orders"
    );
}

#[test]
fn a_password_that_does_not_resolve_is_an_error() {
    let result = backend(
        &server("db.internal", None),
        &database(vec![pool("writer", false)]),
        &creds(vec![role("writer", "app", Some("hunter2"))]),
        &|_: &pb::SecretData| anyhow::bail!("no such secret"),
    );
    assert_eq!(error(result), "failed to resolve password: no such secret");
}

#[test]
fn the_host_is_split_from_its_port() {
    let config = built(&server("10.0.0.5:6543", None)).config;
    assert_eq!(config.get_hosts(), [Host::Tcp("10.0.0.5".into())]);
    assert_eq!(config.get_ports(), [6543]);
}

#[test]
fn a_backend_gives_up_on_a_server_that_is_gone() {
    let config = built(&server("db.internal", None)).config;
    assert!(config.get_keepalives());
    assert_eq!(config.get_keepalives_idle(), Duration::from_secs(15));
    assert_eq!(
        config.get_keepalives_interval(),
        Some(Duration::from_secs(15))
    );
    assert_eq!(config.get_keepalives_retries(), Some(9));
    assert_eq!(config.get_connect_timeout(), Some(&Duration::from_secs(10)));
}

#[test]
fn a_host_without_a_port_gets_the_postgres_default() {
    let config = built(&server("db.internal", None)).config;
    assert_eq!(config.get_hosts(), [Host::Tcp("db.internal".into())]);
    assert_eq!(config.get_ports(), [5432]);
}

#[cfg(unix)]
#[test]
fn an_absolute_path_is_a_unix_socket() {
    let config = built(&server("/var/run/postgresql", None)).config;
    assert_eq!(
        config.get_hosts(),
        [Host::Unix("/var/run/postgresql".into())]
    );
}

/// A backend dials a Unix socket in plain text: tokio-postgres asks its TLS
/// connector for one with no host name, which must not fail the connection.
#[cfg(unix)]
#[tokio::test]
async fn a_backend_connects_over_a_unix_socket() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let dir = std::env::temp_dir().join(format!("encore-sqlproxy-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let listener =
        tokio::net::UnixListener::bind(dir.join(format!(".s.PGSQL.{DEFAULT_PORT}"))).unwrap();
    // A server that trusts anyone: it reads the startup message, then
    // answers AuthenticationOk and ReadyForQuery.
    let accept = async {
        let (mut stream, _) = listener.accept().await?;
        let len = stream.read_i32().await?;
        let mut startup = vec![0; len as usize - 4];
        stream.read_exact(&mut startup).await?;
        stream.write_all(b"R\0\0\0\x08\0\0\0\0").await?;
        stream.write_all(b"Z\0\0\0\x05I").await?;
        Ok::<_, std::io::Error>(stream)
    };

    let backend = built(&server(dir.to_str().unwrap(), None));
    let (accepted, connected) = tokio::join!(accept, backend.config.connect(backend.tls));
    std::fs::remove_dir_all(&dir).unwrap();
    let (_client, _connection) = connected.unwrap();
    accepted.unwrap();
}

#[test]
fn an_ipv6_address_is_read_bare_or_in_brackets() {
    let hosts_and_ports = |host: &str| {
        let config = built(&server(host, None)).config;
        (config.get_hosts().to_vec(), config.get_ports().to_vec())
    };
    let ipv6 = || vec![Host::Tcp("::1".into())];
    assert_eq!(hosts_and_ports("[::1]:6543"), (ipv6(), vec![6543]));
    assert_eq!(hosts_and_ports("[::1]"), (ipv6(), vec![5432]));
    assert_eq!(hosts_and_ports("::1"), (ipv6(), vec![5432]));
}

#[test]
fn a_negative_limit_is_unset() {
    let mut writer = pool("writer", false);
    writer.min_connections = -1;
    writer.max_connections = -1;
    let target = target(
        &server("db.internal", None),
        &database(vec![writer]),
        &creds(vec![role("writer", "app", None)]),
        &resolve_embedded,
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        target.pool,
        PoolLimits {
            min_conns: 0,
            max_conns: 0
        }
    );
}

#[test]
fn a_gcp_iam_role_resolves_no_password() {
    let mut role = role("writer", "app@project.iam", Some("unused"));
    role.auth_method = pb::SqlAuthMethod::GcpIam as i32;
    let target = target(
        &server("10.0.0.3", None),
        &database(vec![pool("writer", false)]),
        &creds(vec![role]),
        &|_: &pb::SecretData| -> anyhow::Result<Vec<u8>> { panic!("nothing to resolve") },
    )
    .unwrap()
    .unwrap();
    assert_eq!(target.auth, Auth::GcpIam);
    assert_eq!(target.user, "app@project.iam");
}

#[test]
fn only_the_infra_proxy_dials_with_gcp_iam() {
    let mut role = role("writer", "app@project.iam", None);
    role.auth_method = pb::SqlAuthMethod::GcpIam as i32;
    let result = backend(
        &server("10.0.0.3", None),
        &database(vec![pool("writer", false)]),
        &creds(vec![role]),
        &resolve_embedded,
    );
    assert!(error(result).contains("only the infra proxy"));
}

#[test]
fn a_target_prints_without_its_password() {
    let target = target(
        &server("db.internal", None),
        &database(vec![pool("writer", false)]),
        &creds(vec![role("writer", "app", Some("hunter2"))]),
        &resolve_embedded,
    )
    .unwrap()
    .unwrap();
    let printed = format!("{target:?}");
    assert!(printed.contains("app"), "{printed}");
    assert!(!printed.contains("hunter2"), "{printed}");
}

#[test]
fn an_unparsable_port_is_an_error() {
    assert_eq!(
        error(build(&server("db.internal:postgres", None))),
        "invalid port: invalid digit found in string"
    );
}

#[test]
fn tls_follows_the_servers_tls_config() {
    let without = built(&server("db.internal", None));
    assert_eq!(without.config.get_ssl_mode(), SslMode::Disable);

    let without_a_ca = built(&server("db.internal", Some(pb::TlsConfig::default())));
    assert_eq!(without_a_ca.config.get_ssl_mode(), SslMode::Prefer);

    // A server the config requires TLS of is refused if it doesn't offer it,
    // CA or not: libpq's `sslmode=require`.
    let required = built(&server(
        "db.internal",
        Some(pb::TlsConfig {
            disable_ca_validation: true,
            disable_tls_hostname_verification: true,
            require_tls: true,
            ..Default::default()
        }),
    ));
    assert_eq!(required.config.get_ssl_mode(), SslMode::Require);
}

#[test]
fn an_unparsable_server_ca_is_an_error() {
    let tls = pb::TlsConfig {
        server_ca_cert: Some("not a certificate".into()),
        ..Default::default()
    };
    let message = error(build(&server("db.internal", Some(tls))));
    assert!(
        message.starts_with("unable to parse server ca certificate"),
        "{message}"
    );
}

#[test]
fn a_role_whose_client_certificate_is_missing_is_an_error() {
    let mut writer = role("writer", "app", None);
    writer.client_cert_rid = Some("cert".into());
    let result = backend(
        &server("db.internal", None),
        &database(vec![pool("writer", false)]),
        &creds(vec![writer]),
        &resolve_embedded,
    );
    assert_eq!(
        error(result),
        "no client certificate found with rid cert for database orders"
    );
}

/// An X.509 v1 certificate, as LibreSSL's `openssl req -x509` makes, with a
/// PKCS#1 key.
#[test]
fn a_pkcs1_client_key_is_read() {
    let tls = Tls {
        server_ca: None,
        verify_hostname: true,
        verify_ca: true,
        required: false,
        client_identity: Some(ClientIdentity {
            cert: include_str!("testdata/client-pkcs1.crt").into(),
            key: include_bytes!("testdata/client-pkcs1.key").to_vec(),
        }),
    };
    assert!(
        tls::client_config(&tls)
            .unwrap()
            .client_auth_cert_resolver
            .has_certs()
    );
}

#[test]
fn an_unparsable_client_key_is_an_error() {
    let tls = Tls {
        server_ca: None,
        verify_hostname: true,
        verify_ca: true,
        required: false,
        client_identity: Some(ClientIdentity {
            cert: include_str!("testdata/client-pkcs1.crt").into(),
            key: b"-----BEGIN PRIVATE KEY-----\n...".to_vec(),
        }),
    };
    let message = format!("{:#}", tls::client_config(&tls).unwrap_err());
    assert!(
        message.starts_with("failed to parse client certificate key"),
        "{message}"
    );
}

#[test]
fn the_primary_is_the_server_dialed() {
    let replica = pb::SqlServer {
        kind: pb::ServerKind::ReadReplica as i32,
        ..server("replica", None)
    };
    let cluster = pb::SqlCluster {
        rid: "cluster".into(),
        servers: vec![replica.clone(), server("primary", None)],
        databases: Vec::new(),
    };
    assert_eq!(
        primary_server(&cluster).map(|s| s.host.as_str()),
        Some("primary")
    );

    let replicas_only = pb::SqlCluster {
        servers: vec![replica],
        ..cluster
    };
    assert!(primary_server(&replicas_only).is_none());
}

#[test]
fn a_read_only_pool_connects_to_a_read_replica_then_a_hot_standby() {
    let of_kind = |host: &str, kind: pb::ServerKind| pb::SqlServer {
        kind: kind as i32,
        ..server(host, None)
    };
    let cluster = pb::SqlCluster {
        rid: "cluster".into(),
        servers: vec![
            server("primary", None),
            of_kind("standby", pb::ServerKind::HotStandby),
            of_kind("replica", pb::ServerKind::ReadReplica),
        ],
        databases: Vec::new(),
    };
    let host = |cluster: &pb::SqlCluster| read_only_server(cluster).map(|s| s.host.clone());
    assert_eq!(host(&cluster).as_deref(), Some("replica"));

    let mut standby_only = cluster.clone();
    standby_only.servers.pop();
    assert_eq!(host(&standby_only).as_deref(), Some("standby"));

    standby_only.servers.pop();
    assert_eq!(host(&standby_only), None);
}

#[test]
fn a_read_only_target_is_its_pools_role_and_limits() {
    let db = database(vec![
        pool("writer", false),
        pb::SqlConnectionPool {
            min_connections: 1,
            max_connections: 4,
            ..pool("reader", true)
        },
    ]);
    let creds = creds(vec![
        role("writer", "app", Some("w")),
        role("reader", "app_ro", Some("r")),
    ]);
    let target = read_only_target(
        &server("replica:5433", None),
        &db,
        &creds,
        &resolve_embedded,
    )
    .unwrap()
    .expect("a read-only target");
    assert_eq!((target.host.as_str(), target.port), ("replica", 5433));
    assert_eq!(target.user, "app_ro");
    assert_eq!(target.auth, Auth::Password(Some(b"r".to_vec())));
    assert_eq!(
        target.pool,
        PoolLimits {
            min_conns: 1,
            max_conns: 4
        }
    );

    let without = database(vec![pool("writer", false)]);
    assert!(
        read_only_target(
            &server("replica", None),
            &without,
            &creds,
            &resolve_embedded
        )
        .unwrap()
        .is_none()
    );
}

fn resolved(server: &pb::SqlServer, creds: &pb::infrastructure::Credentials) -> Target {
    target(
        server,
        &database(vec![pool("writer", false)]),
        creds,
        &resolve_embedded,
    )
    .unwrap()
    .expect("a target")
}

#[test]
fn a_target_is_the_database_as_plain_values() {
    let tls = pb::TlsConfig {
        server_ca_cert: Some("ca pem".into()),
        disable_tls_hostname_verification: true,
        ..Default::default()
    };
    let target = resolved(
        &server("10.0.0.5:6543", Some(tls)),
        &creds(vec![role("writer", "app", Some("hunter2"))]),
    );

    assert_eq!((target.host.as_str(), target.port), ("10.0.0.5", 6543));
    assert_eq!(target.dbname, "orders_prod");
    assert_eq!(target.user, "app");
    assert_eq!(target.auth, Auth::Password(Some(b"hunter2".to_vec())));
    assert_eq!(
        target.tls,
        Some(Tls {
            server_ca: Some("ca pem".into()),
            verify_hostname: false,
            verify_ca: true,
            required: false,
            client_identity: None,
        })
    );
    assert_eq!(
        target.pool,
        PoolLimits {
            min_conns: 2,
            max_conns: 20
        }
    );
}

#[test]
fn a_target_without_tls_config_is_unencrypted() {
    let target = resolved(
        &server("db.internal", None),
        &creds(vec![role("writer", "app", None)]),
    );
    assert_eq!(target.port, DEFAULT_PORT);
    assert_eq!(target.tls, None);
    assert!(!target.is_unix_socket());
}

#[test]
fn a_target_carries_the_roles_client_identity_as_configured() {
    let mut creds = creds(vec![pb::SqlRole {
        client_cert_rid: Some("cert".into()),
        ..role("writer", "app", None)
    }]);
    creds.client_certs.push(pb::ClientCert {
        rid: "cert".into(),
        cert: "cert pem".into(),
        key: Some(embedded("key pem")),
    });

    let target = resolved(
        &server("db.internal", Some(pb::TlsConfig::default())),
        &creds,
    );

    let identity = target.tls.unwrap().client_identity.unwrap();
    assert_eq!(identity.cert, "cert pem");
    assert_eq!(identity.key, b"key pem");
}
