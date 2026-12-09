//! The SQLite migration backend.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use rusqlite::Connection;

use crate::NIL_VERSION;
use crate::database::Database;
use crate::error::DatabaseError;

/// Configuration for a [`SqliteDriver`].
#[derive(Debug, Clone)]
pub struct SqliteOptions {
    /// The version-tracking table name. Defaults to `schema_migrations`.
    pub table: String,
}

impl Default for SqliteOptions {
    fn default() -> Self {
        Self {
            table: "schema_migrations".to_string(),
        }
    }
}

/// A SQLite-backed migration [`Database`].
///
/// The connection is shared behind an [`Arc<Mutex<_>>`] so the caller can keep
/// using it for its own queries after migrations have run (SQLite has no
/// session-scoped advisory lock, so there is nothing tied to a dedicated
/// connection — see [`lock`](Database::lock)).
///
/// `rusqlite` is synchronous; the [`Database`] methods are `async` only to match
/// the trait, and never hold the mutex guard across an `await`.
pub struct SqliteDriver {
    conn: Arc<Mutex<Connection>>,
    table: String,
    is_locked: AtomicBool,
}

impl SqliteDriver {
    /// Wraps a shared connection. The connection is expected to already have any
    /// desired pragmas (`journal_mode`, `busy_timeout`, …) applied.
    pub fn new(conn: Arc<Mutex<Connection>>, options: SqliteOptions) -> Self {
        Self {
            conn,
            table: options.table,
            is_locked: AtomicBool::new(false),
        }
    }

    /// The double-quoted version-tracking table name.
    fn quoted_table(&self) -> String {
        format!("\"{}\"", self.table.replace('"', "\"\""))
    }

    /// Locks the connection mutex, panicking only if a previous holder panicked
    /// mid-migration (an unrecoverable, should-never-happen state).
    fn lock_conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn
            .lock()
            .expect("migration connection mutex poisoned")
    }
}

#[async_trait]
impl Database for SqliteDriver {
    async fn lock(&self) -> Result<(), DatabaseError> {
        // SQLite has no advisory lock; an in-process flag is enough, matching
        // golang-migrate's sqlite3 driver. The daemon is single-process.
        if self
            .is_locked
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(DatabaseError::Locked);
        }
        Ok(())
    }

    async fn unlock(&self) -> Result<(), DatabaseError> {
        if self
            .is_locked
            .compare_exchange(true, false, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(DatabaseError::NotLocked);
        }
        Ok(())
    }

    async fn ensure_version_table(&self) -> Result<(), DatabaseError> {
        let q = self.quoted_table();
        // Create the table, then seed exactly one NIL_VERSION row if empty — the
        // same trick the Postgres driver uses so atomic mode's `UPDATE` always
        // affects a row and an empty table reads back identically to a seeded one.
        let sql = format!(
            "CREATE TABLE IF NOT EXISTS {q} (\
                 version BIGINT NOT NULL PRIMARY KEY, \
                 dirty BOOLEAN NOT NULL DEFAULT 0);\n\
             INSERT INTO {q} (version, dirty) \
                 SELECT {NIL_VERSION}, 0 WHERE NOT EXISTS (SELECT 1 FROM {q});"
        );
        self.lock_conn().execute_batch(&sql)?;
        Ok(())
    }

    async fn run(&self, sql: &str) -> Result<(), DatabaseError> {
        self.lock_conn().execute_batch(sql)?;
        Ok(())
    }

    async fn set_version(&self, version: i64, dirty: bool) -> Result<(), DatabaseError> {
        let q = self.quoted_table();
        // DELETE + INSERT keeps the table single-row regardless of prior state.
        // `version`/`dirty` are numeric/boolean, so formatting them is
        // injection-safe (`dirty as i64` yields SQLite's 0/1).
        let sql = format!(
            "DELETE FROM {q};\nINSERT INTO {q} (version, dirty) VALUES ({version}, {});",
            dirty as i64
        );
        self.lock_conn().execute_batch(&sql)?;
        Ok(())
    }

    async fn version(&self) -> Result<(i64, bool), DatabaseError> {
        let q = self.quoted_table();
        let conn = self.lock_conn();
        let row = conn.query_row(
            &format!("SELECT version, dirty FROM {q} LIMIT 1"),
            [],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, bool>(1)?)),
        );
        match row {
            Ok(v) => Ok(v),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok((NIL_VERSION, false)),
            Err(e) => Err(DatabaseError::Sqlite(e)),
        }
    }

    async fn apply_atomic(&self, sql: &str, target_version: i64) -> Result<(), DatabaseError> {
        let q = self.quoted_table();
        // SQLite's `execute_batch` does not wrap statements in a transaction, so
        // run the body and the version bump inside an explicit transaction for
        // all-or-nothing application.
        let mut conn = self.lock_conn();
        let tx = conn.transaction()?;
        tx.execute_batch(sql)?;
        tx.execute_batch(&format!("UPDATE {q} SET version = {target_version};"))?;
        tx.commit()?;
        Ok(())
    }
}
