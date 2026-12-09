//! Creating, migrating and dropping the databases of a local ClickHouse
//! server, as the superuser.

use std::path::PathBuf;

use encore_clickhouse::{Value, quote_ident};
use encore_migrate::{ClickHouseDriver, ClickHouseOptions, MigrateError, Migrator};
use encore_parser::AppProto;

use super::Server;
use super::roles::{self, AppAccess};
use crate::daemon::infra::postgres::setup::{ListedSource, MigrateOp, MigrationFile, Migrations};

/// A database on a server: its Encore name, its physical name there (the
/// same, or a test instance's), and its migrations.
#[derive(Debug, Clone, Copy)]
pub struct Database<'a> {
    pub server: &'a Server,
    pub encore_name: &'a str,
    pub cloud_name: &'a str,
    pub migrations: Option<&'a Migrations>,
}

/// An error creating, migrating or dropping a database.
#[derive(Debug, thiserror::Error)]
pub enum SetupError {
    #[error("could not create ClickHouse database {database:?}: {source}")]
    Create {
        database: String,
        #[source]
        source: encore_clickhouse::Error,
    },
    #[error("could not drop ClickHouse database {database:?}: {source}")]
    Drop {
        database: String,
        #[source]
        source: encore_clickhouse::Error,
    },
    #[error("could not set up roles for ClickHouse database {database:?}: {source}")]
    Roles {
        database: String,
        #[source]
        source: encore_clickhouse::Error,
    },
    #[error("could not read migrations for ClickHouse database {database:?}: {source}")]
    MigrationSource {
        database: String,
        #[source]
        source: encore_migrate::SourceError,
    },
    /// A migration failed: `migration` names its file, when it is known.
    #[error("{}", migration_failed(database, migration.as_deref(), source))]
    Migration {
        database: String,
        migration: Option<String>,
        #[source]
        source: MigrateError,
    },
    #[error("ClickHouse database {database:?} has no migrations")]
    NoMigrations { database: String },
    #[error("query against ClickHouse database {database:?} failed: {source}")]
    Query {
        database: String,
        #[source]
        source: encore_clickhouse::Error,
    },
}

fn migration_failed(database: &str, migration: Option<&str>, source: &MigrateError) -> String {
    match migration {
        Some(file) => {
            format!("migration {file} for ClickHouse database {database:?} failed: {source}")
        }
        None => format!("migrating ClickHouse database {database:?} failed: {source}"),
    }
}

impl SetupError {
    /// Whether it was a migration that failed, rather than the database.
    pub fn is_migration(&self) -> bool {
        matches!(self, SetupError::Migration { .. })
    }
}

/// The migrations of ClickHouse database `db`, as its metadata lists them,
/// with their files resolved on disk. `None` when it declares none.
pub fn migrations_for(meta: &AppProto, db: &str) -> Option<Migrations> {
    let resources = meta.data.resources.as_ref()?;
    let def = resources.clickhouse_databases.get(db)?.def.as_ref()?;
    let index = meta.repo.source_index.as_ref()?;
    let files: Vec<MigrationFile> = def
        .migrations
        .iter()
        .filter_map(|m| {
            Some(MigrationFile {
                number: m.number,
                description: m.description.clone(),
                is_up: m.is_up,
                path: encore_parser::source_index::resolve(index, m.file.as_ref()?)?,
            })
        })
        .collect();
    let first = files.first()?;
    let dir: PathBuf = match &def.migrations_dir {
        Some(dir) => encore_parser::source_index::resolve(index, dir)?,
        None => first.path.parent()?.to_path_buf(),
    };
    Some(Migrations {
        dir,
        files,
        non_sequential: false,
    })
}

/// Whether the physical database `name` exists on `server`.
pub async fn database_exists(
    server: &Server,
    name: &str,
) -> Result<bool, encore_clickhouse::Error> {
    let rows = server
        .client()
        .query(
            super::internal("SELECT 1 FROM system.databases WHERE name = {name:String}")
                .param("name", &Value::String(name.as_bytes().to_vec())),
        )
        .await?
        .collect()
        .await?;
    Ok(!rows.is_empty())
}

