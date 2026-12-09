//! SQL and ClickHouse databases' migrations, as a salsa input.
//!
//! A database's migrations are the files in its migrations directory. Nothing
//! parses them: their names are all the metadata needs. Listing a directory is
//! filesystem access, which queries don't do, so whatever owns the filesystem —
//! the [`ParseSession`](crate::session::ParseSession), or the caller of a
//! one-shot [`build_workspace`](crate::build_workspace), which is hermetic and
//! lists nothing itself — lists the directories [`migration_dirs`] names and
//! sets what it found on the workspace ([`refresh`]). Metadata assembly and
//! validation read the listing from there. A migration added or removed then
//! recomputes what depends on the listing, and parses nothing again.

use std::path::Path;

use crate::db::{Database, Db};
use crate::ir::{Resource, ResourceKind, SqlMigration};
use crate::queries::{Workspace, module_items, resolve_migrations_dir};

/// How a migrations directory lays its migrations out: the `source` a
/// database declares them with, the tool that writes them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, salsa::Update)]
pub enum Layout {
    /// `{version}_{identifier}.{up|down}.{ext}`, as golang-migrate names them.
    Encore,
    /// Drizzle Kit's `{version}_{identifier}.sql`.
    Drizzle,
    /// Drizzle Kit's v1 `{version}_{identifier}/migration.sql`, beside its
    /// `meta/`.
    DrizzleV1,
    /// Prisma Migrate's `{timestamp}_{identifier}/migration.sql`.
    Prisma,
}

impl Layout {
    /// The layout a database's `source` names, when it names one: none is
    /// Encore's own.
    pub fn from_source(source: Option<&str>) -> Option<Layout> {
        Some(match source {
            None => Layout::Encore,
            Some("drizzle") => Layout::Drizzle,
            Some("drizzle/v1") => Layout::DrizzleV1,
            Some("prisma") => Layout::Prisma,
            Some(_) => return None,
        })
    }

    /// Whether a migration may be added below one already applied, as a
    /// timestamped one from another branch is: the database then records
    /// each migration it applied, not only the newest.
    pub fn non_sequential(self) -> bool {
        matches!(self, Layout::DrizzleV1 | Layout::Prisma)
    }
}

/// The sources [`Layout::from_source`] knows, as a database declares them.
pub const SOURCES: &[&str] = &["drizzle", "drizzle/v1", "prisma"];

/// One migrations directory, as it was last listed.
#[derive(Debug, Clone, PartialEq, Eq, Hash, salsa::Update)]
pub struct MigrationDir {
    /// Its absolute path, as [`migration_dirs`] names it.
    pub dir: String,
    /// How its migrations are laid out in it.
    pub layout: Layout,
    /// The migrations in it, sorted as [`list`] sorts them; `None` when it is
    /// not a directory.
    pub migrations: Option<Vec<SqlMigration>>,
}

/// The migrations directory of every SQL or ClickHouse database that declares
/// one, with its layout, sorted and without repeats. Depends on the parse alone, not on the
/// listing.
#[salsa::tracked(returns(ref))]
pub fn migration_dirs(db: &dyn Db, ws: Workspace) -> Vec<(String, Layout)> {
    let mut dirs = std::collections::BTreeSet::new();
    for file in ws.files(db) {
        for &item in module_items(db, ws, *file) {
            if !matches!(
                item.kind(db),
                ResourceKind::SqlDatabase | ResourceKind::ClickHouseDatabase
            ) {
                continue;
            }
            // A ClickHouse database's are in Encore's layout: it names no
            // source.
            let (path, layout) = match item.data(db) {
                Resource::SqlDatabase(sql) => (
                    sql.migrations_path.as_deref(),
                    Layout::from_source(sql.migrations_source.as_deref()),
                ),
                Resource::ClickHouseDatabase(ch) => {
                    (ch.migrations_path.as_deref(), Some(Layout::Encore))
                }
                _ => continue,
            };
            // A directory outside the database's own, or a source not
            // known, is never listed: validation reports it instead.
            let dir = path.and_then(|rel| resolve_migrations_dir(file.path(db), rel));
            if let (Some(dir), Some(layout)) = (dir, layout) {
                dirs.insert((dir, layout));
            }
        }
    }
    dirs.into_iter().collect()
}

