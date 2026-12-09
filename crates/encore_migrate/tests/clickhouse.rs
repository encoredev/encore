//! End-to-end migration tests against a real ClickHouse, skipped unless
//! `ENCORE_CLICKHOUSE_TEST_URL` names one with a user that may create
//! databases, such as `http://default:pw@127.0.0.1:8123`.
#![cfg(feature = "clickhouse")]

use encore_clickhouse::{Client, ClientConfig, Credentials, Request, Value};
use encore_migrate::{
    ClickHouseDriver, ClickHouseOptions, Database, DatabaseError, FileSource, MigrateError,
    Migrator,
};

fn client() -> Option<Client> {
    let raw = std::env::var("ENCORE_CLICKHOUSE_TEST_URL").ok()?;
    let mut url = url::Url::parse(&raw).unwrap();
    let credentials = Credentials {
        user: url.username().to_string(),
        password: url.password().unwrap_or_default().to_string(),
    };
    url.set_username("").unwrap();
    url.set_password(None).unwrap();
    Some(
        Client::new(ClientConfig {
            url: url.to_string(),
            tls: None,
            max_connections: 0,
            credentials: Some(credentials),
        })
        .unwrap(),
    )
}

async fn fresh_db(c: &Client, name: &str) -> String {
    let db = format!("encore_migrate_test_{name}");
    c.exec(Request::new(format!("DROP DATABASE IF EXISTS {db} SYNC")))
        .await
        .unwrap();
    c.exec(Request::new(format!("CREATE DATABASE {db}")))
        .await
        .unwrap();
    db
}

async fn migrator(c: &Client, db: &str, dir: &std::path::Path) -> Migrator {
    let source = FileSource::new(dir).await.unwrap();
    let driver = ClickHouseDriver::new(c.clone(), db, ClickHouseOptions::default());
    Migrator::new(Box::new(source), Box::new(driver))
}

async fn tables(c: &Client, db: &str) -> Vec<String> {
    c.query(
        Request::new("SELECT name FROM system.tables WHERE database = {db:String} ORDER BY name")
            .param("db", &Value::from(db)),
    )
    .await
    .unwrap()
    .collect()
    .await
    .unwrap()
    .into_iter()
    .map(|r| r[0].display_text())
    .collect()
}

#[tokio::test]
async fn up_down_and_dirty() {
    let Some(c) = client() else { return };
    let db = fresh_db(&c, "updown").await;
    let dir = tempfile::tempdir().unwrap();
    let w = |name: &str, body: &str| std::fs::write(dir.path().join(name), body).unwrap();
    w(
        "1_events.up.sql",
        "-- the events; with a semicolon in a comment
         CREATE TABLE events (id UInt64, kind String DEFAULT 'a;b') ENGINE = MergeTree ORDER BY id;
         INSERT INTO events (id) VALUES (1), (2);",
    );
    w("1_events.down.sql", "DROP TABLE events;");
    w(
        "2_mv.up.sql",
        "CREATE TABLE totals (kind String, n UInt64) ENGINE = SummingMergeTree ORDER BY kind;
         CREATE MATERIALIZED VIEW totals_mv TO totals AS SELECT kind, count() AS n FROM events GROUP BY kind;
         ALTER TABLE events UPDATE kind = 'c' WHERE id = 2;",
    );
    w("2_mv.down.sql", "DROP VIEW totals_mv; DROP TABLE totals;");

    let m = migrator(&c, &db, dir.path()).await;
    m.up().await.unwrap();
    assert_eq!(m.version().await.unwrap(), (Some(2), false));
    assert_eq!(
        tables(&c, &db).await,
        ["events", "schema_migrations", "totals", "totals_mv"]
    );
    // The mutation finished before the migration did.
    let kind = c
        .query(Request::new("SELECT kind FROM events WHERE id = 2").database(&db))
        .await
        .unwrap()
        .collect()
        .await
        .unwrap();
    assert_eq!(kind[0][0], Value::from("c"));
    assert!(matches!(m.up().await, Err(MigrateError::NoChange)));

    m.down().await.unwrap();
    assert_eq!(m.version().await.unwrap(), (None, false));
    assert_eq!(tables(&c, &db).await, ["schema_migrations"]);

    // A failing statement leaves the version dirty, with the statements
    // before it applied.
    w(
        "3_bad.up.sql",
        "CREATE TABLE ok (x UInt8) ENGINE = Memory; SELECT * FROM nope;",
    );
    let m = migrator(&c, &db, dir.path()).await;
    let err = m.up().await.unwrap_err();
    match &err {
        MigrateError::Database(DatabaseError::ClickHouseStatement { index, count, .. }) => {
            assert_eq!((*index, *count), (2, 2));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(m.version().await.unwrap(), (Some(3), true));
    assert!(tables(&c, &db).await.contains(&"ok".to_string()));
    assert!(matches!(
        m.up().await,
        Err(MigrateError::Dirty { version: 3 })
    ));
    m.force(2).await.unwrap();
    assert_eq!(m.version().await.unwrap(), (Some(2), false));

    c.exec(Request::new(format!("DROP DATABASE {db} SYNC")))
        .await
        .unwrap();
}

/// A database golang-migrate migrated, with its `TinyLog` version table.
#[tokio::test]
async fn reads_golang_migrate_state() {
    let Some(c) = client() else { return };
    let db = fresh_db(&c, "golang").await;
    c.exec(
        Request::new(
            "CREATE TABLE schema_migrations (version Int64, dirty UInt8, sequence UInt64) ENGINE = TinyLog",
        )
        .database(&db),
    )
    .await
    .unwrap();
    c.exec(
        Request::new("INSERT INTO schema_migrations VALUES (1, 1, 10), (1, 0, 11), (4, 0, 12)")
            .database(&db),
    )
    .await
    .unwrap();
    let driver = ClickHouseDriver::new(c.clone(), &db, ClickHouseOptions::default());
    driver.ensure_version_table().await.unwrap();
    assert_eq!(driver.version().await.unwrap(), (4, false));
    driver.set_version(5, true).await.unwrap();
    assert_eq!(driver.version().await.unwrap(), (5, true));
    c.exec(Request::new(format!("DROP DATABASE {db} SYNC")))
        .await
        .unwrap();
}