/// Creates the database if it doesn't exist, and grants its roles what they
/// hold on it. Doesn't migrate it.
pub async fn ensure_database(db: &Database<'_>) -> Result<(), SetupError> {
    db.server
        .client()
        .exec(super::internal(format!(
            "CREATE DATABASE IF NOT EXISTS {}",
            quote_ident(db.cloud_name)
        )))
        .await
        .map_err(|source| SetupError::Create {
            database: db.cloud_name.to_string(),
            source,
        })?;
    roles::run(
        db.server,
        &roles::database_statements(db.encore_name, db.cloud_name),
    )
    .await
    .map_err(|source| SetupError::Roles {
        database: db.cloud_name.to_string(),
        source,
    })
}

/// Waits until nothing else in the daemon changes the physical database
/// `name` of `server` — drops, creates or migrates it — and keeps it so for
/// as long as the guard lives. ClickHouse has no locks of its own, so a
/// reset, a migration and a session making the database ready take this
/// around what they do, in turn: each reads the database's state once it
/// holds it.
pub async fn lock_database(server: &Server, name: &str) -> tokio::sync::OwnedMutexGuard<()> {
    type Locks = std::sync::Mutex<
        std::collections::HashMap<(String, String), std::sync::Arc<tokio::sync::Mutex<()>>>,
    >;
    static LOCKS: std::sync::OnceLock<Locks> = std::sync::OnceLock::new();
    let lock = LOCKS
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .entry((server.url(), name.to_string()))
        .or_default()
        .clone();
    lock.lock_owned().await
}

/// Creates the database if it doesn't exist, and applies its pending
/// migrations.
pub async fn provision(db: &Database<'_>) -> Result<(), SetupError> {
    ensure_database(db).await?;
    if db.migrations.is_some() {
        let migrator = migrator_for(db)?;
        match migrator.up().await {
            Ok(()) | Err(MigrateError::NoChange) => {}
            Err(source) => return Err(failed(db, &migrator, source).await),
        }
    }
    Ok(())
}

/// Makes the server's roles and users what `access` says (see
/// [`roles::ensure_app_roles`]).
pub async fn grant_services(server: &Server, access: &AppAccess) -> Result<(), SetupError> {
    roles::ensure_app_roles(server, access)
        .await
        .map_err(|source| SetupError::Roles {
            database: "*".to_string(),
            source,
        })
}

/// Drops the physical database `name`, if it exists.
pub async fn drop_database(server: &Server, name: &str) -> Result<(), SetupError> {
    server
        .client()
        .exec(super::internal(format!(
            "DROP DATABASE IF EXISTS {} SYNC",
            quote_ident(name)
        )))
        .await
        .map(|_| ())
        .map_err(|source| SetupError::Drop {
            database: name.to_string(),
            source,
        })
}

/// Drops the database and makes it again, migrated.
pub async fn recreate(db: &Database<'_>) -> Result<(), SetupError> {
    drop_database(db.server, db.cloud_name).await?;
    provision(db).await
}

/// A migrator of the database, migrating as the superuser. What it runs —
/// the migrations, and the version table's upkeep — is Encore's doing, and is
/// left out of the explorer's query history.
fn migrator_for(db: &Database<'_>) -> Result<Migrator, SetupError> {
    let migrations = db.migrations.ok_or_else(|| SetupError::NoMigrations {
        database: db.encore_name.to_string(),
    })?;
    let source = ListedSource::new(migrations).map_err(|source| SetupError::MigrationSource {
        database: db.encore_name.to_string(),
        source,
    })?;
    let mut options = ClickHouseOptions::default();
    options.settings.push((
        "log_comment".to_string(),
        super::INTERNAL_COMMENT.to_string(),
    ));
    let driver = ClickHouseDriver::new(db.server.client(), db.cloud_name, options);
    Ok(Migrator::new(Box::new(source), Box::new(driver)))
}

