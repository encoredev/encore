use std::net::SocketAddr;
use std::time::Duration;

use encore_runtimecfg::slice;
use postgres_protocol::message::startup::{StartupData, StartupRequest};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use super::*;

/// A manager built from the slice the supervisor hands a service when its
/// container runs the infra proxy on `infra_proxy`. The app has one database,
/// `users`, which the deployment names `users_prod` on its server; its pool
/// names the role `svc_users` for the service `users`.
fn manager(infra_proxy: SocketAddr) -> Manager {
    manager_hosting(infra_proxy, None)
}

/// [`manager`], in a process hosting `hosted_service`.
fn manager_hosting(infra_proxy: SocketAddr, hosted_service: Option<&str>) -> Manager {
    manager_configured(infra_proxy, hosted_service, None)
}

/// [`manager`], in a process hosting `hosted_service`, its connections
/// reporting `application_name`.
fn manager_configured(
    infra_proxy: SocketAddr,
    hosted_service: Option<&str>,
    application_name: Option<&str>,
) -> Manager {
    manager_with_cluster(infra_proxy, hosted_service, application_name, |_| {})
}

fn manager_with_cluster(
    infra_proxy: SocketAddr,
    hosted_service: Option<&str>,
    application_name: Option<&str>,
    customize: impl FnOnce(&mut pb::SqlCluster),
) -> Manager {
    let mut injected = pb::RuntimeConfig {
        infra: Some(pb::Infrastructure {
            resources: Some(pb::infrastructure::Resources {
                sql_clusters: vec![pb::SqlCluster {
                    rid: "cluster".into(),
                    servers: vec![pb::SqlServer {
                        rid: "server".into(),
                        host: "db.internal:5432".into(),
                        kind: pb::ServerKind::Primary as i32,
                        tls_config: Some(pb::TlsConfig::default()),
                    }],
                    databases: vec![pb::SqlDatabase {
                        rid: "db".into(),
                        encore_name: "users".into(),
                        cloud_name: "users_prod".into(),
                        conn_pools: vec![
                            pb::SqlConnectionPool {
                                role_rid: "role".into(),
                                access_mode: pb::SqlAccessMode::Admin as i32,
                                service_roles: [
                                    ("mixed".into(), "admin_svc_mixed".into()),
                                    ("owner".into(), "admin_svc_owner".into()),
                                ]
                                .into(),
                                ..Default::default()
                            },
                            pb::SqlConnectionPool {
                                role_rid: "role".into(),
                                access_mode: pb::SqlAccessMode::Read as i32,
                                service_roles: [
                                    ("mixed".into(), "read_svc_mixed".into()),
                                    ("reports".into(), "read_svc_reports".into()),
                                ]
                                .into(),
                                ..Default::default()
                            },
                            pb::SqlConnectionPool {
                                role_rid: "role".into(),
                                access_mode: pb::SqlAccessMode::Write as i32,
                                service_roles: [
                                    ("users".into(), "svc_users".into()),
                                    ("mixed".into(), "svc_mixed".into()),
                                    ("reports".into(), "read_svc_reports".into()),
                                ]
                                .into(),
                                ..Default::default()
                            },
                        ],
                    }],
                }],
                ..Default::default()
            }),
            credentials: Some(pb::infrastructure::Credentials {
                sql_roles: vec![pb::SqlRole {
                    rid: "role".into(),
                    username: "app".into(),
                    password: Some(pb::SecretData {
                        source: Some(pb::secret_data::Source::Embedded(b"hunter2".to_vec())),
                        ..Default::default()
                    }),
                    client_cert_rid: None,
                    ..Default::default()
                }],
                ..Default::default()
            }),
        }),
        ..Default::default()
    };
    customize(
        &mut injected
            .infra
            .as_mut()
            .unwrap()
            .resources
            .as_mut()
            .unwrap()
            .sql_clusters[0],
    );
    let addrs = slice::Addresses {
        sql: Some(infra_proxy.to_string()),
        ..Default::default()
    };
    let infra = slice::for_service(&injected, hosted_service.unwrap_or("svc"), &addrs)
        .infra
        .unwrap_or_default();

    let secrets = secrets::Manager::new(vec![], &[]);
    ManagerConfig {
        clusters: infra.resources.unwrap_or_default().sql_clusters,
        creds: &infra.credentials.unwrap_or_default(),
        secrets: &secrets,
        telemetry: telemetry::Pipeline::noop(),
        meters: None,
        runtime: tokio::runtime::Handle::current(),
        resolver: None,
        instance_strategy: crate::resolver::InstanceStrategy::SharedDefault,
        retry_connects: true,
        hosted_service: hosted_service.map(str::to_string),
        application_name: application_name.map(str::to_string),
        test_data: None,
    }
    .build()
    .unwrap()
}

/// Reads the startup message a client sends on `stream`.
async fn read_startup(stream: &mut TcpStream) -> StartupData {
    let mut buf = bytes::BytesMut::new();
    loop {
        match StartupRequest::parse_without_tag(&mut buf).unwrap() {
            Some(StartupRequest::Startup(params)) => return StartupData::parse(params).unwrap(),
            Some(_) => panic!("expected a startup message"),
            None => assert_ne!(stream.read_buf(&mut buf).await.unwrap(), 0),
        }
    }
}

#[tokio::test]
async fn clients_reach_the_infra_proxy_as_its_placeholder_role_for_the_encore_name() {
    let infra_proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let manager = manager(infra_proxy.local_addr().unwrap());
    let _serving = manager.start_serving();

    let conn_string = manager
        .database(&"users".into())
        .proxy_conn_string(Access::ReadWrite);
    tokio::spawn(async move {
        _ = tokio_postgres::connect(&conn_string, tokio_postgres::NoTls).await;
    });

    let (mut stream, _) = tokio::time::timeout(Duration::from_secs(10), infra_proxy.accept())
        .await
        .expect("nothing connected to the infra proxy")
        .unwrap();
    let startup = read_startup(&mut stream).await;
    let param = |key: &str| startup.parameters.get(key).map(|value| value.as_ref());
    assert_eq!(
        param("user"),
        Some(slice::PLACEHOLDER_SQL_USERNAME.as_bytes())
    );
    assert_eq!(param("database"), Some(&b"users"[..]));
}

