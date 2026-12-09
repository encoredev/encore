//! The daemon's SQLite management database.
//!
//! Holds the apps on this machine and the checkouts of each (see
//! [`app_registry`](super::app_registry)), the app port of each one's last
//! session, the stable ports of their
//! frontends, the MCP clients that have used them (see
//! [`mcp::clients`](super::mcp::clients)), and the infra namespaces of each
//! app (see [`namespaces`](super::namespaces)), what `encore migrate` keeps
//! on this machine only (see [`migrate::store`](super::migrate::store)), and
//! the bug reports filed from it (see [`bug_reports`](super::bug_reports)),
//! the cron jobs each workspace runs otherwise than declared (see
//! [`workspace::cron`](super::workspace::cron)),
//! in the Go CLI's
//! `~/.config/encore/encore.db`. Schema migrations are managed by
//! [`encore_migrate`]'s SQLite backend, bundled into the binary via an
//! [`EmbeddedSource`].
//!
//! To coexist with a possibly-still-present Go daemon sharing the same file, the
//! version table is named `encore_schema_migrations` (independent of
//! golang-migrate's `schema_migrations`) and the schema migrations are written
//! idempotently (`CREATE … IF NOT EXISTS`).
//!
//! The `app` and `namespace` tables are the Go daemon's. They are created here
//! if missing, because the first migration always did, and then left alone:
//! this daemon neither reads nor writes them. The Go daemon replaces an `app`
//! row by its root with an id of its own, so two daemons writing it would only
//! overwrite each other; what this daemon needs to remember about an app is in
//! tables only it writes.

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use encore_migrate::rusqlite::{self, Connection};
use encore_migrate::{
    EmbeddedMigration, EmbeddedSource, MigrateError, Migrator, Mode, SqliteDriver, SqliteOptions,
};

/// The daemon's version-tracking table, kept distinct from the Go daemon's
/// golang-migrate `schema_migrations` so the two don't fight over versions.
const VERSION_TABLE: &str = "encore_schema_migrations";

