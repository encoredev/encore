//! Migration sources: where migrations come from and how they are indexed.
//!
//! A [`Source`] exposes a sorted set of integer versions, each of which may have
//! an `up` and/or `down` migration. The index operations ([`Source::first`],
//! [`Source::next`], [`Source::prev`]) are pure lookups; reading a migration's
//! SQL body is asynchronous so that non-filesystem sources are possible.

mod embedded;
mod file;

pub use embedded::{EmbeddedMigration, EmbeddedSource};
pub use file::FileSource;

use std::collections::HashMap;

use async_trait::async_trait;

use crate::error::SourceError;

/// The direction of a migration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Direction {
    /// A forward (`up`) migration.
    Up,
    /// A backward (`down`) migration.
    Down,
}

impl std::fmt::Display for Direction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Direction::Up => f.write_str("up"),
            Direction::Down => f.write_str("down"),
        }
    }
}

/// The contents of one migration: its human-readable identifier and SQL body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationContent {
    /// The identifier parsed from the filename (e.g. `create_users`).
    pub identifier: String,
    /// The SQL to execute. May contain multiple statements.
    pub sql: String,
}

/// A pluggable source of migrations.
#[async_trait]
pub trait Source: Send + Sync {
    /// The first (lowest) version available, if any.
    fn first(&self) -> Option<u64>;

    /// The largest version strictly less than `version`, if any.
    fn prev(&self, version: u64) -> Option<u64>;

    /// The smallest version strictly greater than `version`, if any.
    fn next(&self, version: u64) -> Option<u64>;

    /// Reads the `up` migration for `version`.
    async fn read_up(&self, version: u64) -> Result<MigrationContent, SourceError>;

    /// Reads the `down` migration for `version`.
    async fn read_down(&self, version: u64) -> Result<MigrationContent, SourceError>;
}

/// A migration filename parsed into its components.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedMigration {
    /// The version (the leading integer).
    pub version: u64,
    /// The identifier between the version and the direction.
    pub identifier: String,
    /// The migration direction.
    pub direction: Direction,
}

/// Parses a migration filename of the form `{version}_{name}.{up|down}.{ext}`.
///
/// Mirrors golang-migrate's `^([0-9]+)_(.*)\.(up|down)\.(.*)$`: the identifier is
/// matched greedily, so the *last* `.up.`/`.down.` marker delimits it.
pub fn parse_filename(name: &str) -> Result<ParsedMigration, SourceError> {
    let parse_err = || SourceError::Parse {
        filename: name.to_string(),
    };

    // Version: the run of leading digits up to the first underscore.
    let underscore = name.find('_').ok_or_else(parse_err)?;
    let ver_str = &name[..underscore];
    let rest = &name[underscore + 1..];
    if ver_str.is_empty() || !ver_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(parse_err());
    }
    let version: u64 = ver_str.parse().map_err(|_| parse_err())?;

    // Direction: the rightmost `.up.` or `.down.` marker (greedy identifier).
    let up_pos = rest.rfind(".up.");
    let down_pos = rest.rfind(".down.");
    let (direction, marker_pos) = match (up_pos, down_pos) {
        (Some(u), Some(d)) if u > d => (Direction::Up, u),
        (Some(_), Some(d)) => (Direction::Down, d),
        (Some(u), None) => (Direction::Up, u),
        (None, Some(d)) => (Direction::Down, d),
        (None, None) => return Err(parse_err()),
    };

    let identifier = rest[..marker_pos].to_string();
    Ok(ParsedMigration {
        version,
        identifier,
        direction,
    })
}

/// Raw `up`/`down` filenames for a single version.
#[derive(Debug, Default)]
struct Entry {
    up: Option<String>,
    down: Option<String>,
}

/// A sorted index of migrations, keyed by version.
///
/// Stores only the raw filenames; bodies are read on demand by the [`Source`].
#[derive(Debug, Default)]
pub struct Migrations {
    /// Sorted, unique versions.
    index: Vec<u64>,
    entries: HashMap<u64, Entry>,
}