/// The options a client's startup message on `listener` carries, after
/// `connect` starts connecting.
async fn startup_options(
    listener: &TcpListener,
    connect: impl std::future::Future<Output = ()> + Send + 'static,
) -> Option<String> {
    connecting_startup_param(listener, "options", connect).await
}

/// The parameter `key` of a client's startup message on `listener`, after
/// `connect` starts connecting.
async fn connecting_startup_param(
    listener: &TcpListener,
    key: &str,
    connect: impl std::future::Future<Output = ()> + Send + 'static,
) -> Option<String> {
    tokio::spawn(connect);
    let (mut stream, _) = tokio::time::timeout(Duration::from_secs(10), listener.accept())
        .await
        .expect("nothing connected to the infra proxy")
        .unwrap();
    startup_param(&read_startup(&mut stream).await, key)
}

#[tokio::test]
async fn sessions_start_acting_as_the_role_their_pool_names_for_the_hosted_service() {
    let infra_proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let manager = manager_hosting(infra_proxy.local_addr().unwrap(), Some("users"));
    let _serving = manager.start_serving();
    let db = manager.database(&"users".into());

    let pool = db.pool().unwrap();
    assert!(pool.with_access(Access::Admin).is_err());
    let refused =
        tokio_postgres::connect(&db.proxy_conn_string(Access::Admin), tokio_postgres::NoTls).await;
    assert!(refused.is_err());
    let options = startup_options(&infra_proxy, async move {
        _ = pool.client().await;
    })
    .await;
    assert_eq!(options.as_deref(), Some("-c role=svc_users"));

    // An ORM's, through the local proxy, read-write and read-only.
    for (access, expected) in [
        (Access::ReadWrite, "-c role=svc_users"),
        (Access::Implicit, "-c role=svc_users"),
        (
            Access::Read,
            "-c role=svc_users -c default_transaction_read_only=on",
        ),
    ] {
        let conn_string = db.proxy_conn_string(access);
        let options = startup_options(&infra_proxy, async move {
            _ = tokio_postgres::connect(&conn_string, tokio_postgres::NoTls).await;
        })
        .await;
        assert_eq!(options.as_deref(), Some(expected), "{access:?}");
    }
}

#[tokio::test]
async fn read_only_database_routes_through_the_sliced_proxy() {
    for kind in [pb::ServerKind::ReadReplica, pb::ServerKind::HotStandby] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let manager = manager_with_cluster(
            listener.local_addr().unwrap(),
            Some("reports"),
            None,
            |cluster| {
                cluster.databases[0]
                    .conn_pools
                    .retain(|p| p.access_mode() == pb::SqlAccessMode::Read);
                cluster.servers.push(sql_server("secondary", kind));
            },
        );
        let _serving = manager.start_serving();
        let db = manager.database(&"users".into());
        let pool = db.pool().unwrap();
        assert!(pool.with_access(Access::ReadWrite).is_err());
        assert!(pool.with_access(Access::Admin).is_err());
        for (access, route) in [
            (Access::Implicit, "users"),
            (Access::ReadPrimary, "users"),
            (Access::Read, "replica:users"),
        ] {
            let startup = backend_startup(&manager, access, &listener).await;
            assert_eq!(startup_param(&startup, "database").as_deref(), Some(route));
            assert_eq!(
                startup_param(&startup, "options"),
                Some(format!("-c role=read_svc_reports {READ_ONLY_OPTION}"))
            );
            let handle = pool.with_access(access).unwrap();
            assert!(handle.is_read_only());
            assert_eq!(handle.is(&pool), access != Access::Read);
        }
    }
}

#[tokio::test]
async fn implicit_and_explicit_access_resolve_per_service() {
    for (service, role, writable) in [
        ("reports", "read_svc_reports", false),
        ("owner", "admin_svc_owner", true),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let manager = manager_hosting(listener.local_addr().unwrap(), Some(service));
        let _serving = manager.start_serving();
        let db = manager.database(&"users".into());
        let pool = db.pool().unwrap();
        assert_ne!(
            db.proxy_conn_string(Access::ReadWrite),
            db.proxy_conn_string(Access::Implicit)
        );
        assert_eq!(
            pool.with_access(Access::Implicit).unwrap().is_read_only(),
            !writable
        );
        assert_eq!(pool.with_access(Access::Admin).is_ok(), writable);
        assert_eq!(pool.with_access(Access::ReadWrite).is_ok(), writable);
        for access in [Access::Implicit, Access::ReadPrimary, Access::Read] {
            let startup = backend_startup(&manager, access, &listener).await;
            let readonly = if access == Access::Implicit && writable {
                ""
            } else {
                " -c default_transaction_read_only=on"
            };
            assert_eq!(
                startup_param(&startup, "options"),
                Some(format!("-c role={role}{readonly}"))
            );
        }
    }
}

#[tokio::test]
async fn handles_and_orms_select_distinct_startup_roles_on_one_proxy_target() {
    for (access, role) in [
        (Access::ReadWrite, "svc_mixed"),
        (Access::Admin, "admin_svc_mixed"),
        (Access::Read, "read_svc_mixed"),
    ] {
        // A failed native startup may retry. Give every case its own listener.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let manager = manager_hosting(listener.local_addr().unwrap(), Some("mixed"));
        let _serving = manager.start_serving();
        let db = manager.database(&"users".into());
        let base = db.pool().unwrap();
        let reader = base.with_access(Access::Read).unwrap();
        let admin = base.with_access(Access::Admin).unwrap();
        assert!(!base.is(&admin) && !base.is(&reader) && !reader.is(&admin));
        assert!(reader.is(&base.with_access(Access::ReadPrimary).unwrap()));
        assert!(admin.is(&db.pool().unwrap().with_access(Access::Admin).unwrap()));
        let pool = base.with_access(access).unwrap();
        let read = access == Access::Read;
        assert_eq!(pool.is_read_only(), read);
        // The native pool sets read-only mode on checkout. For an ORM it
        // belongs in the startup message, before the client gets control.
        let uri = db.proxy_conn_string(access);
        let options = startup_options(&listener, async move {
            _ = tokio_postgres::connect(&uri, tokio_postgres::NoTls).await;
        })
        .await;
        let mode = if read {
            " -c default_transaction_read_only=on"
        } else {
            ""
        };
        assert_eq!(options.unwrap(), format!("-c role={role}{mode}"));
        let options = startup_options(&listener, async move {
            _ = pool.client().await;
        })
        .await;
        assert_eq!(options.unwrap(), format!("-c role={role}"));
    }
}