/// An error opening or querying the management database.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// Creating the database's parent directory failed.
    #[error("failed to create store directory: {0}")]
    Io(#[from] std::io::Error),
    /// A SQLite operation failed.
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    /// Applying the schema migrations failed.
    #[error("failed to migrate management database: {0}")]
    Migrate(#[from] MigrateError),
}

/// A handle to the daemon's management database. Cheap to clone (shares one
/// connection behind a mutex).
#[derive(Clone)]
pub struct DaemonStore {
    conn: Arc<Mutex<Connection>>,
}

impl DaemonStore {
    /// Opens (creating if necessary) the management database at `path`, applying
    /// pragmas and pending schema migrations.
    pub async fn open(path: &Path) -> Result<Self, StoreError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        Self::from_connection(Connection::open(path)?).await
    }

    /// Opens an in-memory database (for tests).
    pub async fn in_memory() -> Result<Self, StoreError> {
        Self::from_connection(Connection::open_in_memory()?).await
    }

    /// Applies pragmas and migrations to a freshly opened connection.
    async fn from_connection(conn: Connection) -> Result<Self, StoreError> {
        // Pragmas mirror the Go CLI's connection (`?_journal=wal&_txlock=immediate`):
        // WAL plus a busy timeout make concurrent access (e.g. a lingering Go
        // daemon) safe rather than failing with "database is locked".
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch("PRAGMA journal_mode=WAL;\nPRAGMA foreign_keys=ON;")?;

        let conn = Arc::new(Mutex::new(conn));
        migrate(conn.clone()).await?;
        Ok(Self { conn })
    }

    /// Locks the connection, panicking only if a prior holder panicked (an
    /// unrecoverable state that should never happen for these tiny queries).
    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().expect("store connection mutex poisoned")
    }

    /// Runs `f` over the connection, for a caller that only reads.
    pub(crate) fn query<T>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        f(&self.conn())
    }

    /// Runs `f` in one transaction, committed if it returns `Ok` and rolled
    /// back otherwise. For a caller with several statements that have to
    /// agree with each other: nothing else touches the database in between.
    pub(crate) fn transaction<T>(
        &self,
        f: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let mut conn = self.conn();
        // Immediate, as the Go CLI's connection is (`_txlock=immediate`): the
        // write lock is taken up front, so a transaction that reads and then
        // writes cannot fail halfway for having read first.
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let out = f(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    /// The stable local port recorded for a frontend, if any. Keyed by
    /// `(app_id, namespace, frontend)`, matching the local-infra isolation key.
    pub fn frontend_port(
        &self,
        app_id: &str,
        namespace: &str,
        frontend: &str,
    ) -> Result<Option<u16>, StoreError> {
        let conn = self.conn();
        let row = conn.query_row(
            "SELECT port FROM frontend_port \
             WHERE app_id = ?1 AND namespace = ?2 AND frontend = ?3",
            rusqlite::params![app_id, namespace, frontend],
            |r| r.get::<_, u16>(0),
        );
        opt(row)
    }

    /// Records (or replaces) a frontend's stable local port.
    pub fn record_frontend_port(
        &self,
        app_id: &str,
        namespace: &str,
        frontend: &str,
        port: u16,
    ) -> Result<(), StoreError> {
        self.conn().execute(
            "INSERT OR REPLACE INTO frontend_port (app_id, namespace, frontend, port, updated_at) \
             VALUES (?1, ?2, ?3, ?4, datetime('now'))",
            rusqlite::params![app_id, namespace, frontend, port],
        )?;
        Ok(())
    }

    /// The app port the last session of workspace `workspace` of the app
    /// stored under `app_id` had, if one has been recorded.
    pub fn app_port(&self, app_id: &str, workspace: &str) -> Result<Option<u16>, StoreError> {
        let conn = self.conn();
        let row = conn.query_row(
            "SELECT port FROM app_port WHERE app_id = ?1 AND workspace = ?2",
            rusqlite::params![app_id, workspace],
            |r| r.get::<_, u16>(0),
        );
        opt(row)
    }

    /// Records the app port a session of the workspace has, for its next
    /// session to take again.
    pub fn record_app_port(
        &self,
        app_id: &str,
        workspace: &str,
        port: u16,
    ) -> Result<(), StoreError> {
        self.conn().execute(
            "INSERT OR REPLACE INTO app_port (app_id, workspace, port, updated_at) \
             VALUES (?1, ?2, ?3, datetime('now'))",
            rusqlite::params![app_id, workspace, port],
        )?;
        Ok(())
    }
}

/// Applies pending schema migrations to `conn` via [`encore_migrate`], treating
/// "nothing pending" as success.
async fn migrate(conn: Arc<Mutex<Connection>>) -> Result<(), StoreError> {
    match migrator(conn)?.up().await {
        Ok(()) | Err(MigrateError::NoChange) => Ok(()),
        Err(e) => Err(StoreError::Migrate(e)),
    }
}

/// The migrator over `conn`, with every schema migration the binary carries.
fn migrator(conn: Arc<Mutex<Connection>>) -> Result<Migrator, StoreError> {
    let source = EmbeddedSource::new([
        EmbeddedMigration {
            version: 1,
            identifier: "initial_schema".to_string(),
            up: include_str!("migrations/1_initial_schema.up.sql").to_string(),
            down: Some(include_str!("migrations/1_initial_schema.down.sql").to_string()),
        },
        EmbeddedMigration {
            version: 2,
            identifier: "worktrees".to_string(),
            up: include_str!("migrations/2_worktrees.up.sql").to_string(),
            down: Some(include_str!("migrations/2_worktrees.down.sql").to_string()),
        },
        EmbeddedMigration {
            version: 3,
            identifier: "frontend_ports".to_string(),
            up: include_str!("migrations/3_frontend_ports.up.sql").to_string(),
            down: Some(include_str!("migrations/3_frontend_ports.down.sql").to_string()),
        },
        EmbeddedMigration {
            version: 4,
            identifier: "app_registry".to_string(),
            up: include_str!("migrations/4_app_registry.up.sql").to_string(),
            down: Some(include_str!("migrations/4_app_registry.down.sql").to_string()),
        },
        EmbeddedMigration {
            version: 5,
            identifier: "mcp_clients".to_string(),
            up: include_str!("migrations/5_mcp_clients.up.sql").to_string(),
            down: Some(include_str!("migrations/5_mcp_clients.down.sql").to_string()),
        },
        EmbeddedMigration {
            version: 6,
            identifier: "infra_namespaces".to_string(),
            up: include_str!("migrations/6_infra_namespaces.up.sql").to_string(),
            down: Some(include_str!("migrations/6_infra_namespaces.down.sql").to_string()),
        },
        EmbeddedMigration {
            version: 7,
            identifier: "migrations".to_string(),
            up: include_str!("migrations/7_migrations.up.sql").to_string(),
            down: Some(include_str!("migrations/7_migrations.down.sql").to_string()),
        },
        EmbeddedMigration {
            version: 8,
            identifier: "mcp_tool_calls".to_string(),
            up: include_str!("migrations/8_mcp_tool_calls.up.sql").to_string(),
            down: Some(include_str!("migrations/8_mcp_tool_calls.down.sql").to_string()),
        },
        EmbeddedMigration {
            version: 9,
            identifier: "app_ports".to_string(),
            up: include_str!("migrations/9_app_ports.up.sql").to_string(),
            down: Some(include_str!("migrations/9_app_ports.down.sql").to_string()),
        },
        EmbeddedMigration {
            version: 10,
            identifier: "bug_reports".to_string(),
            up: include_str!("migrations/10_bug_reports.up.sql").to_string(),
            down: Some(include_str!("migrations/10_bug_reports.down.sql").to_string()),
        },
        EmbeddedMigration {
            version: 11,
            identifier: "verbatim_roots".to_string(),
            up: include_str!("migrations/11_verbatim_roots.up.sql").to_string(),
            down: Some(include_str!("migrations/11_verbatim_roots.down.sql").to_string()),
        },
        EmbeddedMigration {
            version: 12,
            identifier: "cron_job_overrides".to_string(),
            up: include_str!("migrations/12_cron_job_overrides.up.sql").to_string(),
            down: Some(include_str!("migrations/12_cron_job_overrides.down.sql").to_string()),
        },
        EmbeddedMigration {
            version: 13,
            identifier: "mcp_platform_tool_calls".to_string(),
            up: include_str!("migrations/13_mcp_platform_tool_calls.up.sql").to_string(),
            down: Some(include_str!("migrations/13_mcp_platform_tool_calls.down.sql").to_string()),
        },
    ])
    .map_err(MigrateError::from)?;
    let driver = SqliteDriver::new(
        conn,
        SqliteOptions {
            table: VERSION_TABLE.to_string(),
        },
    );
    Ok(Migrator::new(Box::new(source), Box::new(driver)).with_mode(Mode::Atomic))
}

/// Maps a single-row query result to `Option`, turning "no rows" into `None`.
pub(crate) fn opt<T>(row: rusqlite::Result<T>) -> Result<Option<T>, StoreError> {
    match row {
        Ok(v) => Ok(Some(v)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(StoreError::Sqlite(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A database migrated as far as `version` and no further: what a daemon
    /// of that age left behind.
    async fn at_version(path: &Path, version: u64) -> Arc<Mutex<Connection>> {
        let conn = Arc::new(Mutex::new(Connection::open(path).unwrap()));
        migrator(conn.clone())
            .unwrap()
            .migrate(version)
            .await
            .unwrap();
        conn
    }

    /// Every row of `sql`'s single text column.
    fn column(store: &DaemonStore, sql: &str) -> Vec<String> {
        let conn = store.conn();
        let mut stmt = conn.prepare(sql).unwrap();
        let rows = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
        rows.collect::<rusqlite::Result<Vec<_>>>().unwrap()
    }

    #[tokio::test]
    async fn reopening_an_existing_db_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("encore.db");

        {
            let store = DaemonStore::open(&path).await.unwrap();
            store
                .record_frontend_port("app", "default", "web", 4321)
                .unwrap();
        }
        // Re-opening migrates again (NoChange) and preserves data.
        let store = DaemonStore::open(&path).await.unwrap();
        assert_eq!(
            store.frontend_port("app", "default", "web").unwrap(),
            Some(4321)
        );
    }

    #[tokio::test]
    async fn coexists_with_a_go_created_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("encore.db");

        // Simulate a database the legacy Go daemon already created and migrated:
        // its golang-migrate `schema_migrations` at some version, its
        // `app`/`namespace` tables, and a tracked app.
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE schema_migrations (version BIGINT NOT NULL PRIMARY KEY, dirty BOOLEAN NOT NULL);
                 INSERT INTO schema_migrations (version, dirty) VALUES (5, 0);
                 CREATE TABLE app (root TEXT PRIMARY KEY, local_id TEXT NOT NULL, platform_id TEXT NULL, updated_at TEXT NOT NULL);
                 INSERT INTO app (root, local_id, platform_id, updated_at) VALUES ('/legacy', 'legacy-app', NULL, '2020-01-01 00:00:00');",
            )
            .unwrap();
        }

        // Opening must not error and must leave the Go daemon's app row as it
        // was: nothing of it is taken into this daemon's own tables either.
        let store = DaemonStore::open(&path).await.unwrap();
        assert_eq!(column(&store, "SELECT root FROM app"), ["/legacy"]);
        assert!(column(&store, "SELECT key FROM app_registry").is_empty());

        // The Go daemon's `schema_migrations` is untouched, and the Rust daemon
        // tracks its own version in a separate table.
        let conn = store.conn();
        let go_version: i64 = conn
            .query_row("SELECT version FROM schema_migrations", [], |r| r.get(0))
            .unwrap();
        assert_eq!(go_version, 5);
        let rust_version: i64 = conn
            .query_row(&format!("SELECT version FROM {VERSION_TABLE}"), [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(rust_version, 13);
    }

    #[tokio::test]
    async fn records_and_looks_up_app_ports_per_workspace() {
        let store = DaemonStore::in_memory().await.unwrap();
        assert_eq!(store.app_port("shop", "default").unwrap(), None);
        store.record_app_port("shop", "default", 4000).unwrap();
        store.record_app_port("shop", "pr-123", 4001).unwrap();
        assert_eq!(store.app_port("shop", "default").unwrap(), Some(4000));
        assert_eq!(store.app_port("shop", "pr-123").unwrap(), Some(4001));
        // The last one recorded is the one taken again.
        store.record_app_port("shop", "default", 4100).unwrap();
        assert_eq!(store.app_port("shop", "default").unwrap(), Some(4100));
        assert_eq!(store.app_port("other", "default").unwrap(), None);
    }

    #[tokio::test]
    async fn records_and_looks_up_frontend_ports() {
        let store = DaemonStore::in_memory().await.unwrap();

        assert!(
            store
                .frontend_port("app", "default", "web")
                .unwrap()
                .is_none()
        );

        store
            .record_frontend_port("app", "default", "web", 4321)
            .unwrap();
        assert_eq!(
            store.frontend_port("app", "default", "web").unwrap(),
            Some(4321)
        );

        // Re-recording replaces the port.
        store
            .record_frontend_port("app", "default", "web", 5555)
            .unwrap();
        assert_eq!(
            store.frontend_port("app", "default", "web").unwrap(),
            Some(5555)
        );

        // Keyed by (app, namespace, frontend): other keys are isolated.
        assert!(
            store
                .frontend_port("app", "other", "web")
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .frontend_port("app", "default", "admin")
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .frontend_port("other", "default", "web")
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn the_worktrees_an_older_daemon_recorded_become_workspaces() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("encore.db");
        {
            let conn = at_version(&path, 3).await;
            conn.lock().unwrap().execute_batch(
                "INSERT INTO worktree (app_id, name, root, vcs, created_at, last_seen_at) VALUES
                   ('shop-ab12', 'default', '/src/shop', 'git', '2026-01-01 00:00:00', '2026-03-01 00:00:00'),
                   ('shop-ab12', 'feature', '/src/shop-feature', 'git', '2026-02-01 00:00:00', '2026-02-02 00:00:00'),
                   ('notes', 'default', '/src/notes', 'none', '2026-01-05 00:00:00', '2026-01-06 00:00:00'),
                   -- One root left under two names: `worktree` was keyed by name.
                   ('notes', 'old-name', '/src/renamed', 'jj', '2026-01-07 00:00:00', '2026-01-08 00:00:00'),
                   ('notes', 'new-name', '/src/renamed', 'jj', '2026-01-07 00:00:00', '2026-01-09 00:00:00');",
            )
            .unwrap();
        }

        let store = DaemonStore::open(&path).await.unwrap();
        // Each app keeps its id as its key: that is what its data is under.
        assert_eq!(
            column(&store, "SELECT key FROM app_registry ORDER BY key"),
            ["notes", "shop-ab12"]
        );
        assert_eq!(
            column(
                &store,
                "SELECT created_at FROM app_registry WHERE key = 'shop-ab12'"
            ),
            ["2026-01-01 00:00:00"]
        );
        // Whether an app is linked is not something `worktree` said.
        assert!(
            column(
                &store,
                "SELECT key FROM app_registry WHERE cloud_id IS NOT NULL"
            )
            .is_empty()
        );
        // One workspace per root, under the name it was last seen by.
        assert_eq!(
            column(
                &store,
                "SELECT app_key || '#' || name || ' ' || root FROM workspace ORDER BY root"
            ),
            [
                "notes#default /src/notes",
                "notes#new-name /src/renamed",
                "shop-ab12#default /src/shop",
                "shop-ab12#feature /src/shop-feature",
            ]
        );
        // The repository of each is looked at when it is next seen.
        assert!(column(&store, "SELECT root FROM workspace WHERE repo IS NOT NULL").is_empty());
        assert!(
            column(
                &store,
                "SELECT name FROM sqlite_master WHERE name = 'worktree'"
            )
            .is_empty()
        );
    }

    #[tokio::test]
    async fn the_checkouts_recorded_under_a_verbatim_path_are_looked_at_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("encore.db");
        {
            let conn = at_version(&path, 10).await;
            conn.lock().unwrap().execute_batch(
                r"INSERT INTO app_registry (key, cloud_id, created_at) VALUES
                   ('shop', NULL, '2026-01-01 00:00:00'),
                   ('notes', NULL, '2026-01-01 00:00:00');
                 INSERT INTO workspace (root, app_key, name, vcs, repo, created_at, last_seen_at) VALUES
                   ('\\?\C:\src\shop', 'shop', 'default', 'git', '\\?\C:\src\shop\.git:', '2026-01-01 00:00:00', '2026-03-01 00:00:00'),
                   ('C:\src\notes', 'notes', 'default', 'git', 'C:\src\notes\.git:', '2026-01-01 00:00:00', '2026-03-01 00:00:00');",
            )
            .unwrap();
        }

        let store = DaemonStore::open(&path).await.unwrap();
        // The one recorded verbatim is unsettled, as a row an older daemon
        // left is, and is found under its usual spelling when next seen.
        assert_eq!(
            column(&store, "SELECT root FROM workspace WHERE repo IS NULL"),
            [r"\\?\C:\src\shop"]
        );
        assert_eq!(
            column(&store, "SELECT repo FROM workspace WHERE repo IS NOT NULL"),
            [r"C:\src\notes\.git:"]
        );
    }

    #[tokio::test]
    async fn an_older_daemon_gets_its_worktrees_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("encore.db");
        {
            let conn = at_version(&path, 4).await;
            conn.lock().unwrap().execute_batch(
                "INSERT INTO app_registry (key, cloud_id, created_at) VALUES ('shop', 'shop-ab12', '2026-01-01 00:00:00');
                 INSERT INTO workspace (root, app_key, name, vcs, repo, created_at, last_seen_at) VALUES
                   ('/src/shop', 'shop', 'default', 'git', '/src/shop/.git:', '2026-01-01 00:00:00', '2026-03-01 00:00:00');",
            )
            .unwrap();
            migrator(conn.clone()).unwrap().migrate(3).await.unwrap();
            let conn = conn.lock().unwrap();
            let row: (String, String, String) = conn
                .query_row("SELECT app_id, name, root FROM worktree", [], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .unwrap();
            assert_eq!(
                row,
                (
                    "shop".to_string(),
                    "default".to_string(),
                    "/src/shop".to_string()
                )
            );
        }
        // And forward again.
        let store = DaemonStore::open(&path).await.unwrap();
        assert_eq!(column(&store, "SELECT root FROM workspace"), ["/src/shop"]);
    }

    #[tokio::test]
    async fn a_transaction_that_fails_leaves_nothing_behind() {
        let store = DaemonStore::in_memory().await.unwrap();
        let failed: Result<(), StoreError> = store.transaction(|tx| {
            tx.execute(
                "INSERT INTO app_registry (key, cloud_id, created_at) VALUES ('shop', NULL, datetime('now'))",
                [],
            )?;
            // No such app: the foreign key refuses it.
            tx.execute(
                "INSERT INTO workspace (root, app_key, name, vcs, created_at, last_seen_at) \
                 VALUES ('/src/shop', 'nope', 'default', 'none', datetime('now'), datetime('now'))",
                [],
            )?;
            Ok(())
        });
        assert!(failed.is_err());
        assert!(column(&store, "SELECT key FROM app_registry").is_empty());
    }
}
