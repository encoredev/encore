//! A filesystem-backed [`Source`].

use std::path::{Path, PathBuf};

use async_trait::async_trait;

use crate::error::SourceError;
use crate::source::{Direction, MigrationContent, Migrations, Source, parse_filename};

/// A migration source that reads `{version}_{name}.{up|down}.{ext}` files from a
/// directory.
///
/// The directory is scanned once at construction to build the version index;
/// files whose names do not match the migration pattern are ignored, so a
/// directory may also hold unrelated files (a `README`, for instance).
#[derive(Debug)]
pub struct FileSource {
    dir: PathBuf,
    migrations: Migrations,
}

impl FileSource {
    /// Scans `dir` and builds the migration index.
    pub async fn new(dir: impl AsRef<Path>) -> Result<Self, SourceError> {
        let dir = dir.as_ref().to_path_buf();
        let mut migrations = Migrations::new();

        let mut entries = tokio::fs::read_dir(&dir).await?;
        while let Some(entry) = entries.next_entry().await? {
            if !entry.file_type().await?.is_file() {
                continue;
            }
            let name = match entry.file_name().into_string() {
                Ok(name) => name,
                Err(_) => continue, // non-UTF-8 filename: not a migration.
            };
            match parse_filename(&name) {
                Ok(parsed) => migrations.append(&parsed, name)?,
                Err(_) => continue, // not a migration file: ignore.
            }
        }

        Ok(Self { dir, migrations })
    }

    /// Reads and parses one migration file.
    async fn read(&self, raw: &str) -> Result<MigrationContent, SourceError> {
        let identifier = parse_filename(raw)?.identifier;
        let sql = tokio::fs::read_to_string(self.dir.join(raw)).await?;
        Ok(MigrationContent { identifier, sql })
    }
}

#[async_trait]
impl Source for FileSource {
    fn first(&self) -> Option<u64> {
        self.migrations.first()
    }

    fn prev(&self, version: u64) -> Option<u64> {
        self.migrations.prev(version)
    }

    fn next(&self, version: u64) -> Option<u64> {
        self.migrations.next(version)
    }

    async fn read_up(&self, version: u64) -> Result<MigrationContent, SourceError> {
        let raw = self
            .migrations
            .up(version)
            .ok_or(SourceError::NotFound {
                version,
                direction: Direction::Up,
            })?
            .to_string();
        self.read(&raw).await
    }

    async fn read_down(&self, version: u64) -> Result<MigrationContent, SourceError> {
        let raw = self
            .migrations
            .down(version)
            .ok_or(SourceError::NotFound {
                version,
                direction: Direction::Down,
            })?
            .to_string();
        self.read(&raw).await
    }
}
