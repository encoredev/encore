//! End-to-end migration tests against a real Postgres.
//!
//! These are skipped unless `ENCORE_MIGRATE_TEST_DATABASE_URL` points at a
//! reachable Postgres (libpq keyword/value or `postgres://` URL). To run them:
//!
//! ```sh
//! docker run --rm -e POSTGRES_PASSWORD=pw -p 5432:5432 -d postgres:16
//! ENCORE_MIGRATE_TEST_DATABASE_URL='postgres://postgres:pw@localhost:5432/postgres' \
//!   cargo test -p encore-migrate --test postgres
//! ```

use encore_migrate::{
    Database, FileSource, MigrateError, Migrator, Mode, PostgresDriver, PostgresOptions,
};
use tokio_postgres::NoTls;

/// Per-test names so the (parallel) tests never touch each other's tables.
struct Fixture {
    /// The application table the migrations create/drop.
    widgets: String,
    /// The version-tracking table.
    tracking: String,
}

impl Fixture {
    fn new(prefix: &str) -> Self {
        Self {
            widgets: format!("{prefix}_widgets"),
            tracking: format!("{prefix}_schema_migrations"),
        }
    }
}

/// Connects a bare client for test setup and assertions.
async fn client(url: &str) -> tokio_postgres::Client {
    let (client, connection) = tokio_postgres::connect(url, NoTls).await.unwrap();
    tokio::spawn(async move {
        let _ = connection.await;
    });
    client
}

/// Reports whether a relation exists in the public schema.
async fn table_exists(client: &tokio_postgres::Client, name: &str) -> bool {
    let row = client
        .query_one(
            "SELECT to_regclass($1) IS NOT NULL",
            &[&format!("public.{name}")],
        )
        .await
        .unwrap();
    row.get(0)
}

/// Writes the four migration files used by the tests into `dir`.
fn write_migrations(dir: &std::path::Path, widgets: &str) {
    let files = [
        (
            "1_create_widgets.up.sql",
            format!("CREATE TABLE {widgets} (id int PRIMARY KEY);"),
        ),
        (
            "1_create_widgets.down.sql",
            format!("DROP TABLE {widgets};"),
        ),
        (
            "2_add_color.up.sql",
            format!("ALTER TABLE {widgets} ADD COLUMN color text;"),
        ),
        (
            "2_add_color.down.sql",
            format!("ALTER TABLE {widgets} DROP COLUMN color;"),
        ),
    ];
    for (name, body) in files {
        std::fs::write(dir.join(name), body).unwrap();
    }
}

/// Drops the artifacts a run leaves behind so the test is repeatable.
async fn cleanup(client: &tokio_postgres::Client, fixture: &Fixture) {
    client
        .batch_execute(&format!(
            "DROP TABLE IF EXISTS public.{}; DROP TABLE IF EXISTS public.{};",
            fixture.widgets, fixture.tracking,
        ))
        .await
        .unwrap();
}

async fn migrator(url: &str, fixture: &Fixture, mode: Mode) -> (Migrator, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    write_migrations(dir.path(), &fixture.widgets);
    let source = FileSource::new(dir.path()).await.unwrap();
    let options = PostgresOptions {
        table: fixture.tracking.clone(),
        ..Default::default()
    };
    let db = PostgresDriver::connect_str(url, options).await.unwrap();
    let m = Migrator::new(Box::new(source), Box::new(db)).with_mode(mode);
    (m, dir)
}

#[tokio::test]
async fn dirty_mode_up_then_down() {
    let Ok(url) = std::env::var("ENCORE_MIGRATE_TEST_DATABASE_URL") else {
        eprintln!("skipping: ENCORE_MIGRATE_TEST_DATABASE_URL is not set");
        return;
    };
    let fixture = Fixture::new("encore_migrate_dirty");
    let c = client(&url).await;
    cleanup(&c, &fixture).await;

    let (m, _dir) = migrator(&url, &fixture, Mode::Dirty).await;

    // Up applies both migrations and records the top version.
    m.up().await.unwrap();
    assert_eq!(m.version().await.unwrap(), (Some(2), false));
    assert!(table_exists(&c, &fixture.widgets).await);

    // Re-running is a no-op.
    assert!(matches!(m.up().await, Err(MigrateError::NoChange)));

    // Down rolls all the way back to the base.
    m.down().await.unwrap();
    assert_eq!(m.version().await.unwrap(), (None, false));
    assert!(!table_exists(&c, &fixture.widgets).await);

    cleanup(&c, &fixture).await;
}

#[tokio::test]
async fn atomic_mode_up_then_down() {
    let Ok(url) = std::env::var("ENCORE_MIGRATE_TEST_DATABASE_URL") else {
        eprintln!("skipping: ENCORE_MIGRATE_TEST_DATABASE_URL is not set");
        return;
    };
    let fixture = Fixture::new("encore_migrate_atomic");
    let c = client(&url).await;
    cleanup(&c, &fixture).await;

    let (m, _dir) = migrator(&url, &fixture, Mode::Atomic).await;

    m.up().await.unwrap();
    assert_eq!(m.version().await.unwrap(), (Some(2), false));
    assert!(table_exists(&c, &fixture.widgets).await);

    m.down().await.unwrap();
    assert_eq!(m.version().await.unwrap(), (None, false));
    assert!(!table_exists(&c, &fixture.widgets).await);

    cleanup(&c, &fixture).await;
}

#[tokio::test]
async fn dirty_state_blocks_until_forced() {
    let Ok(url) = std::env::var("ENCORE_MIGRATE_TEST_DATABASE_URL") else {
        eprintln!("skipping: ENCORE_MIGRATE_TEST_DATABASE_URL is not set");
        return;
    };
    let fixture = Fixture::new("encore_migrate_recover");
    let c = client(&url).await;
    cleanup(&c, &fixture).await;

    // Simulate a crash mid-migration: a dirty row at version 1.
    let db = PostgresDriver::connect_str(
        &url,
        PostgresOptions {
            table: fixture.tracking.clone(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    db.ensure_version_table().await.unwrap();
    db.set_version(1, true).await.unwrap();

    let (m, _dir) = migrator(&url, &fixture, Mode::Dirty).await;
    assert!(matches!(
        m.up().await,
        Err(MigrateError::Dirty { version: 1 })
    ));

    // Forcing the version clears the dirty flag and lets migrations resume.
    m.force(1).await.unwrap();
    assert_eq!(m.version().await.unwrap(), (Some(1), false));

    cleanup(&c, &fixture).await;
}
