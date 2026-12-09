//! A ClickHouse server's life, end to end, on a real binary: run only when
//! `ENCORE_CLICKHOUSE_BIN` names one.

use std::sync::Arc;

use async_trait::async_trait;
use encore_clickhouse::{Client, ClientConfig, Credentials, Request};

use super::native::NativeDriver;
use super::proxy::{self, Resolver, Upstream};
use super::roles::{Access, AppAccess};
use super::servers::{ClickHouseServers, StopOutcome};
use super::setup::{self, Database};
use super::{BIN_ENV, Driver, LOCAL_USER_PASSWORD, Roots, Started, explore};
use crate::daemon::infra::postgres::proxy::DbResolveError;
use crate::daemon::infra::postgres::setup::{MigrateOp, Migrations};
use crate::daemon::infra::postgres::{ClusterId, ClusterType};

struct Fixed(Upstream);

#[async_trait]
impl Resolver for Fixed {
    async fn resolve(&self, _database: Option<&str>) -> Result<Upstream, DbResolveError> {
        Ok(self.0.clone())
    }
    fn database_of_user(&self, _user: &str) -> Option<String> {
        Some("events".into())
    }
}

fn as_user(url: &str, user: &str) -> Client {
    Client::new(ClientConfig {
        url: url.to_string(),
        tls: Default::default(),
        max_connections: 0,
        credentials: Some(Credentials {
            user: user.to_string(),
            password: LOCAL_USER_PASSWORD.to_string(),
        }),
    })
    .unwrap()
}

/// Runs on each binary at hand: stock ClickHouse (`ENCORE_CLICKHOUSE_BIN`),
/// and Encore's build, which clones and branches
/// (`ENCORE_CLICKHOUSE_FORK_BIN`).
#[tokio::test]
async fn lifecycle() {
    let binaries = crate::daemon::test::tests::clickhouse_binaries();
    if binaries.is_empty() {
        eprintln!(
            "skipped: set {BIN_ENV} or ENCORE_CLICKHOUSE_FORK_BIN to a ClickHouse binary to run it"
        );
    }
    for (bin, clones) in binaries {
        lifecycle_on(bin, clones).await;
    }
}