/// Lists every directory [`migration_dirs`] names and sets the listing on
/// `ws`, if it differs from the one there. Returns whether it did.
pub fn refresh(db: &mut Database, ws: Workspace) -> bool {
    let listing: Vec<MigrationDir> = migration_dirs(db, ws)
        .iter()
        .map(|(dir, layout)| MigrationDir {
            dir: dir.clone(),
            layout: *layout,
            migrations: list(Path::new(dir), *layout),
        })
        .collect();
    if *ws.migrations(db) == listing {
        return false;
    }
    use salsa::Setter;
    ws.set_migrations(db).to(listing);
    true
}

/// The migrations in `dir`, laid out as `layout` says, lowest version first
/// and a version's up file before its down. Files not named as migrations
/// are left out. `None` when `dir` can't be read as a directory.
pub fn list(dir: &Path, layout: Layout) -> Option<Vec<SqlMigration>> {
    let mut migrations = match layout {
        Layout::Encore => list_encore(dir)?,
        Layout::Drizzle => list_drizzle(dir)?,
        Layout::DrizzleV1 | Layout::Prisma => list_directories(dir)?,
    };
    migrations.sort_by_key(|m| (m.number, !m.is_up));
    Some(migrations)
}

/// Encore's own: `{version}_{identifier}.{up|down}.{ext}` files.
fn list_encore(dir: &Path) -> Option<Vec<SqlMigration>> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut migrations = Vec::new();
    for entry in entries.flatten() {
        if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some((number, description, is_up)) = parse_filename(&name) else {
            continue;
        };
        migrations.push(SqlMigration {
            path: entry.path().to_string_lossy().into_owned(),
            number,
            description,
            is_up,
        });
    }
    Some(migrations)
}

/// Drizzle Kit's: `{version}_{identifier}.sql` files, each applying its
/// migration.
fn list_drizzle(dir: &Path) -> Option<Vec<SqlMigration>> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut migrations = Vec::new();
    for entry in entries.flatten() {
        if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some((number, description)) = name
            .strip_suffix(".sql")
            .filter(|stem| !stem.contains('.'))
            .and_then(numbered)
        else {
            continue;
        };
        migrations.push(SqlMigration {
            path: entry.path().to_string_lossy().into_owned(),
            number,
            description,
            is_up: true,
        });
    }
    Some(migrations)
}

/// Prisma Migrate's and Drizzle Kit v1's: a `{version}_{identifier}`
/// directory per migration, holding the `migration.sql` applying it. Other
/// directories, such as Drizzle's `meta`, are left out.
fn list_directories(dir: &Path) -> Option<Vec<SqlMigration>> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut migrations = Vec::new();
    for entry in entries.flatten() {
        if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let file = entry.path().join("migration.sql");
        let Some((number, description)) = numbered(&name) else {
            continue;
        };
        if !file.is_file() {
            continue;
        }
        migrations.push(SqlMigration {
            path: file.to_string_lossy().into_owned(),
            number,
            description,
            is_up: true,
        });
    }
    Some(migrations)
}

/// `{version}_{identifier}` split into its version and identifier.
fn numbered(name: &str) -> Option<(u64, String)> {
    let (version, identifier) = name.split_once('_')?;
    if version.is_empty() || !version.bytes().all(|b| b.is_ascii_digit()) || identifier.is_empty() {
        return None;
    }
    Some((version.parse().ok()?, identifier.to_string()))
}

/// Parses a `{version}_{identifier}.{up|down}.{ext}` migration filename into its
/// `(version, identifier, is_up)`. Mirrors golang-migrate's grammar (the rightmost
/// `.up.`/`.down.` marker delimits the identifier); non-matching names yield `None`.
fn parse_filename(name: &str) -> Option<(u64, String, bool)> {
    let underscore = name.find('_')?;
    let ver_str = &name[..underscore];
    if ver_str.is_empty() || !ver_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let version: u64 = ver_str.parse().ok()?;

    let rest = &name[underscore + 1..];
    let up = rest.rfind(".up.");
    let down = rest.rfind(".down.");
    let (is_up, marker) = match (up, down) {
        (Some(u), Some(d)) if u > d => (true, u),
        (Some(_), Some(d)) => (false, d),
        (Some(u), None) => (true, u),
        (None, Some(d)) => (false, d),
        (None, None) => return None,
    };
    Some((version, rest[..marker].to_string(), is_up))
}