/// The error of a migration that failed, naming the migration: the one the
/// database is left dirty at.
async fn failed(db: &Database<'_>, migrator: &Migrator, source: MigrateError) -> SetupError {
    let migration = match migrator.version().await {
        Ok((Some(version), true)) => db.migrations.and_then(|m| {
            m.files
                .iter()
                .find(|f| f.number == version && f.is_up)
                .map(|f| {
                    f.path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| version.to_string())
                })
        }),
        _ => None,
    };
    SetupError::Migration {
        database: db.encore_name.to_string(),
        migration,
        source,
    }
}

/// Runs migration operation `op`, returning the schema version it leaves
/// (`None` at the base) and whether it is dirty.
pub async fn run_migration(
    db: &Database<'_>,
    op: MigrateOp,
) -> Result<(Option<u64>, bool), SetupError> {
    ensure_database(db).await?;
    let migrator = migrator_for(db)?;
    let result = match op {
        MigrateOp::Up(None) => migrator.up().await,
        MigrateOp::Up(Some(n)) => migrator.steps(n as i64).await,
        MigrateOp::Down(None) => migrator.down().await,
        MigrateOp::Down(Some(n)) => migrator.steps(-(n as i64)).await,
        MigrateOp::To(v) => migrator.migrate(v).await,
        MigrateOp::Set(v) => migrator.force(v).await,
    };
    match result {
        Ok(()) | Err(MigrateError::NoChange) => {}
        Err(source) => return Err(failed(db, &migrator, source).await),
    }
    schema_version_of(db, &migrator).await
}

/// The schema version the database records (`None` at the base), and
/// whether it is dirty. A database without migrations, or not yet made, has
/// none applied.
pub async fn schema_version(db: &Database<'_>) -> Result<(Option<u64>, bool), SetupError> {
    if db.migrations.is_none()
        || !database_exists(db.server, db.cloud_name)
            .await
            .map_err(|source| SetupError::Query {
                database: db.encore_name.to_string(),
                source,
            })?
    {
        return Ok((None, false));
    }
    let migrator = migrator_for(db)?;
    schema_version_of(db, &migrator).await
}

async fn schema_version_of(
    db: &Database<'_>,
    migrator: &Migrator,
) -> Result<(Option<u64>, bool), SetupError> {
    migrator
        .version()
        .await
        .map_err(|source| SetupError::Migration {
            database: db.encore_name.to_string(),
            migration: None,
            source,
        })
}

/// The up migrations on disk the database hasn't applied, oldest first.
pub async fn pending(db: &Database<'_>) -> Result<Vec<MigrationFile>, SetupError> {
    let Some(migrations) = db.migrations else {
        return Ok(Vec::new());
    };
    let (version, _) = schema_version(db).await?;
    Ok(migrations
        .files
        .iter()
        .filter(|f| f.is_up && version.is_none_or(|v| f.number > v))
        .cloned()
        .collect())
}

/// What a database on a test server is for, as its comment records it: the
/// marks of Postgres's test clusters (see
/// [`TestMark`](crate::daemon::infra::postgres::setup::TestMark)). A test
/// server outlives the runs that use it, and a later run tells from them what
/// it may reuse — a migrated template, a fixture — from what a run that is
/// gone left behind.
pub use crate::daemon::infra::postgres::setup::TestMark;

/// What a [`TestMark`] comment starts with.
const MARK_PREFIX: &str = "encore-test ";

/// Records `mark` on `database`, as its comment.
pub async fn mark_database(
    server: &Server,
    database: &str,
    mark: &TestMark,
) -> Result<(), SetupError> {
    let comment = format!(
        "{MARK_PREFIX}{}",
        serde_json::to_string(mark).expect("a mark is plain data")
    );
    server
        .client()
        .exec(super::internal(format!(
            "ALTER DATABASE {} MODIFY COMMENT '{}'",
            quote_ident(database),
            comment.replace('\\', "\\\\").replace('\'', "\\'")
        )))
        .await
        .map(|_| ())
        .map_err(|source| SetupError::Query {
            database: database.to_string(),
            source,
        })
}

