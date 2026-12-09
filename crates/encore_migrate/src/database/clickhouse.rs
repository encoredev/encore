//! The ClickHouse migration backend.
//!
//! Its version table has golang-migrate's ClickHouse columns, so a database
//! migrated by golang-migrate (as the platform's own ClickHouse is) keeps its
//! state:
//!
//! ```sql
//! CREATE TABLE schema_migrations (version Int64, dirty UInt8, sequence UInt64)
//!   ENGINE = MergeTree ORDER BY sequence
//! ```
//!
//! It is append-only: each version change is a new row, and the current one
//! is the row with the highest `sequence`. golang-migrate makes it a `TinyLog`,
//! which ClickHouse Cloud doesn't take; one that exists already is used as it
//! is.
//!
//! ClickHouse has neither transactions nor locks. A migration file's
//! statements run one at a time (split with
//! [`encore_clickhouse::split_statements`]), bracketed by the dirty flag: a
//! failure part way leaves the version dirty. Mutations (`ALTER … UPDATE`,
//! `ALTER … DELETE`) are waited for before the next statement runs. The lock
//! is only within this process, across its drivers of a database: Encore
//! runs a database's migrations from one place at a time. A second migration
//! of a locked database fails rather than waits, as it read the version
//! before it locked.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use encore_clickhouse::{Client, Credentials, Request, Value, quote_ident, split_statements};

use crate::NIL_VERSION;
use crate::database::Database;
use crate::error::DatabaseError;

/// Configuration for a [`ClickHouseDriver`].
#[derive(Debug, Clone)]
pub struct ClickHouseOptions {
    /// The version-tracking table name. Defaults to `schema_migrations`.
    pub table: String,
    /// The user to migrate as, when not the client's own.
    pub credentials: Option<Credentials>,
    /// Settings for every statement, beside the driver's own.
    pub settings: Vec<(String, String)>,
}

impl Default for ClickHouseOptions {
    fn default() -> Self {
        Self {
            table: "schema_migrations".to_string(),
            credentials: None,
            settings: Vec::new(),
        }
    }
}

/// The databases locked in this process, by [`ClickHouseDriver::lock_key`].
static LOCKED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

/// A lock on a database, released when it is dropped: when it is unlocked,
/// or its driver is dropped mid-migration.
struct Held(String);

impl Drop for Held {
    fn drop(&mut self) {
        LOCKED.lock().unwrap().remove(&self.0);
    }
}

/// A ClickHouse-backed migration [`Database`]: one database on a server.
pub struct ClickHouseDriver {
    client: Client,
    database: String,
    options: ClickHouseOptions,
    /// The lock on the database, while this driver holds it.
    held: Mutex<Option<Held>>,
    /// The last `sequence` written, so this process's rows stay ordered even
    /// when the clock doesn't move between two of them.
    last_sequence: AtomicU64,
}

impl ClickHouseDriver {
    pub fn new(client: Client, database: impl Into<String>, options: ClickHouseOptions) -> Self {
        Self {
            client,
            database: database.into(),
            options,
            held: Mutex::new(None),
            last_sequence: AtomicU64::new(0),
        }
    }

    fn request(&self, sql: impl Into<String>) -> Request {
        let mut r = Request::new(sql).database(&self.database);
        r.credentials = self.options.credentials.clone();
        r.settings = self.options.settings.clone();
        r
    }

    fn table(&self) -> String {
        quote_ident(&self.options.table)
    }

    /// What the lock is on: the server, the database and its version table.
    fn lock_key(&self) -> String {
        format!(
            "{}\0{}\0{}",
            self.client.url(),
            self.database,
            self.options.table
        )
    }

    fn next_sequence(&self) -> u64 {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or_default();
        let mut prev = self.last_sequence.load(Ordering::SeqCst);
        loop {
            let next = now.max(prev + 1);
            match self.last_sequence.compare_exchange(
                prev,
                next,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return next,
                Err(p) => prev = p,
            }
        }
    }
}

#[async_trait]
impl Database for ClickHouseDriver {
    async fn lock(&self) -> Result<(), DatabaseError> {
        let mut held = self.held.lock().unwrap();
        if held.is_some() {
            return Err(DatabaseError::Locked);
        }
        let key = self.lock_key();
        if !LOCKED.lock().unwrap().insert(key.clone()) {
            return Err(DatabaseError::Locked);
        }
        *held = Some(Held(key));
        Ok(())
    }