async fn lifecycle_on(bin: std::path::PathBuf, clones: bool) {
    let root = tempfile::tempdir().unwrap();
    let roots = Roots {
        run: root.path().join("run"),
        ephemeral: root.path().join("cache"),
    };
    let driver: Arc<dyn Driver> = Arc::new(NativeDriver::with(bin, roots.clone()));
    let id = ClusterId::new("ch-lifecycle", ClusterType::Run);
    let servers = ClickHouseServers::new();
    let server = servers
        .ensure(&id, &driver)
        .await
        .expect("start the server");

    // Migrations: a table, then a column.
    let dir = root.path().join("migrations");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("1_init.up.sql"),
        "CREATE TABLE events (id UInt64, name String) ENGINE = MergeTree ORDER BY id;\n\
         -- a comment; with a semicolon\n\
         INSERT INTO events VALUES (1, 'first');",
    )
    .unwrap();
    std::fs::write(
        dir.join("2_kind.up.sql"),
        "ALTER TABLE events ADD COLUMN kind LowCardinality(String) DEFAULT 'click'",
    )
    .unwrap();
    std::fs::write(
        dir.join("2_kind.down.sql"),
        "ALTER TABLE events DROP COLUMN kind",
    )
    .unwrap();
    let migrations = Migrations::in_dir(&dir);
    let db = Database {
        server: &server,
        encore_name: "events",
        cloud_name: "events",
        migrations: Some(&migrations),
    };
    setup::provision(&db).await.expect("provision");
    assert_eq!(setup::schema_version(&db).await.unwrap(), (Some(2), false));
    assert!(setup::pending(&db).await.unwrap().is_empty());

    // A service that reads and one that writes.
    let mut access = AppAccess::default();
    access.databases.insert("events".into());
    access
        .services
        .entry("api".into())
        .or_default()
        .insert("events".into(), Access::Read);
    access
        .services
        .entry("ingest".into())
        .or_default()
        .insert("events".into(), Access::Write);
    // A service role of an earlier version's naming, `svc_api` like its
    // user, is dropped.
    super::roles::run(
        &server,
        &[
            "CREATE ROLE svc_api".to_string(),
            "CREATE ROLE encore_services".to_string(),
            "GRANT encore_services TO svc_api".to_string(),
        ],
    )
    .await
    .unwrap();
    setup::grant_services(&server, &access)
        .await
        .expect("grant");
    let roles = server
        .client()
        .query(Request::new(
            "SELECT name FROM system.roles WHERE name LIKE 'svc%' ORDER BY name",
        ))
        .await
        .unwrap()
        .collect()
        .await
        .unwrap();
    let roles: Vec<String> = roles.iter().map(|r| r[0].display_text()).collect();
    assert_eq!(roles, ["svc_api_role", "svc_ingest_role"]);
    // Again: what is there already is left be.
    setup::grant_services(&server, &access)
        .await
        .expect("grant again");

    // Through the proxy, as each service.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let cancel = tokio_util::sync::CancellationToken::new();
    let resolver = Arc::new(Fixed(Upstream {
        http_port: server.http_port,
        server: id.clone(),
    }));
    tokio::spawn(proxy::serve(listener, resolver, cancel.clone()));

    let ingest = as_user(&url, "svc_ingest");
    ingest
        .exec(Request::new("INSERT INTO events (id, name) VALUES (2, 'second')").database("events"))
        .await
        .expect("a writer writes");
    let api = as_user(&url, "svc_api");
    let rows = api
        .query(Request::new("SELECT count() FROM events").database("events"))
        .await
        .expect("a reader reads")
        .collect()
        .await
        .unwrap();
    assert_eq!(rows[0][0].display_text(), "2");
    let refused = api
        .exec(Request::new("INSERT INTO events (id, name) VALUES (3, 'third')").database("events"))
        .await
        .expect_err("a reader can't write");
    assert_eq!(refused.code(), Some(497), "{refused}");
    // A request that names no database is for the user's.
    let rows = api
        .query(Request::new("SELECT currentDatabase()"))
        .await
        .unwrap()
        .collect()
        .await
        .unwrap();
    assert_eq!(rows[0][0].display_text(), "default");

    // A service whose access is taken away keeps its user, with no roles.
    access.services.remove("api");
    setup::grant_services(&server, &access).await.unwrap();
    let refused = api
        .query(Request::new("SELECT count() FROM events").database("events"))
        .await
        .expect_err("access was taken away");
    assert_eq!(refused.code(), Some(497), "{refused}");

    // `encore_app` holds every service's role.
    let app = as_user(&url, "encore_app");
    app.exec(Request::new("INSERT INTO events (id, name) VALUES (4, 'fourth')").database("events"))
        .await
        .expect("encore_app writes as ingest");

    // Migrating down and up again.
    assert_eq!(
        setup::run_migration(&db, MigrateOp::Down(Some(1)))
            .await
            .unwrap(),
        (Some(1), false)
    );
    assert_eq!(setup::pending(&db).await.unwrap().len(), 1);
    assert_eq!(
        setup::run_migration(&db, MigrateOp::Up(None))
            .await
            .unwrap(),
        (Some(2), false)
    );

    // A failing migration names itself and its statement.
    std::fs::write(
        dir.join("3_bad.up.sql"),
        "ALTER TABLE nope ADD COLUMN x UInt8",
    )
    .unwrap();
    let migrations = Migrations::in_dir(&dir);
    let bad = Database {
        migrations: Some(&migrations),
        ..db
    };
    let err = setup::provision(&bad)
        .await
        .expect_err("the migration fails");
    assert!(err.is_migration());
    let message = err.to_string();
    assert!(message.contains("3_bad.up.sql"), "{message}");
    assert!(message.contains("ALTER TABLE nope"), "{message}");
    std::fs::remove_file(dir.join("3_bad.up.sql")).unwrap();
    setup::run_migration(&db, MigrateOp::Set(2)).await.unwrap();

    // The explorer.
    let result = explore::query(
        &server,
        "events",
        "SELECT id, name, kind FROM events WHERE id >= {min:UInt64} ORDER BY id",
        &[("min".into(), "2".into())],
        true,
        1,
    )
    .await
    .unwrap();
    assert_eq!(result.columns.len(), 3);
    assert_eq!(result.columns[2].type_name, "LowCardinality(String)");
    assert_eq!(result.rows.len(), 1);
    assert!(result.truncated);
    let write = explore::query(
        &server,
        "events",
        "INSERT INTO events (id) VALUES (9)",
        &[],
        true,
        10,
    )
    .await
    .expect_err("read-only refuses writes");
    assert!(write.code().is_some(), "{write}");
    let tables = explore::tables(&server, "events", None).await.unwrap();
    let events = tables.iter().find(|t| t.name == "events").unwrap();
    assert_eq!(events.engine, "MergeTree");
    assert_eq!(events.sorting_key, "id");
    assert!(
        events
            .columns
            .iter()
            .any(|c| c.name == "id" && c.in_sorting_key)
    );
    assert!(
        events
            .columns
            .iter()
            .any(|c| c.name == "kind" && c.default_kind == "DEFAULT")
    );
    assert!(tables.iter().any(|t| t.name == "schema_migrations"));
    let one = explore::tables(&server, "events", Some("events"))
        .await
        .unwrap();
    assert_eq!(one.len(), 1);
    let queries = explore::queries(&server, "events", 50).await.unwrap();
    assert!(
        queries
            .iter()
            .any(|q| q.query.contains("SELECT id, name, kind"))
    );

    // A test instance beside it, granted to the database's roles.
    let instance = super::instance_name("events", "t1");
    let test_db = Database {
        cloud_name: &instance,
        ..db
    };
    setup::recreate(&test_db).await.unwrap();
    app.query(Request::new("SELECT count() FROM events").database(&instance))
        .await
        .expect("encore_app reads an instance")
        .collect()
        .await
        .unwrap();
    setup::drop_database(&server, &instance).await.unwrap();
    assert!(!setup::database_exists(&server, &instance).await.unwrap());

    // Templates and clones, on a server that clones.
    assert_eq!(server.clones, clones);
    if clones {
        let template = super::instance_name("events", "tmpl_x");
        let mark = setup::TestMark::Template {
            database: "events".into(),
            migrations: "x".into(),
        };
        setup::create_template(
            &Database {
                cloud_name: &template,
                ..db
            },
            Some(&mark),
        )
        .await
        .unwrap();
        assert!(
            setup::marked_databases(&server)
                .await
                .unwrap()
                .contains(&(template.clone(), mark))
        );
        let clone = super::instance_name("events", "c1");
        let took = setup::clone_database(&server, "events", &template, &clone)
            .await
            .unwrap();
        eprintln!("cloned a migrated template in {} ms", took.as_millis());
        let rows = app
            .query(Request::new("SELECT count() FROM events").database(&clone))
            .await
            .expect("encore_app reads a clone")
            .collect()
            .await
            .unwrap();
        assert_eq!(rows[0][0].display_text(), "1");
        setup::drop_database(&server, &clone).await.unwrap();
        setup::drop_database(&server, &template).await.unwrap();
    }

    // A fork of the server, for a namespace: branched while it runs where it
    // can, else copied while it is stopped. Its users and roles come along.
    let fork = ClusterId::with_namespace("ch-lifecycle", "fork", ClusterType::Run);
    if clones {
        let took = super::branch_server(&server, &roots.dir(&fork))
            .await
            .expect("branch the server");
        eprintln!("branched the server in {} ms", took.as_millis());
        assert!(servers.running(&id).is_some(), "the source keeps running");
    } else {
        assert_eq!(servers.stop_now(&id).await.unwrap(), StopOutcome::Stopped);
        super::copy_server_dir(&roots.dir(&id), &roots.dir(&fork)).unwrap();
        servers.ensure(&id, &driver).await.unwrap();
    }
    let forked = servers.ensure(&fork, &driver).await.unwrap();
    assert_ne!(forked.http_port, server.http_port);
    let rows = as_user(&forked.url(), "svc_ingest")
        .query(Request::new("SELECT count() FROM events").database("events"))
        .await
        .expect("the service's user reads the fork")
        .collect()
        .await
        .unwrap();
    assert_eq!(rows[0][0].display_text(), "3");
    let roles = forked
        .client()
        .query(Request::new(
            "SELECT name FROM system.roles WHERE name LIKE 'svc%' ORDER BY name",
        ))
        .await
        .unwrap()
        .collect()
        .await
        .unwrap();
    let roles: Vec<String> = roles.iter().map(|r| r[0].display_text()).collect();
    // `api`'s, which holds nothing now, too.
    assert_eq!(roles, ["svc_api_role", "svc_ingest_role"]);
    // Written apart from its source.
    as_user(&forked.url(), "svc_ingest")
        .exec(Request::new("INSERT INTO events (id, name) VALUES (7, 'fork')").database("events"))
        .await
        .unwrap();
    assert_eq!(servers.stop_now(&fork).await.unwrap(), StopOutcome::Stopped);
    driver.destroy(&fork).await.unwrap();
    assert!(!roots.dir(&fork).exists());

    let server = servers.ensure(&id, &driver).await.unwrap();
    cancel.cancel();
    assert_eq!(servers.stop_now(&id).await.unwrap(), StopOutcome::Stopped);
    assert!(
        Client::new(ClientConfig {
            url: server.url(),
            tls: Default::default(),
            max_connections: 0,
            credentials: None,
        })
        .unwrap()
        .ping()
        .await
        .is_err()
    );

    // Started again, its data and users are as they were.
    let again = servers.ensure(&id, &driver).await.unwrap();
    let rows = as_user(&again.url(), "svc_ingest")
        .query(Request::new("SELECT count() FROM events").database("events"))
        .await
        .unwrap()
        .collect()
        .await
        .unwrap();
    assert_eq!(rows[0][0].display_text(), "3");
    servers.stop_all().await;
}

