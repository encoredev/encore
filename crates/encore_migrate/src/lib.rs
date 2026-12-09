//! Database schema migrations with pluggable sources and backends.
//!
//! `encore_migrate` is a small, golang-migrate-shaped migration engine. Two
//! seams are pluggable behind trait objects:
//!
//! * [`Source`] — where migrations come from. A migration is a versioned pair of
//!   `up`/`down` SQL files; [`FileSource`] discovers them on the local
//!   filesystem. The trait is the seam for other backends (object storage, an
//!   embedded bundle, …).
//! * [`Database`] — what the migrations run against, and how the applied version
//!   is tracked. [`PostgresDriver`], and with features, `SqliteDriver` and
//!   `ClickHouseDriver` (golang-migrate's ClickHouse version table).
//!
//! The [`Migrator`] ties the two together and exposes the familiar
//! `up`/`down`/`steps`/`migrate`/`force`/`version` operations.
//!
//! # Migration files
//!
//! Files follow the golang-migrate convention
//! `{version}_{identifier}.{up|down}.{ext}`, e.g. `1_create_users.up.sql` and
//! `1_create_users.down.sql`. The version is the leading integer; migrations are
//! applied lowest-version-first going up and highest-version-first going down.
//!
//! # Tracking and modes
//!
//! Applied state lives in a `schema_migrations` table compatible with
//! golang-migrate: a single row of `(version bigint, dirty boolean)`. There are
//! two ways to keep it in sync, selected with [`Mode`]:
//!
//! * [`Mode::Dirty`] (default) — the golang-migrate protocol. Each migration is
//!   bracketed by `set_version(target, dirty=true)` → run SQL →
//!   `set_version(target, dirty=false)`. If the process dies mid-migration the
//!   row is left `dirty`, and recovery requires a manual [`Migrator::force`].
//!
//! * [`Mode::Atomic`] — appends `\n; UPDATE schema_migrations SET version = <N>`
//!   to the migration body and runs the whole thing as a single simple-query
//!   batch. Postgres wraps a multi-statement simple query in one implicit
//!   transaction, so the migration and the version bump commit (or roll back)
//!   together. The `dirty` flag is never used.
//!
//!   Atomic mode only works for **transaction-safe** migrations: it breaks if a
//!   statement cannot run inside a transaction (`CREATE DATABASE`,
//!   `CREATE INDEX CONCURRENTLY`, `VACUUM`, some `ALTER TYPE ... ADD VALUE`) or
//!   if the body contains an explicit `BEGIN`/`COMMIT`. Such migrations must use
//!   the default [`Mode::Dirty`].
//!
//! To keep the literal `UPDATE` in atomic mode valid, the version table is
//! seeded with a single [`NIL_VERSION`] row when created; an empty table and a
//! seeded `NIL_VERSION` row are read back identically, so the table stays
//! drop-in compatible with existing golang-migrate tooling.

pub mod database;
pub mod error;
pub mod source;

mod migrate;

#[cfg(feature = "clickhouse")]
pub use database::{ClickHouseDriver, ClickHouseOptions};
pub use database::{Database, PostgresDriver, PostgresOptions};
#[cfg(feature = "sqlite")]
pub use database::{SqliteDriver, SqliteOptions};
// Re-exported so consumers can name the connection type [`SqliteDriver`] borrows
// without depending on a (matching) `rusqlite` version themselves.
pub use error::{DatabaseError, MigrateError, SourceError};
pub use migrate::{Migrator, Mode};
#[cfg(feature = "sqlite")]
pub use rusqlite;
pub use source::{
    Direction, EmbeddedMigration, EmbeddedSource, FileSource, MigrationContent, Source,
};

/// The recorded version meaning "no migrations have been applied".
pub const NIL_VERSION: i64 = -1;
