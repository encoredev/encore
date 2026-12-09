//! An in-memory [`Source`] for migrations compiled into the binary.
//!
//! Unlike [`FileSource`](crate::FileSource), which scans a directory at runtime,
//! an `EmbeddedSource` holds the migration bodies directly — typically supplied
//! via `include_str!` — so a binary can carry its own schema with no files on
//! disk.

use std::collections::HashMap;

use async_trait::async_trait;

use crate::error::SourceError;
use crate::source::{Direction, MigrationContent, Migrations, Source};

/// One migration bundled into an [`EmbeddedSource`]: its version, identifier, and
/// `up`/`down` SQL bodies. `down` is optional, mirroring the filesystem layout
/// where a migration may ship without a reverse step.
#[derive(Debug, Clone)]
pub struct EmbeddedMigration {
    /// The migration's version (applied lowest-first going up).
    pub version: u64,
    /// A human-readable identifier (e.g. `initial_schema`).
    pub identifier: String,
    /// The `up` SQL body. May contain multiple statements.
    pub up: String,
    /// The `down` SQL body, if any.
    pub down: Option<String>,
}

/// A [`Source`] backed by migrations held in memory.
#[derive(Debug, Default)]
pub struct EmbeddedSource {
    index: Migrations,
    /// Bodies keyed by `(version, direction)`.
    bodies: HashMap<(u64, Direction), MigrationContent>,
}

impl EmbeddedSource {
    /// Builds a source from a set of [`EmbeddedMigration`]s.
    ///
    /// Rejects two migrations sharing the same `(version, direction)` with
    /// [`SourceError::Duplicate`].
    pub fn new(
        migrations: impl IntoIterator<Item = EmbeddedMigration>,
    ) -> Result<Self, SourceError> {
        let mut source = Self::default();
        for m in migrations {
            source.add(Direction::Up, m.version, &m.identifier, m.up)?;
            if let Some(down) = m.down {
                source.add(Direction::Down, m.version, &m.identifier, down)?;
            }
        }
        Ok(source)
    }

    /// Records one direction's body, updating the version index.
    fn add(
        &mut self,
        direction: Direction,
        version: u64,
        identifier: &str,
        sql: String,
    ) -> Result<(), SourceError> {
        if self.bodies.contains_key(&(version, direction)) {
            return Err(SourceError::Duplicate { version, direction });
        }
        // Reuse the shared index for ordering/navigation; the raw "filename" it
        // stores is unused here, so a synthetic one is fine.
        let parsed = crate::source::ParsedMigration {
            version,
            identifier: identifier.to_string(),
            direction,
        };
        self.index
            .append(&parsed, format!("{version}_{identifier}.{direction}.sql"))?;
        self.bodies.insert(
            (version, direction),
            MigrationContent {
                identifier: identifier.to_string(),
                sql,
            },
        );
        Ok(())
    }

    /// Returns the stored body for `(version, direction)`, or `NotFound`.
    fn read(&self, version: u64, direction: Direction) -> Result<MigrationContent, SourceError> {
        self.bodies
            .get(&(version, direction))
            .cloned()
            .ok_or(SourceError::NotFound { version, direction })
    }
}

#[async_trait]
impl Source for EmbeddedSource {
    fn first(&self) -> Option<u64> {
        self.index.first()
    }

    fn prev(&self, version: u64) -> Option<u64> {
        self.index.prev(version)
    }

    fn next(&self, version: u64) -> Option<u64> {
        self.index.next(version)
    }

    async fn read_up(&self, version: u64) -> Result<MigrationContent, SourceError> {
        self.read(version, Direction::Up)
    }

    async fn read_down(&self, version: u64) -> Result<MigrationContent, SourceError> {
        self.read(version, Direction::Down)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn migration(version: u64, with_down: bool) -> EmbeddedMigration {
        EmbeddedMigration {
            version,
            identifier: format!("m{version}"),
            up: format!("CREATE TABLE t{version} (id int);"),
            down: with_down.then(|| format!("DROP TABLE t{version};")),
        }
    }

    #[tokio::test]
    async fn indexes_and_reads_bodies() {
        let source = EmbeddedSource::new([migration(1, true), migration(2, false)]).unwrap();

        assert_eq!(source.first(), Some(1));
        assert_eq!(source.next(1), Some(2));
        assert_eq!(source.next(2), None);
        assert_eq!(source.prev(2), Some(1));

        assert_eq!(
            source.read_up(1).await.unwrap().sql,
            "CREATE TABLE t1 (id int);"
        );
        assert_eq!(source.read_down(1).await.unwrap().sql, "DROP TABLE t1;");
        assert_eq!(source.read_up(1).await.unwrap().identifier, "m1");
    }

    #[tokio::test]
    async fn missing_down_is_not_found() {
        let source = EmbeddedSource::new([migration(1, false)]).unwrap();
        assert!(matches!(
            source.read_down(1).await,
            Err(SourceError::NotFound {
                version: 1,
                direction: Direction::Down
            })
        ));
    }

    #[test]
    fn rejects_duplicate_versions() {
        let err = EmbeddedSource::new([migration(1, true), migration(1, true)]).unwrap_err();
        assert!(matches!(
            err,
            SourceError::Duplicate {
                version: 1,
                direction: Direction::Up
            }
        ));
    }
}