/// The marked databases of `server`, with their marks. One without a mark,
/// or with a comment that is not one, is not Encore's to judge.
pub async fn marked_databases(
    server: &Server,
) -> Result<Vec<(String, TestMark)>, encore_clickhouse::Error> {
    let rows = server
        .client()
        .query(super::internal(format!(
            "SELECT name, comment FROM system.databases WHERE startsWith(comment, '{MARK_PREFIX}')"
        )))
        .await?
        .collect()
        .await?;
    Ok(rows
        .into_iter()
        .filter_map(|row| {
            let [name, comment] = row.as_slice() else {
                return None;
            };
            let comment = comment.display_text();
            let mark = serde_json::from_str(comment.strip_prefix(MARK_PREFIX)?).ok()?;
            Some((name.display_text(), mark))
        })
        .collect())
}

/// Merges each MergeTree table of `database` into one part per partition
/// (`OPTIMIZE TABLE … FINAL`): what a database is cloned from, so that a
/// clone copies fewer parts and has no merges of its own to do.
pub async fn optimize(server: &Server, database: &str) -> Result<(), SetupError> {
    let failed = |source| SetupError::Query {
        database: database.to_string(),
        source,
    };
    let tables = server
        .client()
        .query(
            super::internal(
                "SELECT name FROM system.tables WHERE database = {db:String} \
                 AND engine LIKE '%MergeTree' AND NOT is_temporary",
            )
            .param("db", &Value::String(database.as_bytes().to_vec())),
        )
        .await
        .map_err(failed)?
        .collect()
        .await
        .map_err(failed)?;
    for row in tables {
        let Some(table) = row.first().map(Value::display_text) else {
            continue;
        };
        server
            .client()
            .exec(super::internal(format!(
                "OPTIMIZE TABLE {}.{} FINAL",
                quote_ident(database),
                quote_ident(&table)
            )))
            .await
            .map_err(failed)?;
    }
    Ok(())
}

/// Makes `db` a template to clone instances of its database from: made
/// afresh, migrated, its tables merged ([`optimize`]), and marked `mark`
/// once it is complete, so that what an interrupted build left under its
/// name, without the mark, is not taken for one.
pub async fn create_template(db: &Database<'_>, mark: Option<&TestMark>) -> Result<(), SetupError> {
    drop_database(db.server, db.cloud_name).await?;
    provision(db).await?;
    optimize(db.server, db.cloud_name).await?;
    match mark {
        Some(mark) => mark_database(db.server, db.cloud_name, mark).await,
        None => Ok(()),
    }
}

/// Makes `physical` a copy of `source` — a template, a fixture, another
/// instance — sharing its tables' files until either writes, with
/// `CREATE DATABASE … CLONE AS` (a server that [clones](Server::clones)),
/// and grants the roles of database `encore_name` what they hold on it.
/// The source stays in use. Returns how long the clone took.
pub async fn clone_database(
    server: &Server,
    encore_name: &str,
    source: &str,
    physical: &str,
) -> Result<std::time::Duration, SetupError> {
    let started = std::time::Instant::now();
    server
        .client()
        .exec(super::internal(format!(
            "CREATE DATABASE {} CLONE AS {}",
            quote_ident(physical),
            quote_ident(source)
        )))
        .await
        .map_err(|source| SetupError::Create {
            database: physical.to_string(),
            source,
        })?;
    let took = started.elapsed();
    roles::run(server, &roles::database_statements(encore_name, physical))
        .await
        .map_err(|source| SetupError::Roles {
            database: physical.to_string(),
            source,
        })?;
    Ok(took)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(http_port: u16) -> Server {
        Server {
            http_port,
            tcp_port: 0,
            password: String::new(),
            driver: "fake",
            clones: false,
        }
    }

    /// A reset, a migration and a session's provisioning of one database
    /// take turns; another database, or the same one on another server,
    /// doesn't wait for them.
    #[tokio::test]
    async fn changes_to_a_database_take_turns() {
        let first = lock_database(&server(1), "events").await;
        let waiting = tokio::spawn(async { lock_database(&server(1), "events").await });
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(!waiting.is_finished());
        let _other = lock_database(&server(1), "audit").await;
        let _elsewhere = lock_database(&server(2), "events").await;
        drop(first);
        tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
            .await
            .expect("the second waited past the first")
            .unwrap();
    }
}