/// A pid file outlives its server, and its pid may since be another
/// namespace's server's: starting or removing the namespace whose file it is
/// leaves that server alone, rather than stopping it or taking it for its
/// own.
#[tokio::test]
async fn a_stale_pid_file_leaves_another_namespaces_server_alone() {
    for (bin, _) in crate::daemon::test::tests::clickhouse_binaries() {
        let root = tempfile::tempdir().unwrap();
        let driver = NativeDriver::with(
            bin,
            Roots {
                run: root.path().join("run"),
                ephemeral: root.path().join("cache"),
            },
        );
        let a = ClusterId::with_namespace("ch-pid", "a", ClusterType::Run);
        let b = ClusterId::with_namespace("ch-pid", "b", ClusterType::Run);
        let mut started_a = driver.start(&a).await.expect("start a");
        let pid = started_a.pid.expect("a's pid");
        let name_a = |driver: &NativeDriver| {
            let dir = driver.dir(&b);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("server.pid"), pid.to_string()).unwrap();
        };

        name_a(&driver);
        driver.destroy(&b).await.expect("destroy b");
        assert!(driver.alive(&mut started_a), "destroying b stopped a");

        name_a(&driver);
        let started_b = driver.start(&b).await.expect("start b");
        assert_ne!(started_b.pid, Some(pid), "b took a's server for its own");
        assert_ne!(started_b.server.http_port, started_a.server.http_port);
        assert!(driver.alive(&mut started_a), "starting b stopped a");

        // One b took over from an earlier daemon, whose pid is now a's, is
        // not taken to run.
        let mut adopted = Started {
            server: started_b.server.clone(),
            child: None,
            pid: Some(pid),
            dir: started_b.dir.clone(),
        };
        assert!(!driver.alive(&mut adopted), "a's server taken for b's");

        driver.stop(&b, started_b).await.unwrap();
        driver.stop(&a, started_a).await.unwrap();
    }
}

