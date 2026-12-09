//! Migration database backends: applying SQL and tracking the applied version.

#[cfg(feature = "clickhouse")]
mod clickhouse;
mod postgres;
#[cfg(feature = "sqlite")]
mod sqlite;

#[cfg(feature = "clickhouse")]
pub use clickhouse::{ClickHouseDriver, ClickHouseOptions};
pub use postgres::{PostgresDriver, PostgresOptions};
#[cfg(feature = "sqlite")]
pub use sqlite::{SqliteDriver, SqliteOptions};

use async_trait::async_trait;

use crate::error::DatabaseError;

/// A pluggable database backend for migrations.
///
/// The [`Migrator`](crate::Migrator) holds the lock for an entire run, so a
/// driver should keep a single connection (the advisory lock is bound to the
/// session). All methods operate against the version-tracking table managed by
/// [`ensure_version_table`](Database::ensure_version_table).
#[async_trait]
pub trait Database: Send + Sync {
    /// Acquires the exclusive migration lock, blocking until it is available.
    async fn lock(&self) -> Result<(), DatabaseError>;

    /// Releases the migration lock.
    async fn unlock(&self) -> Result<(), DatabaseError>;

    /// Creates the version-tracking table if it does not exist, ensuring a
    /// single row is present.
    async fn ensure_version_table(&self) -> Result<(), DatabaseError>;

    /// Runs a migration body (which may contain multiple statements).
    async fn run(&self, sql: &str) -> Result<(), DatabaseError>;

    /// Records the applied `version` and `dirty` flag.
    async fn set_version(&self, version: i64, dirty: bool) -> Result<(), DatabaseError>;

    /// Reads the currently recorded `(version, dirty)`, returning
    /// `(NIL_VERSION, false)` when nothing has been applied.
    async fn version(&self) -> Result<(i64, bool), DatabaseError>;

    /// Runs `sql` and bumps the recorded version to `target_version` in a single
    /// implicit transaction, never touching the `dirty` flag.
    async fn apply_atomic(&self, sql: &str, target_version: i64) -> Result<(), DatabaseError>;
}
