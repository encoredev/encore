//! Typed errors for the migration engine.

use crate::source::Direction;

/// An error reading or indexing migrations from a [`Source`](crate::Source).
#[derive(Debug, thiserror::Error)]
pub enum SourceError {
    /// An I/O error reading the migration source.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// A filename did not match the `{version}_{name}.{up|down}.{ext}` pattern.
    #[error("could not parse migration filename {filename:?}")]
    Parse {
        /// The offending filename.
        filename: String,
    },

    /// No migration of the requested direction exists for the version.
    #[error("no {direction} migration found for version {version}")]
    NotFound {
        /// The requested version.
        version: u64,
        /// The requested direction.
        direction: Direction,
    },

    /// Two migrations share the same version and direction.
    #[error("duplicate {direction} migration for version {version}")]
    Duplicate {
        /// The duplicated version.
        version: u64,
        /// The duplicated direction.
        direction: Direction,
    },
}

/// An error talking to the migration [`Database`](crate::Database).
#[derive(Debug, thiserror::Error)]
pub enum DatabaseError {
    /// Connecting to the database failed.
    #[error("could not connect to database: {0}")]
    Connect(#[source] tokio_postgres::Error),

    /// A query against the database failed.
    #[error("database query failed: {0}")]
    Query(#[source] tokio_postgres::Error),

    /// An error from the SQLite backend.
    #[cfg(feature = "sqlite")]
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    /// A ClickHouse call failed.
    #[cfg(feature = "clickhouse")]
    #[error("{0}")]
    ClickHouse(#[from] encore_clickhouse::Error),

    /// One of a ClickHouse migration's statements failed. Those before it
    /// were applied: ClickHouse can't roll them back.
    #[cfg(feature = "clickhouse")]
    #[error("statement {index} of {count} failed: {source}\n\n{statement}")]
    ClickHouseStatement {
        index: usize,
        count: usize,
        statement: String,
        #[source]
        source: encore_clickhouse::Error,
    },

    /// The migration lock could not be acquired because it is already held.
    #[error("could not acquire migration lock (already locked)")]
    Locked,

    /// An unlock was attempted while the lock was not held.
    #[error("migration lock is not held")]
    NotLocked,
}

/// A top-level migration error.
#[derive(Debug, thiserror::Error)]
pub enum MigrateError {
    /// An error originating from the migration source.
    #[error(transparent)]
    Source(#[from] SourceError),

    /// An error originating from the database backend.
    #[error(transparent)]
    Database(#[from] DatabaseError),

    /// The database is marked dirty from a previously failed migration.
    #[error("database is dirty at version {version}; force a version to recover")]
    Dirty {
        /// The version recorded when the failure occurred.
        version: i64,
    },

    /// There were no migrations to apply.
    #[error("no change")]
    NoChange,
}