    async fn unlock(&self) -> Result<(), DatabaseError> {
        self.held
            .lock()
            .unwrap()
            .take()
            .map(drop)
            .ok_or(DatabaseError::NotLocked)
    }

    async fn ensure_version_table(&self) -> Result<(), DatabaseError> {
        let sql = format!(
            "CREATE TABLE IF NOT EXISTS {} (version Int64, dirty UInt8, sequence UInt64) \
             ENGINE = MergeTree ORDER BY sequence",
            self.table()
        );
        self.client.exec(self.request(sql)).await?;
        Ok(())
    }

    async fn run(&self, sql: &str) -> Result<(), DatabaseError> {
        let statements = split_statements(sql);
        let count = statements.len();
        for (i, statement) in statements.into_iter().enumerate() {
            let req = self
                .request(statement.clone())
                // Wait for a data migration's mutations, and its inserts.
                .setting("mutations_sync", "1")
                .setting("alter_sync", "1")
                .setting("async_insert", "0");
            if let Err(source) = self.client.exec(req).await {
                return Err(DatabaseError::ClickHouseStatement {
                    index: i + 1,
                    count,
                    statement,
                    source,
                });
            }
        }
        Ok(())
    }

    async fn set_version(&self, version: i64, dirty: bool) -> Result<(), DatabaseError> {
        let sql = format!(
            "INSERT INTO {} (version, dirty, sequence) VALUES ({{v:Int64}}, {{d:UInt8}}, {{s:UInt64}})",
            self.table()
        );
        let req = self
            .request(sql)
            .param("v", &Value::Int(version))
            .param("d", &Value::UInt(u64::from(dirty)))
            .param("s", &Value::UInt(self.next_sequence()))
            .setting("async_insert", "0");
        self.client.exec(req).await?;
        Ok(())
    }

    async fn version(&self) -> Result<(i64, bool), DatabaseError> {
        let sql = format!(
            "SELECT version, dirty FROM {} ORDER BY sequence DESC LIMIT 1",
            self.table()
        );
        let rows = self
            .client
            .query(self.request(sql))
            .await?
            .collect()
            .await?;
        let Some(row) = rows.into_iter().next() else {
            return Ok((NIL_VERSION, false));
        };
        let version = match row.first() {
            Some(Value::Int(v)) => *v,
            Some(Value::UInt(v)) => *v as i64,
            _ => NIL_VERSION,
        };
        let dirty = match row.get(1) {
            Some(Value::UInt(d)) => *d != 0,
            Some(Value::Int(d)) => *d != 0,
            Some(Value::Bool(d)) => *d,
            _ => false,
        };
        Ok((version, dirty))
    }

    /// ClickHouse has no transactions: this runs the migration, then records
    /// the version, with nothing in between to undo the one if the other
    /// fails. Use [`Mode::Dirty`](crate::Mode::Dirty).
    async fn apply_atomic(&self, sql: &str, target_version: i64) -> Result<(), DatabaseError> {
        self.run(sql).await?;
        self.set_version(target_version, false).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use encore_clickhouse::ClientConfig;

    fn driver(url: &str, database: &str) -> ClickHouseDriver {
        let client = Client::new(ClientConfig {
            url: url.into(),
            tls: None,
            max_connections: 1,
            credentials: None,
        })
        .unwrap();
        ClickHouseDriver::new(client, database, ClickHouseOptions::default())
    }

    /// Two drivers of one database, as two operations make, can't both
    /// migrate it; one of another database or server can.
    #[tokio::test]
    async fn a_database_is_locked_across_its_drivers() {
        let url = "http://127.0.0.1:1";
        let first = driver(url, "locked_db");
        let second = driver(url, "locked_db");
        first.lock().await.unwrap();
        assert!(matches!(second.lock().await, Err(DatabaseError::Locked)));
        assert!(matches!(first.lock().await, Err(DatabaseError::Locked)));
        driver(url, "other_db").lock().await.unwrap();
        driver("http://127.0.0.2:1", "locked_db")
            .lock()
            .await
            .unwrap();

        first.unlock().await.unwrap();
        assert!(matches!(
            first.unlock().await,
            Err(DatabaseError::NotLocked)
        ));
        second.lock().await.unwrap();
        // A driver dropped holding it, as a canceled migration's is, lets go.
        drop(second);
        first.lock().await.unwrap();
    }
}