#[tokio::test]
#[allow(deprecated)] // legacy replica pool
async fn only_granted_databases_are_registered_for_a_service() {
    let runtime = DatabaseRuntime {
        lifecycle: &Lifecycle::new(),
        proxy_addr: ProxyAddr::Tcp(0),
        instruments: &Instruments::new(&telemetry::Pipeline::noop(), None),
        retry_connects: false,
        hosted_service: Some("orders".into()),
        application_name: None,
        test_pools: None,
    };
    let database = |name: &str, service_roles| pb::SqlDatabase {
        encore_name: name.into(),
        cloud_name: name.into(),
        conn_pools: vec![pb::SqlConnectionPool {
            role_rid: "login".into(),
            service_roles,
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut orders = database("orders", [("orders".into(), "svc_orders".into())].into());
    orders.conn_pools[0].access_mode = pb::SqlAccessMode::Write as i32;
    orders.conn_pools.push(pb::SqlConnectionPool {
        role_rid: "login".into(),
        is_readonly: true,
        service_roles: [("other".into(), "read_svc_other".into())].into(),
        ..Default::default()
    });
    let mut other = database("other", [("other".into(), "svc_other".into())].into());
    other.conn_pools[0].access_mode = pb::SqlAccessMode::Write as i32;
    let cluster = pb::SqlCluster {
        servers: vec![sql_server("primary", pb::ServerKind::Primary)],
        databases: vec![
            orders,
            other,
            database("empty", [("orders".into(), String::new())].into()),
            database("legacy", Default::default()),
        ],
        ..Default::default()
    };
    let creds = pb::infrastructure::Credentials {
        sql_roles: vec![pb::SqlRole {
            rid: "login".into(),
            username: "login".into(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let databases = databases_from_cfg(
        &runtime,
        vec![cluster],
        &creds,
        &secrets::Manager::new(vec![], &[]),
    )
    .unwrap();
    let orders = &databases[&EncoreName::from("orders")];
    assert!(
        orders
            .pool()
            .unwrap()
            .with_access(Access::ReadWrite)
            .is_ok()
    );
    assert!(
        orders.read_only_pool().is_none(),
        "no grant on the legacy replica"
    );
    assert!(databases.contains_key(&EncoreName::from("legacy")));
    assert!(!databases.contains_key(&EncoreName::from("other")));
    assert!(!databases.contains_key(&EncoreName::from("empty")));

    let proxy = Bouncer {
        databases: Arc::new(databases.into_iter().collect()),
    };
    for access in [
        Access::Implicit,
        Access::ReadWrite,
        Access::Read,
        Access::ReadPrimary,
        Access::Admin,
    ] {
        let startup = StartupData {
            parameters: [
                ("database".into(), "other".into()),
                ("user".into(), proxy_user(access).into()),
            ]
            .into(),
        };
        assert!(
            matches!(
                proxy.handle_startup(&startup).await,
                Err(RejectConn::UnknownDatabase)
            ),
            "{access:?}"
        );
    }
}

#[tokio::test]
async fn unscoped_databases_and_processes_without_one_service_keep_the_login_role() {
    let infra_proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    for hosted_service in [Some("orders"), None] {
        let manager = manager_with_cluster(
            infra_proxy.local_addr().unwrap(),
            hosted_service,
            None,
            |cluster| {
                if hosted_service.is_some() {
                    for pool in &mut cluster.databases[0].conn_pools {
                        pool.service_roles.clear();
                    }
                }
            },
        );
        let pool = manager.database(&"users".into()).pool().unwrap();
        let options = startup_options(&infra_proxy, async move {
            _ = pool.client().await;
        })
        .await;
        assert_eq!(options, None, "{hosted_service:?}");
    }
}

#[tokio::test]
async fn every_handle_to_a_database_shares_its_pool() {
    let infra_proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let manager = manager(infra_proxy.local_addr().unwrap());
    let users = manager.database(&"users".into());
    let pool = users.pool().unwrap();
    assert!(pool.is(&users.pool().unwrap()));
    // Looked up by name again, as each handle an app makes is.
    assert!(pool.is(&manager.database(&"users".into()).pool().unwrap()));
}

#[tokio::test]
async fn connections_report_the_application_name() {
    let infra_proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let manager = manager_configured(
        infra_proxy.local_addr().unwrap(),
        None,
        Some("encore:users"),
    );
    let _serving = manager.start_serving();
    let db = manager.database(&"users".into());

    let pool = db.pool().unwrap();
    let name = connecting_startup_param(&infra_proxy, "application_name", async move {
        _ = pool.client().await;
    })
    .await;
    assert_eq!(name.as_deref(), Some("encore:users"));

    for access in [Access::ReadWrite, Access::Read] {
        let conn_string = db.proxy_conn_string(access);
        let name = connecting_startup_param(&infra_proxy, "application_name", async move {
            _ = tokio_postgres::connect(&conn_string, tokio_postgres::NoTls).await;
        })
        .await;
        assert_eq!(name.as_deref(), Some("encore:users"), "{access:?}");
    }
}

#[tokio::test]
async fn without_an_application_name_connections_report_encore() {
    let infra_proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let manager = manager(infra_proxy.local_addr().unwrap());
    let pool = manager.database(&"users".into()).pool().unwrap();
    let name = connecting_startup_param(&infra_proxy, "application_name", async move {
        _ = pool.client().await;
    })
    .await;
    assert_eq!(name.as_deref(), Some("encore"));
}

#[test]
fn a_startup_option_escapes_what_the_server_splits_on() {
    let config: tokio_postgres::Config = "host=localhost user=app".parse().unwrap();
    let config = super::with_startup_option(&config, r"role=svc a\b");
    assert_eq!(config.get_options(), Some(r"-c role=svc\ a\\b"));
}

#[tokio::test]
async fn shutdown_closes_proxy_listener_but_not_accepted_sessions() {
    let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let manager = manager(backend.local_addr().unwrap());
    let addr = manager.proxy_addr.clone();
    let serving = manager.start_serving();
    let db = manager.database(&"users".into());
    let pool = db.pool().unwrap();
    // The app's own pool holds it, and closes it as the app shuts down. It
    // is accepted once the proxy has passed its startup on to the database:
    // a connection still in the listener's backlog closes with the listener.
    let mut session = addr.connect().await.unwrap();
    let mut startup = bytes::BytesMut::new();
    postgres_protocol::message::frontend::startup_message(
        [("user", "encore"), ("database", "users")],
        &mut startup,
    )
    .unwrap();
    session.write_all(&startup).await.unwrap();
    let (mut upstream, _) = tokio::time::timeout(Duration::from_secs(10), backend.accept())
        .await
        .expect("the proxy never passed the session on")
        .unwrap();
    read_startup(&mut upstream).await;
    manager.shutdown().await;
    serving.await.unwrap().unwrap();
    let mut byte = [0];
    assert!(
        tokio::time::timeout(Duration::from_millis(200), session.read(&mut byte))
            .await
            .is_err(),
        "an accepted session stays open through shutdown"
    );
    assert!(addr.connect().await.is_err());
    assert!(db.pool().is_err());
    assert!(matches!(
        pool.client().await,
        Err(crate::postgres::Error::Closed)
    ));
    assert!(
        manager
            .try_database_instance(&"users".into(), "late")
            .is_err()
    );
}

/// A manager built from one cluster with `servers`, whose database `users`
/// has a read-write pool and a read-only one, each with its own role, and
/// each naming its own for the service `users` to act as.
fn manager_with_read_only_pool(servers: Vec<pb::SqlServer>) -> Manager {
    manager_with_read_only_pool_hosting(servers, None)
}

/// [`manager_with_read_only_pool`], in a process hosting `hosted_service`.
#[allow(deprecated)] // legacy replica pool fixture
fn manager_with_read_only_pool_hosting(
    servers: Vec<pb::SqlServer>,
    hosted_service: Option<&str>,
) -> Manager {
    let role = |rid: &str, username: &str| pb::SqlRole {
        rid: rid.into(),
        username: username.into(),
        password: None,
        client_cert_rid: None,
        ..Default::default()
    };
    let secrets = secrets::Manager::new(vec![], &[]);
    ManagerConfig {
        clusters: vec![pb::SqlCluster {
            rid: "cluster".into(),
            servers,
            databases: vec![pb::SqlDatabase {
                rid: "db".into(),
                encore_name: "users".into(),
                cloud_name: "users_prod".into(),
                conn_pools: vec![
                    pb::SqlConnectionPool {
                        is_readonly: true,
                        role_rid: "reader".into(),
                        min_connections: 1,
                        max_connections: 3,
                        service_roles: [("users".into(), "svc_users_ro".into())].into(),
                        ..Default::default()
                    },
                    pb::SqlConnectionPool {
                        role_rid: "writer".into(),
                        access_mode: pb::SqlAccessMode::Read as i32,
                        service_roles: [("users".into(), "read_svc_users".into())].into(),
                        ..Default::default()
                    },
                    pb::SqlConnectionPool {
                        role_rid: "writer".into(),
                        max_connections: 7,
                        service_roles: [("users".into(), "svc_users".into())].into(),
                        ..Default::default()
                    },
                ],
            }],
        }],
        creds: &pb::infrastructure::Credentials {
            sql_roles: vec![role("writer", "app"), role("reader", "app_ro")],
            ..Default::default()
        },
        secrets: &secrets,
        telemetry: telemetry::Pipeline::noop(),
        meters: None,
        runtime: tokio::runtime::Handle::current(),
        resolver: None,
        instance_strategy: crate::resolver::InstanceStrategy::SharedDefault,
        retry_connects: true,
        hosted_service: hosted_service.map(str::to_string),
        application_name: None,
        test_data: None,
    }
    .build()
    .unwrap()
}

fn sql_server(host: &str, kind: pb::ServerKind) -> pb::SqlServer {
    pb::SqlServer {
        rid: host.into(),
        host: format!("{host}:5432"),
        kind: kind as i32,
        tls_config: None,
    }
}

fn hosts(config: &tokio_postgres::Config) -> Vec<String> {
    config
        .get_hosts()
        .iter()
        .map(|host| match host {
            tokio_postgres::config::Host::Tcp(host) => host.clone(),
            #[cfg(unix)]
            tokio_postgres::config::Host::Unix(path) => path.display().to_string(),
        })
        .collect()
}

/// A database's read-only pool connects as its own role, with its own
/// limits, to the cluster's read replica; the read-write pool to the primary.
#[tokio::test]
async fn a_read_only_pool_connects_to_the_read_replica_as_its_role() {
    let manager = manager_with_read_only_pool(vec![
        sql_server("primary", pb::ServerKind::Primary),
        sql_server("replica", pb::ServerKind::ReadReplica),
    ]);
    let db = manager.database(&"users".into());
    assert_eq!(hosts(db.config().unwrap()), ["primary"]);
    assert_eq!(db.config().unwrap().get_user(), Some("app"));
    assert_eq!(db.pool_config().unwrap().max_conns, 7);

    let read_only = db.read_only_pool().expect("a read-only pool");
    assert_eq!(hosts(&read_only.config), ["replica"]);
    assert_eq!(read_only.config.get_user(), Some("app_ro"));
    assert_eq!(read_only.config.get_dbname(), Some("users_prod"));
    assert_eq!((read_only.pool.min_conns, read_only.pool.max_conns), (1, 3));
    assert!(!read_only.on_primary);
}

/// Each pool's sessions act as the role it names for the hosted service.
#[tokio::test]
async fn each_pools_sessions_act_as_the_role_it_names_for_the_hosted_service() {
    let manager = manager_with_read_only_pool_hosting(
        vec![
            sql_server("primary", pb::ServerKind::Primary),
            sql_server("replica", pb::ServerKind::ReadReplica),
        ],
        Some("users"),
    );
    let db = manager.database(&"users".into());
    assert_eq!(
        db.config().unwrap().get_options(),
        Some("-c role=svc_users")
    );
    assert_eq!(
        db.pool_config().unwrap().session_role.as_deref(),
        Some("svc_users")
    );

    let read_only = db.read_only_pool().expect("a read-only pool");
    assert_eq!(read_only.config.get_options(), Some("-c role=svc_users_ro"));
    assert_eq!(read_only.pool.session_role.as_deref(), Some("svc_users_ro"));
}

/// Without a read replica or hot standby, a read-only pool connects to the
/// primary, as its own role still.
#[tokio::test]
async fn a_read_only_pool_without_a_replica_connects_to_the_primary() {
    let manager = manager_with_read_only_pool(vec![sql_server("primary", pb::ServerKind::Primary)]);
    let db = manager.database(&"users".into());
    let read_only = db.read_only_pool().expect("a read-only pool");
    assert_eq!(hosts(&read_only.config), ["primary"]);
    assert_eq!(read_only.config.get_user(), Some("app_ro"));
    assert!(read_only.on_primary);
}

/// What a client connecting with the proxy connection string for `access`
/// starts up with on `backend`, through the proxy of `manager`.
async fn backend_startup(manager: &Manager, access: Access, backend: &TcpListener) -> StartupData {
    let conn_string = manager.database(&"users".into()).proxy_conn_string(access);
    let client = tokio::spawn(async move {
        _ = tokio_postgres::connect(&conn_string, tokio_postgres::NoTls).await;
    });
    let (mut stream, _) = tokio::time::timeout(Duration::from_secs(10), backend.accept())
        .await
        .expect("nothing connected to the backend")
        .unwrap();
    let startup = read_startup(&mut stream).await;
    client.abort();
    startup
}

fn startup_param(startup: &StartupData, key: &str) -> Option<String> {
    let value = startup.parameters.get(key)?;
    Some(String::from_utf8(value.to_vec()).unwrap())
}

const READ_ONLY_OPTION: &str = "-c default_transaction_read_only=on";

/// Without a read-only pool, a read connection string connects to the
/// primary as the database's role, as a write one does, its session made
/// read-only at startup.
#[tokio::test]
async fn a_read_connection_string_connects_to_the_primary_read_only() {
    let infra_proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let manager = manager(infra_proxy.local_addr().unwrap());
    let _serving = manager.start_serving();

    let db = manager.database(&"users".into());
    assert!(
        db.proxy_conn_string(Access::ReadWrite)
            .starts_with("postgresql://encore:")
    );
    assert!(
        db.proxy_conn_string(Access::Read)
            .starts_with("postgresql://encore_read:")
    );
    assert!(
        db.proxy_conn_string(Access::ReadPrimary)
            .starts_with("postgresql://encore_read_primary:")
    );

    let write = backend_startup(&manager, Access::ReadWrite, &infra_proxy).await;
    assert_eq!(startup_param(&write, "options"), None);
    for access in [Access::Read, Access::ReadPrimary] {
        let read = backend_startup(&manager, access, &infra_proxy).await;
        assert_eq!(
            startup_param(&read, "user").as_deref(),
            Some(slice::PLACEHOLDER_SQL_USERNAME),
            "{access:?}"
        );
        assert_eq!(startup_param(&read, "database").as_deref(), Some("users"));
        assert_eq!(
            startup_param(&read, "options").as_deref(),
            Some(READ_ONLY_OPTION),
            "{access:?}"
        );
    }
}

#[tokio::test]
async fn primary_reads_keep_reader_privileges_when_a_replica_exists() {
    let primary = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let replica = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let manager = manager_with_read_only_pool_hosting(
        vec![
            pb::SqlServer {
                host: primary.local_addr().unwrap().to_string(),
                ..sql_server("", pb::ServerKind::Primary)
            },
            pb::SqlServer {
                host: replica.local_addr().unwrap().to_string(),
                ..sql_server("", pb::ServerKind::ReadReplica)
            },
        ],
        Some("users"),
    );
    let _serving = manager.start_serving();
    for (access, listener, role) in [
        (Access::Read, &replica, "svc_users_ro"),
        (Access::ReadPrimary, &primary, "read_svc_users"),
    ] {
        let startup = backend_startup(&manager, access, listener).await;
        assert_eq!(
            startup_param(&startup, "options"),
            Some(format!("-c role={role} {READ_ONLY_OPTION}"))
        );
    }
}

/// A client's own startup options follow the read-only one, which they add
/// to.
#[tokio::test]
async fn a_read_clients_options_follow_the_read_only_one() {
    let infra_proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let manager = manager(infra_proxy.local_addr().unwrap());
    let _serving = manager.start_serving();

    let conn_string = format!(
        "{}&options=-c%20statement_timeout%3D5s",
        manager
            .database(&"users".into())
            .proxy_conn_string(Access::Read)
    );
    tokio::spawn(async move {
        _ = tokio_postgres::connect(&conn_string, tokio_postgres::NoTls).await;
    });
    let (mut stream, _) = tokio::time::timeout(Duration::from_secs(10), infra_proxy.accept())
        .await
        .expect("nothing connected to the infra proxy")
        .unwrap();
    let startup = read_startup(&mut stream).await;
    assert_eq!(
        startup_param(&startup, "options"),
        Some(format!("{READ_ONLY_OPTION} -c statement_timeout=5s"))
    );
}

/// With a read-only pool, a read connection string connects as a read
/// handle's statements run: through the pool's role, to the read replica for
/// a read, and to the primary as the database's role for a read from the
/// primary; either way read-only.
#[tokio::test]
async fn a_read_connection_string_connects_through_the_read_only_pool() {
    let primary = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let replica = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = |listener: &TcpListener, kind: pb::ServerKind| pb::SqlServer {
        host: listener.local_addr().unwrap().to_string(),
        ..sql_server("", kind)
    };
    let manager = manager_with_read_only_pool(vec![
        server(&primary, pb::ServerKind::Primary),
        server(&replica, pb::ServerKind::ReadReplica),
    ]);
    let _serving = manager.start_serving();

    let write = backend_startup(&manager, Access::ReadWrite, &primary).await;
    assert_eq!(startup_param(&write, "user").as_deref(), Some("app"));
    assert_eq!(startup_param(&write, "options"), None);

    let read = backend_startup(&manager, Access::Read, &replica).await;
    assert_eq!(startup_param(&read, "user").as_deref(), Some("app_ro"));
    assert_eq!(
        startup_param(&read, "database").as_deref(),
        Some("users_prod")
    );
    assert_eq!(
        startup_param(&read, "options").as_deref(),
        Some(READ_ONLY_OPTION)
    );

    let read_primary = backend_startup(&manager, Access::ReadPrimary, &primary).await;
    assert_eq!(startup_param(&read_primary, "user").as_deref(), Some("app"));
    assert_eq!(
        startup_param(&read_primary, "options").as_deref(),
        Some(READ_ONLY_OPTION)
    );
}

/// A read-only pool on the primary serves a read from the primary too.
#[tokio::test]
async fn a_read_primary_connection_string_uses_a_read_only_pool_on_the_primary() {
    let primary = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let manager = manager_with_read_only_pool(vec![pb::SqlServer {
        host: primary.local_addr().unwrap().to_string(),
        ..sql_server("", pb::ServerKind::Primary)
    }]);
    let _serving = manager.start_serving();

    for access in [Access::Read, Access::ReadPrimary] {
        let read = backend_startup(&manager, access, &primary).await;
        assert_eq!(
            startup_param(&read, "user").as_deref(),
            Some("app_ro"),
            "{access:?}"
        );
        assert_eq!(
            startup_param(&read, "options").as_deref(),
            Some(READ_ONLY_OPTION)
        );
    }
}

/// The proxy refuses a user no connection string names, rather than
/// connecting it read-write.
#[tokio::test]
async fn the_proxy_refuses_an_unknown_user() {
    let infra_proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let manager = manager(infra_proxy.local_addr().unwrap());
    let _serving = manager.start_serving();

    let conn_string = manager
        .database(&"users".into())
        .proxy_conn_string(Access::Read)
        .replace("encore_read:", "someone:");
    let err = tokio_postgres::connect(&conn_string, tokio_postgres::NoTls)
        .await
        .err()
        .expect("an unknown user is refused");
    assert_eq!(
        err.code(),
        Some(&tokio_postgres::error::SqlState::INVALID_AUTHORIZATION_SPECIFICATION),
        "{err}"
    );
}

/// What the session of `client` says `default_transaction_read_only` is.
async fn show_read_only(client: &tokio_postgres::Client) -> String {
    client
        .query_one("SHOW default_transaction_read_only", &[])
        .await
        .unwrap()
        .get(0)
}

/// Through the proxy to a real server, a read connection string's session is
/// read-only and its writes fail with SQLSTATE 25006; through a read-only
/// pool it is the pool's role. Needs a trust-auth server at `ENCORE_TEST_PG`
/// whose user may create roles:
///
/// ```sh
/// cargo test -p encore-sdk-core --lib postgres::manager::tests -- --ignored
/// ```
#[tokio::test]
#[ignore]
#[allow(deprecated)] // legacy replica pool fixture
async fn a_read_connection_string_is_read_only_on_a_real_server() {
    use tokio_postgres::error::SqlState;

    let uri = std::env::var("ENCORE_TEST_PG")
        .unwrap_or_else(|_| "postgresql://postgres@127.0.0.1:5432/postgres".to_string());
    let config: tokio_postgres::Config = uri.parse().expect("ENCORE_TEST_PG is not a valid URI");
    let host = match &config.get_hosts()[0] {
        tokio_postgres::config::Host::Tcp(host) => host.clone(),
        #[cfg(unix)]
        tokio_postgres::config::Host::Unix(_) => panic!("ENCORE_TEST_PG must be a TCP address"),
    };
    let port = config.get_ports().first().copied().unwrap_or(5432);
    let user = config.get_user().expect("ENCORE_TEST_PG names a user");
    let dbname = config.get_dbname().unwrap_or(user);

    let connect = |conn_string: String| async move {
        let (client, conn) = tokio_postgres::connect(&conn_string, tokio_postgres::NoTls)
            .await
            .expect("connect through the proxy");
        tokio::spawn(conn);
        client
    };
    let (admin, conn) = tokio_postgres::connect(&uri, tokio_postgres::NoTls)
        .await
        .expect("connect to ENCORE_TEST_PG");
    tokio::spawn(conn);
    admin
        .batch_execute(
            "DROP TABLE IF EXISTS encore_read_conn_string;
             CREATE TABLE encore_read_conn_string (x int);
             DO $$ BEGIN CREATE ROLE encore_read_conn_string_ro LOGIN;
             EXCEPTION WHEN duplicate_object THEN NULL; END $$;
             GRANT SELECT ON encore_read_conn_string TO encore_read_conn_string_ro;",
        )
        .await
        .unwrap();

    for read_only_role in [None, Some("encore_read_conn_string_ro")] {
        let role = |rid: &str, username: &str| pb::SqlRole {
            rid: rid.into(),
            username: username.into(),
            password: None,
            client_cert_rid: None,
            ..Default::default()
        };
        let mut conn_pools = vec![pb::SqlConnectionPool {
            role_rid: "writer".into(),
            ..Default::default()
        }];
        let mut sql_roles = vec![role("writer", user)];
        if let Some(username) = read_only_role {
            conn_pools.push(pb::SqlConnectionPool {
                is_readonly: true,
                role_rid: "reader".into(),
                ..Default::default()
            });
            sql_roles.push(role("reader", username));
        }
        let secrets = secrets::Manager::new(vec![], &[]);
        let manager = ManagerConfig {
            clusters: vec![pb::SqlCluster {
                rid: "cluster".into(),
                servers: vec![pb::SqlServer {
                    host: format!("{host}:{port}"),
                    ..sql_server("", pb::ServerKind::Primary)
                }],
                databases: vec![pb::SqlDatabase {
                    rid: "db".into(),
                    encore_name: "users".into(),
                    cloud_name: dbname.into(),
                    conn_pools,
                }],
            }],
            creds: &pb::infrastructure::Credentials {
                sql_roles,
                ..Default::default()
            },
            secrets: &secrets,
            telemetry: telemetry::Pipeline::noop(),
            meters: None,
            runtime: tokio::runtime::Handle::current(),
            resolver: None,
            instance_strategy: crate::resolver::InstanceStrategy::SharedDefault,
            retry_connects: true,
            hosted_service: None,
            application_name: None,
            test_data: None,
        }
        .build()
        .unwrap();
        let _serving = manager.start_serving();
        let db = manager.database(&"users".into());

        let writer = connect(db.proxy_conn_string(Access::ReadWrite)).await;
        assert_eq!(show_read_only(&writer).await, "off");
        writer
            .execute("INSERT INTO encore_read_conn_string VALUES (1)", &[])
            .await
            .expect("a write connection writes");

        for access in [Access::Read, Access::ReadPrimary] {
            let reader = connect(db.proxy_conn_string(access)).await;
            assert_eq!(show_read_only(&reader).await, "on", "{access:?}");
            let current_user: String = reader
                .query_one("SELECT current_user::text", &[])
                .await
                .unwrap()
                .get(0);
            assert_eq!(current_user, read_only_role.unwrap_or(user), "{access:?}");
            let count: i64 = reader
                .query_one("SELECT count(*) FROM encore_read_conn_string", &[])
                .await
                .unwrap()
                .get(0);
            assert!(count >= 1);
            let err = reader
                .execute("INSERT INTO encore_read_conn_string VALUES (2)", &[])
                .await
                .expect_err("a read connection does not write");
            assert_eq!(
                err.code(),
                Some(&SqlState::READ_ONLY_SQL_TRANSACTION),
                "{access:?}: {err}"
            );
        }
        manager.shutdown().await;
    }

    admin
        .batch_execute(
            "DROP TABLE encore_read_conn_string;
             DROP ROLE encore_read_conn_string_ro;",
        )
        .await
        .unwrap();
}

/// A resolver whose daemon could not start the test cluster.
struct FailingResolver;

impl ResourceResolver for FailingResolver {
    fn create_instance(
        &self,
        _kind: ResourceKind,
        _encore_name: &str,
        _subscription_name: Option<&str>,
        _instance_id: &str,
    ) -> anyhow::Result<pb::RuntimeConfig> {
        anyhow::bail!("ensure test database cluster: initdb failed: no passwd entry for uid 1234")
    }

    fn release_instance(&self, _kind: ResourceKind, _encore_name: &str, _instance_id: &str) {}
}

#[tokio::test]
async fn a_database_that_could_not_be_provisioned_says_why_when_used() {
    let secrets = secrets::Manager::new(vec![], &[]);
    let manager = ManagerConfig {
        clusters: vec![],
        creds: &pb::infrastructure::Credentials::default(),
        secrets: &secrets,
        telemetry: telemetry::Pipeline::noop(),
        meters: None,
        runtime: tokio::runtime::Handle::current(),
        resolver: Some(Arc::new(FailingResolver)),
        instance_strategy: crate::resolver::InstanceStrategy::UniquePerManager,
        retry_connects: false,
        hosted_service: None,
        application_name: None,
        test_data: None,
    }
    .build()
    .unwrap();

    let db = manager.database(&"users".into());
    // The message alone says it all: what the SDKs show.
    let err = db.pool().err().expect("no pool").to_string();
    assert_eq!(
        err,
        "could not provision database users: ensure test database cluster: \
         initdb failed: no passwd entry for uid 1234"
    );
    assert_eq!(db.config().unwrap_err().to_string(), err);
}

/// The session of a service of a test session: each test's instance of a
/// database is one of the test's name on `server`, and asking is counted.
struct TestSession {
    server: SocketAddr,
    asked: std::sync::Mutex<Vec<(String, String)>>,
}

impl ResourceResolver for TestSession {
    fn create_instance(
        &self,
        kind: ResourceKind,
        encore_name: &str,
        _subscription_name: Option<&str>,
        instance_id: &str,
    ) -> anyhow::Result<pb::RuntimeConfig> {
        assert_eq!(kind, ResourceKind::SqlDatabase);
        anyhow::ensure!(
            instance_id != "ended",
            "the test has ended: its data is gone"
        );
        self.asked
            .lock()
            .unwrap()
            .push((encore_name.to_string(), instance_id.to_string()));
        Ok(pb::RuntimeConfig {
            infra: Some(pb::Infrastructure {
                resources: Some(pb::infrastructure::Resources {
                    sql_clusters: vec![pb::SqlCluster {
                        rid: "cluster".into(),
                        servers: vec![pb::SqlServer {
                            rid: "server".into(),
                            host: self.server.to_string(),
                            kind: pb::ServerKind::Primary as i32,
                            tls_config: None,
                        }],
                        databases: vec![pb::SqlDatabase {
                            rid: "db".into(),
                            encore_name: encore_name.into(),
                            cloud_name: format!("{encore_name}_of_{instance_id}"),
                            conn_pools: vec![pb::SqlConnectionPool {
                                role_rid: "role".into(),
                                ..Default::default()
                            }],
                        }],
                    }],
                    ..Default::default()
                }),
                credentials: Some(pb::infrastructure::Credentials {
                    sql_roles: vec![pb::SqlRole {
                        rid: "role".into(),
                        username: "svc_users".into(),
                        password: Some(pb::SecretData {
                            source: Some(pb::secret_data::Source::Embedded(b"pw".to_vec())),
                            ..Default::default()
                        }),
                        client_cert_rid: None,
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
            }),
            ..Default::default()
        })
    }

    fn release_instance(&self, _kind: ResourceKind, _encore_name: &str, _instance_id: &str) {}
}

/// A [`TestSession`] whose first reply waits for a second caller to ask, so
/// that two lookups of an instance are both provisioning it at once.
struct AskedTwiceAtOnce {
    session: TestSession,
    asking: std::sync::Mutex<usize>,
    asked: std::sync::Condvar,
}

impl ResourceResolver for AskedTwiceAtOnce {
    fn create_instance(
        &self,
        kind: ResourceKind,
        encore_name: &str,
        subscription_name: Option<&str>,
        instance_id: &str,
    ) -> anyhow::Result<pb::RuntimeConfig> {
        let mut asking = self.asking.lock().unwrap();
        *asking += 1;
        self.asked.notify_all();
        // A manager that provisions an instance for one caller at a time never
        // has a second ask: the wait ends by itself then.
        drop(
            self.asked
                .wait_timeout_while(asking, Duration::from_secs(5), |asking| *asking < 2)
                .unwrap(),
        );
        self.session
            .create_instance(kind, encore_name, subscription_name, instance_id)
    }

    fn release_instance(&self, _kind: ResourceKind, _encore_name: &str, _instance_id: &str) {}
}

/// Two callers that look an instance up at once, before either has provisioned
/// it, get the same database, and so the one pool every handle to it shares.
#[tokio::test]
async fn lookups_of_an_instance_at_once_share_its_database() {
    let secrets = secrets::Manager::new(vec![], &[]);
    let manager = ManagerConfig {
        clusters: vec![],
        creds: &pb::infrastructure::Credentials::default(),
        secrets: &secrets,
        telemetry: telemetry::Pipeline::noop(),
        meters: None,
        runtime: tokio::runtime::Handle::current(),
        resolver: Some(Arc::new(AskedTwiceAtOnce {
            session: TestSession {
                server: "127.0.0.1:5432".parse().unwrap(),
                asked: Default::default(),
            },
            asking: Default::default(),
            asked: Default::default(),
        })),
        instance_strategy: crate::resolver::InstanceStrategy::UniquePerManager,
        retry_connects: false,
        hosted_service: None,
        application_name: None,
        test_data: None,
    }
    .build()
    .unwrap();

    let lookup = || {
        manager
            .try_database_instance(&"users".into(), "t1")
            .unwrap()
    };
    let (first, second) = std::thread::scope(|s| {
        let first = s.spawn(lookup);
        let second = s.spawn(lookup);
        (first.join().unwrap(), second.join().unwrap())
    });
    assert!(std::ptr::addr_eq(Arc::as_ptr(&first), Arc::as_ptr(&second)));
    // And it is the one later lookups find.
    assert!(std::ptr::addr_eq(
        Arc::as_ptr(&first),
        Arc::as_ptr(&lookup())
    ));
}

/// A context of work done for the test `id`.
fn for_test(id: &str) -> opentelemetry::Context {
    let field = crate::reqctx::encode(format!("{id:?}").as_bytes());
    crate::reqctx::Values::from_map(std::collections::BTreeMap::from([(
        crate::telemetry::propagation::TEST_FIELD.to_string(),
        field,
    )]))
    .in_context(&opentelemetry::Context::new())
}

/// In a service of a test session, what is done for a test connects to the
/// test's own instance of the database, and what is done for none to the
/// session's.
#[tokio::test]
#[allow(deprecated)] // legacy replica pool fixture
async fn in_a_test_session_a_tests_work_runs_on_the_tests_own_database() {
    use opentelemetry::trace::FutureExt as _;

    let shared = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let of_tests = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let session = Arc::new(TestSession {
        server: of_tests.local_addr().unwrap(),
        asked: Default::default(),
    });
    let secrets = secrets::Manager::new(vec![], &[]);
    let manager = ManagerConfig {
        clusters: vec![pb::SqlCluster {
            rid: "cluster".into(),
            servers: vec![pb::SqlServer {
                rid: "server".into(),
                host: shared.local_addr().unwrap().to_string(),
                kind: pb::ServerKind::Primary as i32,
                tls_config: None,
            }],
            databases: vec![pb::SqlDatabase {
                rid: "db".into(),
                encore_name: "users".into(),
                cloud_name: "users_shared".into(),
                conn_pools: vec![
                    pb::SqlConnectionPool {
                        role_rid: "role".into(),
                        ..Default::default()
                    },
                    pb::SqlConnectionPool {
                        is_readonly: true,
                        role_rid: "role".into(),
                        ..Default::default()
                    },
                ],
            }],
        }],
        creds: &pb::infrastructure::Credentials {
            sql_roles: vec![pb::SqlRole {
                rid: "role".into(),
                username: "svc_users".into(),
                password: Some(pb::SecretData {
                    source: Some(pb::secret_data::Source::Embedded(b"pw".to_vec())),
                    ..Default::default()
                }),
                client_cert_rid: None,
                ..Default::default()
            }],
            ..Default::default()
        },
        secrets: &secrets,
        telemetry: telemetry::Pipeline::noop(),
        meters: None,
        runtime: tokio::runtime::Handle::current(),
        resolver: None,
        instance_strategy: crate::resolver::InstanceStrategy::SharedDefault,
        retry_connects: false,
        hosted_service: None,
        application_name: None,
        test_data: Some(session.clone()),
    }
    .build()
    .unwrap();
    let pool = manager.database(&"users".into()).pool().unwrap();

    // The database a query made in `cx` connects to, on `server`.
    let connects_through = |pool: &Pool, cx: opentelemetry::Context, server: &'static str| {
        let pool = pool.clone();
        let listener = match server {
            "shared" => &shared,
            _ => &of_tests,
        };
        async move {
            let query = tokio::spawn(
                async move { pool.query_raw::<&str, _>("SELECT 1", []).await.map(|_| ()) }
                    .with_context(cx),
            );
            let (mut stream, _) = tokio::time::timeout(Duration::from_secs(10), listener.accept())
                .await
                .unwrap_or_else(|_| panic!("nothing connected to the {server} server"))
                .unwrap();
            let startup = read_startup(&mut stream).await;
            query.abort();
            startup_param(&startup, "database").unwrap()
        }
    };

    let connects_to = |cx, server| connects_through(&pool, cx, server);

    assert_eq!(
        connects_to(opentelemetry::Context::new(), "shared").await,
        "users_shared"
    );
    assert_eq!(connects_to(for_test("t1"), "tests").await, "users_of_t1");
    assert_eq!(connects_to(for_test("t2"), "tests").await, "users_of_t2");
    // The session is asked once for each test's instance.
    assert_eq!(connects_to(for_test("t1"), "tests").await, "users_of_t1");
    assert_eq!(
        *session.asked.lock().unwrap(),
        [("users".into(), "t1".into()), ("users".into(), "t2".into())]
    );

    // A read handle, which runs on the database's read-only pool, reads a
    // test's instance for the test as well, and the session's for none.
    let read = pool.with_access(Access::Read).unwrap();
    assert_eq!(
        connects_through(&read, for_test("t1"), "tests").await,
        "users_of_t1"
    );
    assert_eq!(
        connects_through(&read, opentelemetry::Context::new(), "shared").await,
        "users_shared"
    );

    // A test whose data cannot be had is not given the session's instead.
    let err = async { pool.query_raw::<&str, _>("SELECT 1", []).await.err() }
        .with_context(for_test("ended"))
        .await
        .expect("an error");
    assert_eq!(
        err.to_string(),
        "database users: the data of the test ended is not available: the test has ended: \
         its data is gone"
    );
}