/// The daemon holds a query's rows before it answers, so it returns no more
/// than its caps allow, whatever it is asked for.
#[tokio::test]
async fn explorer_queries_return_no_more_than_the_caps() {
    for (bin, _) in crate::daemon::test::tests::clickhouse_binaries() {
        let root = tempfile::tempdir().unwrap();
        let driver: Arc<dyn Driver> = Arc::new(NativeDriver::with(
            bin,
            Roots {
                run: root.path().join("run"),
                ephemeral: root.path().join("cache"),
            },
        ));
        let id = ClusterId::new("ch-caps", ClusterType::Run);
        let servers = ClickHouseServers::new();
        let server = servers.ensure(&id, &driver).await.expect("start");

        let rows = "SELECT number FROM system.numbers LIMIT 20000";
        let result = explore::query(&server, "default", rows, &[], true, usize::MAX)
            .await
            .unwrap();
        assert_eq!(result.rows.len(), explore::MAX_ROWS);
        assert!(result.truncated);

        // Just over 1 MiB a row: cut short once 16 MiB are held.
        let wide = "SELECT repeat('xxxxxxxxxx', 104858) FROM numbers(40)";
        let result = explore::query(&server, "default", wide, &[], true, 1000)
            .await
            .unwrap();
        assert_eq!(result.rows.len(), explore::MAX_BYTES / (1 << 20));
        assert!(result.truncated);

        // One row larger than that whole is refused, not held to decode.
        let huge = "SELECT arrayStringConcat(arrayMap(x -> repeat('x', 1000000), range(20)))";
        let err = explore::query(&server, "default", huge, &[], true, 1000)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("larger than"), "{err}");

        // As is one that arrives whole in one read.
        let mut rows = server
            .client()
            .query(Request::new("SELECT repeat('x', 1000)"))
            .await
            .unwrap();
        rows.max_row_bytes(100);
        let err = rows.next().await.unwrap_err();
        assert!(err.to_string().contains("larger than 100"), "{err}");

        // Under both, all of them.
        let few = "SELECT number FROM numbers(5)";
        let result = explore::query(
            &server,
            "default",
            few,
            &[],
            true,
            explore::DEFAULT_MAX_ROWS,
        )
        .await
        .unwrap();
        assert_eq!(result.rows.len(), 5);
        assert!(!result.truncated);

        assert!(matches!(
            servers.stop_now(&id).await,
            Ok(StopOutcome::Stopped)
        ));
    }
}
