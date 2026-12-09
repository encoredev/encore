//! End-to-end migration tests against SQLite.
//!
//! Unlike the Postgres tests these need no external service: each test runs
//! against a fresh on-disk database in a temp dir. Run with:
//!
//! ```sh
//! cargo test -p encore-migrate --features sqlite --test sqlite
//! ```
#![cfg(feature = "sqlite")]

use std::sync::{Arc, Mutex};

use encore_migrate::rusqlite::Connection;
use encore_migrate::{
    Database, EmbeddedMigration, EmbeddedSource, MigrateError, Migrator, Mode, SqliteDriver,
    SqliteOptions,
};

const TRACKING: &str = "encore_schema_migrations";

/// The two-step schema the tests migrate up and down.
fn migrations() -> Vec<EmbeddedMigration> {
    vec![
        EmbeddedMigration {
            version: 1,
            identifier: "create_widgets".to_string(),
            up: "CREATE TABLE widgets (id INTEGER PRIMARY KEY);".to_string(),
            down: Some("DROP TABLE widgets;".to_string()),
        },
        EmbeddedMigration {
            version: 2,
            identifier: "add_color".to_string(),
            up: "ALTER TABLE widgets ADD COLUMN color TEXT;".to_string(),
            down: Some("ALTER TABLE widgets DROP COLUMN color;".to_string()),
        },
    ]
}

/// Opens an on-disk SQLite database in a fresh temp dir, returning the shared
/// handle plus the temp dir (kept alive for the test's duration).
fn open() -> (Arc<Mutex<Connection>>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let conn = Connection::open(dir.path().join("test.db")).unwrap();
    (Arc::new(Mutex::new(conn)), dir)
}

fn driver(conn: Arc<Mutex<Connection>>) -> SqliteDriver {
    SqliteDriver::new(
        conn,
        SqliteOptions {
            table: TRACKING.to_string(),
        },
    )
}

fn migrator(conn: Arc<Mutex<Connection>>, mode: Mode) -> Migrator {
    let source = EmbeddedSource::new(migrations()).unwrap();
    Migrator::new(Box::new(source), Box::new(driver(conn))).with_mode(mode)
}

/// Reports whether a table exists.
fn table_exists(conn: &Arc<Mutex<Connection>>, name: &str) -> bool {
    conn.lock()
        .unwrap()
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [name],
            |_| Ok(()),
        )
        .is_ok()
}

#[tokio::test]
async fn dirty_mode_up_then_down() {
    let (conn, _dir) = open();
    let m = migrator(conn.clone(), Mode::Dirty);

    // Up applies both migrations and records the top version.
    m.up().await.unwrap();
    assert_eq!(m.version().await.unwrap(), (Some(2), false));
    assert!(table_exists(&conn, "widgets"));

    // Re-running is a no-op.
    assert!(matches!(m.up().await, Err(MigrateError::NoChange)));

    // Down rolls all the way back to the base.
    m.down().await.unwrap();
    assert_eq!(m.version().await.unwrap(), (None, false));
    assert!(!table_exists(&conn, "widgets"));
}

#[tokio::test]
async fn atomic_mode_up_then_down() {
    let (conn, _dir) = open();
    let m = migrator(conn.clone(), Mode::Atomic);

    m.up().await.unwrap();
    assert_eq!(m.version().await.unwrap(), (Some(2), false));
    assert!(table_exists(&conn, "widgets"));

    // Re-running is a no-op even in atomic mode.
    assert!(matches!(m.up().await, Err(MigrateError::NoChange)));

    m.down().await.unwrap();
    assert_eq!(m.version().await.unwrap(), (None, false));
    assert!(!table_exists(&conn, "widgets"));
}

#[tokio::test]
async fn atomic_mode_rolls_back_a_failing_migration() {
    let (conn, _dir) = open();
    // A first migration whose `up` is invalid SQL: the version bump must not be
    // committed, leaving the database at the base.
    let source = EmbeddedSource::new([EmbeddedMigration {
        version: 1,
        identifier: "broken".to_string(),
        up: "CREATE TABLE ok (id INTEGER); INVALID SQL HERE;".to_string(),
        down: Some("DROP TABLE ok;".to_string()),
    }])
    .unwrap();
    let m = Migrator::new(Box::new(source), Box::new(driver(conn.clone()))).with_mode(Mode::Atomic);

    assert!(m.up().await.is_err());
    // Nothing committed: no version recorded and no leftover table.
    assert_eq!(m.version().await.unwrap(), (None, false));
    assert!(!table_exists(&conn, "ok"));
}

#[tokio::test]
async fn dirty_state_blocks_until_forced() {
    let (conn, _dir) = open();

    // Simulate a crash mid-migration: a dirty row at version 1.
    let db = driver(conn.clone());
    db.ensure_version_table().await.unwrap();
    db.set_version(1, true).await.unwrap();

    let m = migrator(conn.clone(), Mode::Dirty);
    assert!(matches!(
        m.up().await,
        Err(MigrateError::Dirty { version: 1 })
    ));

    // Forcing the version clears the dirty flag so migrations are no longer
    // blocked.
    m.force(1).await.unwrap();
    assert_eq!(m.version().await.unwrap(), (Some(1), false));
}

#[tokio::test]
async fn lock_is_exclusive() {
    let (conn, _dir) = open();
    let db = driver(conn);
    db.lock().await.unwrap();
    // A second lock without unlocking fails.
    assert!(matches!(
        db.lock().await,
        Err(encore_migrate::DatabaseError::Locked)
    ));
    db.unlock().await.unwrap();
    // Unlocking twice fails.
    assert!(matches!(
        db.unlock().await,
        Err(encore_migrate::DatabaseError::NotLocked)
    ));
}