impl Migrations {
    /// Creates an empty index.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a parsed migration's raw filename, rejecting duplicates of the
    /// same `(version, direction)`.
    pub fn append(&mut self, parsed: &ParsedMigration, raw: String) -> Result<(), SourceError> {
        let entry = self.entries.entry(parsed.version).or_default();
        let slot = match parsed.direction {
            Direction::Up => &mut entry.up,
            Direction::Down => &mut entry.down,
        };
        if slot.is_some() {
            return Err(SourceError::Duplicate {
                version: parsed.version,
                direction: parsed.direction,
            });
        }
        *slot = Some(raw);

        if let Err(pos) = self.index.binary_search(&parsed.version) {
            self.index.insert(pos, parsed.version);
        }
        Ok(())
    }

    /// The first (lowest) version, if any.
    pub fn first(&self) -> Option<u64> {
        self.index.first().copied()
    }

    /// The smallest version strictly greater than `version`.
    pub fn next(&self, version: u64) -> Option<u64> {
        let pos = self.index.partition_point(|&v| v <= version);
        self.index.get(pos).copied()
    }

    /// The largest version strictly less than `version`.
    pub fn prev(&self, version: u64) -> Option<u64> {
        let pos = self.index.partition_point(|&v| v < version);
        if pos == 0 {
            None
        } else {
            self.index.get(pos - 1).copied()
        }
    }

    /// The raw `up` filename for `version`.
    pub fn up(&self, version: u64) -> Option<&str> {
        self.entries.get(&version).and_then(|e| e.up.as_deref())
    }

    /// The raw `down` filename for `version`.
    pub fn down(&self, version: u64) -> Option<&str> {
        self.entries.get(&version).and_then(|e| e.down.as_deref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_up_and_down() {
        let up = parse_filename("1_create_users.up.sql").unwrap();
        assert_eq!(
            up,
            ParsedMigration {
                version: 1,
                identifier: "create_users".to_string(),
                direction: Direction::Up,
            }
        );

        let down = parse_filename("000023_add_index.down.sql").unwrap();
        assert_eq!(
            down,
            ParsedMigration {
                version: 23,
                identifier: "add_index".to_string(),
                direction: Direction::Down,
            }
        );
    }

    #[test]
    fn identifier_is_greedy() {
        // The rightmost `.up.` delimits the identifier.
        let m = parse_filename("5_weird.down.thing.up.sql").unwrap();
        assert_eq!(m.identifier, "weird.down.thing");
        assert_eq!(m.direction, Direction::Up);
    }

    #[test]
    fn rejects_malformed_names() {
        for bad in [
            "create_users.up.sql", // no version
            "1_create_users.sql",  // no direction
            "1_create_users.up",   // no extension after marker
            "v1_create.up.sql",    // non-numeric version
            "nounderscore.up.sql", // no underscore
        ] {
            assert!(parse_filename(bad).is_err(), "expected {bad:?} to fail");
        }
    }

    #[test]
    fn index_orders_and_navigates() {
        let mut m = Migrations::new();
        for (ver, dir, raw) in [
            (3u64, Direction::Up, "3_c.up.sql"),
            (1, Direction::Up, "1_a.up.sql"),
            (2, Direction::Up, "2_b.up.sql"),
            (2, Direction::Down, "2_b.down.sql"),
        ] {
            let parsed = parse_filename(raw).unwrap();
            assert_eq!(parsed.version, ver);
            assert_eq!(parsed.direction, dir);
            m.append(&parsed, raw.to_string()).unwrap();
        }

        assert_eq!(m.first(), Some(1));
        assert_eq!(m.next(1), Some(2));
        assert_eq!(m.next(2), Some(3));
        assert_eq!(m.next(3), None);
        assert_eq!(m.prev(3), Some(2));
        assert_eq!(m.prev(1), None);
        // `next`/`prev` also work for versions not in the index.
        assert_eq!(m.next(0), Some(1));
        assert_eq!(m.prev(10), Some(3));

        assert_eq!(m.up(2), Some("2_b.up.sql"));
        assert_eq!(m.down(2), Some("2_b.down.sql"));
        assert_eq!(m.down(1), None);
    }

    #[test]
    fn rejects_duplicates() {
        let mut m = Migrations::new();
        let a = parse_filename("1_a.up.sql").unwrap();
        m.append(&a, "1_a.up.sql".to_string()).unwrap();
        let b = parse_filename("1_b.up.sql").unwrap();
        let err = m.append(&b, "1_b.up.sql".to_string()).unwrap_err();
        assert!(matches!(
            err,
            SourceError::Duplicate {
                version: 1,
                direction: Direction::Up
            }
        ));
    }
}
