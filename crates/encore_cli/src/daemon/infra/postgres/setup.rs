//! Creating and migrating local databases in the Postgres cluster.
//!
//! When a [`SqlDatabaseExec`](crate::daemon::run::resources::SqlDatabaseExec)
//! activates, it connects to the cluster as the superuser, creates the physical
//! database if it does not already exist, and applies any pending migrations
//! (via the [`encore_migrate`] crate).
//!
//! Database creation and migration go through the [`DatabaseProvisioner`] seam so
//! the orchestrator's database units can be exercised in tests without a real
//! Postgres server (and without polluting a developer's local cluster).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use async_trait::async_trait;
use encore_migrate::{
    Direction, MigrateError, MigrationContent, Migrator, PostgresDriver, PostgresOptions, Source,
    SourceError,
};
use encore_parser::AppProto;
use tokio_postgres::error::SqlState;
use tokio_postgres::{Client, Config, SimpleQueryMessage};

use super::roles::{self, AppAccess, DatabaseRoles, Desired};

/// Everything needed to create and migrate one database in the cluster.
pub struct DatabaseSetup<'a> {
    /// The cluster host: `host`, `host:port`, or a unix socket directory.
    pub host: &'a str,
    /// The superuser to connect, create, and migrate the database as.
    pub superuser_username: &'a str,
    pub superuser_password: &'a str,
    /// The maintenance database to connect to when issuing `CREATE DATABASE`.
    pub root_database: &'a str,
    /// Whether the cluster is reached over TLS ([`ConnConfig::tls`](super::ConnConfig::tls)).
    pub tls: bool,
    /// The physical (cloud) name of the database to create.
    pub cloud_name: &'a str,
    /// The database's migrations, if any. When set, its pending migrations
    /// are applied after the database exists.
    pub migrations: Option<&'a Migrations>,
    /// The database's roles, in a cluster Encore keeps roles in (see
    /// [`roles`](super::roles)): the database is made theirs as it is made
    /// and migrated. `None` leaves roles alone, and the database the
    /// superuser's.
    pub roles: Option<DatabaseRoles>,
}

/// A database's migrations, as the app's metadata lists them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Migrations {
    /// The directory they are in.
    pub dir: PathBuf,
    /// Their files, lowest version first and a version's up file before its
    /// down.
    pub files: Vec<MigrationFile>,
    /// Whether one may be added below one already applied, as Prisma's
    /// timestamped ones are: the database then records each migration it
    /// applied, as Encore v1 did, rather than the newest.
    pub non_sequential: bool,
}

impl Migrations {
    /// The migrations in `dir`, named as Encore's own are.
    #[cfg(test)]
    pub(crate) fn in_dir(dir: &Path) -> Migrations {
        let files = encore_parser::migrations::list(dir, encore_parser::migrations::Layout::Encore)
            .unwrap_or_default()
            .into_iter()
            .map(|m| MigrationFile {
                number: m.number,
                description: m.description,
                is_up: m.is_up,
                path: m.path.into(),
            })
            .collect();
        Migrations {
            dir: dir.to_path_buf(),
            files,
            non_sequential: false,
        }
    }
}

/// One file of a database's migrations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationFile {
    pub number: u64,
    pub description: String,
    /// Whether it applies its migration, rather than reverting it.
    pub is_up: bool,
    pub path: PathBuf,
}

/// An error creating or migrating a database.
#[derive(Debug, thiserror::Error)]
pub enum SetupError {
    /// The cluster host could not be parsed into a connectable address.
    #[error("invalid cluster host {0:?}")]
    InvalidHost(String),
    /// Connecting to the cluster failed.
    #[error("could not connect to the database cluster: {0}")]
    Connect(#[source] tokio_postgres::Error),
    /// Closing a database to connections, to clone from, failed.
    #[error("could not freeze database {database:?}: {source}")]
    FreezeDatabase {
        database: String,
        #[source]
        source: tokio_postgres::Error,
    },
    /// Creating the physical database failed.
    #[error("could not create database {database:?}: {source}")]
    CreateDatabase {
        database: String,
        #[source]
        source: tokio_postgres::Error,
    },
    /// Dropping the physical database failed.
    #[error("could not drop database {database:?}: {source}")]
    DropDatabase {
        database: String,
        #[source]
        source: tokio_postgres::Error,
    },
    /// The migration files could not be read.
    #[error("could not read migrations for {database:?}: {source}")]
    MigrationSource {
        database: String,
        #[source]
        source: encore_migrate::SourceError,
    },
    /// Connecting to the database to migrate it failed.
    #[error("could not connect to {database:?} to run migrations: {source}")]
    MigrationConnect {
        database: String,
        #[source]
        source: encore_migrate::DatabaseError,
    },
    /// Applying the migrations failed.
    #[error(
        "database {database:?} requires component {component} for CREATE EXTENSION {extension}: {error}"
    )]
    Extension {
        database: String,
        component: String,
        extension: String,
        error: String,
    },
    #[error("migrating database {database:?} failed: {source}")]
    Migration {
        database: String,
        #[source]
        source: MigrateError,
    },
    /// The database declares no migrations, so it cannot be migrated or report a
    /// schema version.
    #[error("database {database:?} has no migrations")]
    NoMigrations { database: String },
    /// The migration operation needs migrations applied in order, which a
    /// database whose migrations may be added out of order does not have.
    #[error(
        "database {database:?} tracks migrations individually because they can be added out \
         of order (such as Prisma or Drizzle v1 migrations); only applying pending migrations \
         is supported—revert migrations using the tool that created them"
    )]
    NonSequential { database: String },
    /// Making the database's roles, or granting them what they hold, failed.
    #[error("could not set up roles for database {database:?}: {source}")]
    Roles {
        database: String,
        #[source]
        source: tokio_postgres::Error,
    },
    /// Running an ad-hoc query against the database failed.
    #[error("query against {database:?} failed: {source}")]
    Query {
        database: String,
        #[source]
        source: tokio_postgres::Error,
    },
}

/// A migration operation requested via `encore postgres migrate`.
#[derive(Debug, Clone, Copy)]
pub enum MigrateOp {
    /// Apply all pending up migrations, or `Some(n)` of them.
    Up(Option<u64>),
    /// Revert all applied migrations, or `Some(n)` of them.
    Down(Option<u64>),
    /// Migrate up or down so the recorded version becomes `n`.
    To(u64),
    /// Force the recorded version to `n` without running any migration SQL.
    Set(i64),
}

/// Creates and migrates databases. A seam so the orchestrator's database units
/// can be exercised in tests without a real Postgres server.
#[async_trait]
pub trait DatabaseProvisioner: Send + Sync {
    /// Ensure `setup`'s database exists (creating it if necessary) and migrated.
    async fn provision(&self, setup: &DatabaseSetup<'_>) -> Result<(), SetupError>;

    /// Ensure the cluster `setup` connects to has a role for each of the
    /// app's services, granted what `access` says it uses, and the role of a
    /// process hosting them all (see [`ensure_app_roles`]).
    async fn grant_services(
        &self,
        setup: &DatabaseSetup<'_>,
        access: &AppAccess,
    ) -> Result<(), SetupError>;
}

/// The production provisioner: talks to the cluster over `tokio-postgres`.
#[derive(Debug, Default)]
pub struct PostgresProvisioner;

#[async_trait]
impl DatabaseProvisioner for PostgresProvisioner {
    async fn provision(&self, setup: &DatabaseSetup<'_>) -> Result<(), SetupError> {
        ensure_database(setup).await?;
        migrate(setup).await
    }

    async fn grant_services(
        &self,
        setup: &DatabaseSetup<'_>,
        access: &AppAccess,
    ) -> Result<(), SetupError> {
        ensure_app_roles(setup, access).await
    }
}

/// Makes the roles of every database `access` names, a login role for each
/// of the app's services, a member of the database roles of the levels it
/// uses each database at (and no longer of ones it doesn't), and the login
/// role of a process hosting every service, a member of each service's role.
/// `setup.cloud_name` is not used.
pub async fn ensure_app_roles(
    setup: &DatabaseSetup<'_>,
    access: &AppAccess,
) -> Result<(), SetupError> {
    let mut client = connect(setup, setup.root_database).await?;
    Desired::for_app(access, setup.superuser_password)
        .apply(&mut client)
        .await
        .map_err(|source| SetupError::Roles {
            database: setup.root_database.to_string(),
            source,
        })
}

/// Reports whether the physical database `cloud_name` already exists in the
/// cluster, connecting to the maintenance database to check. Used by read-only
/// commands (e.g. `encore postgres version`) that must not create the database.
pub async fn database_exists(setup: &DatabaseSetup<'_>) -> Result<bool, SetupError> {
    let client = connect(setup, setup.root_database).await?;
    let exists = client
        .query_opt(
            "SELECT 1 FROM pg_database WHERE datname = $1",
            &[&setup.cloud_name],
        )
        .await
        .map_err(|source| SetupError::CreateDatabase {
            database: setup.cloud_name.to_string(),
            source,
        })?
        .is_some();
    Ok(exists)
}

/// Connects to the maintenance database and creates `cloud_name` if it does not
/// already exist. Idempotent: an existing database is left untouched, and one
/// made by another as this one makes it is as good as made.
///
/// With [`roles`](DatabaseSetup::roles), the database's roles are made first,
/// and the database, new or not, is made its admin's.
pub async fn ensure_database(setup: &DatabaseSetup<'_>) -> Result<(), SetupError> {
    let exists = database_exists(setup).await?;
    let mut client = connect(setup, setup.root_database).await?;
    let roles_failed = |source| SetupError::Roles {
        database: setup.cloud_name.to_string(),
        source,
    };
    if let Some(roles) = &setup.roles {
        Desired::for_database(roles)
            .apply(&mut client)
            .await
            .map_err(roles_failed)?;
    }

    if !exists {
        // `CREATE DATABASE` cannot run inside a transaction, so use the simple
        // query protocol (`batch_execute`), which does not wrap a lone statement
        // in one. The name is an identifier and cannot be a bind parameter, so
        // quote it.
        let created = client
            .batch_execute(&format!(
                "CREATE DATABASE {}",
                quote_ident(setup.cloud_name)
            ))
            .await;
        match created {
            Err(source) if source.code() != Some(&SqlState::DUPLICATE_DATABASE) => {
                return Err(SetupError::CreateDatabase {
                    database: setup.cloud_name.to_string(),
                    source,
                });
            }
            _ => {}
        }
    }
    if let Some(roles) = &setup.roles {
        client
            .batch_execute(&roles::database_statements(setup.cloud_name, roles))
            .await
            .map_err(roles_failed)?;
    }
    Ok(())
}

/// Hands what the superuser made in `setup`'s database to its admin, and
/// grants its roles what they hold in it (see [`roles::adopt_and_grant`]). A
/// no-op without [`roles`](DatabaseSetup::roles).
async fn grant_database(setup: &DatabaseSetup<'_>) -> Result<(), SetupError> {
    let Some(roles) = &setup.roles else {
        return Ok(());
    };
    let mut client = connect(setup, setup.cloud_name).await?;
    roles::adopt_and_grant(&mut client, roles)
        .await
        .map_err(|source| SetupError::Roles {
            database: setup.cloud_name.to_string(),
            source,
        })
}

/// Ensures the template database described by `setup` (its `cloud_name` being the
/// template name) exists and is fully migrated. Run once per (test run, logical
/// database); per-instance databases are then cloned from it cheaply via
/// [`clone_database_from_template`]. Used by `encore test` test mode.
pub async fn create_template_database(setup: &DatabaseSetup<'_>) -> Result<(), SetupError> {
    ensure_database(setup).await?;
    migrate(setup).await?;
    let client = connect(setup, setup.root_database).await?;
    freeze_in_page_store(&client, setup.cloud_name)
        .await
        .map_err(|source| SetupError::FreezeDatabase {
            database: setup.cloud_name.to_string(),
            source,
        })
}

/// Freezes the page store's top layer once `database`'s buffers are written
/// out (`pg_pagestore_freeze`), on a server whose cluster keeps its relations
/// in Encore's copy-on-write page store. Clones of the database then share its
/// files instead of copying what it wrote since the last freeze, and take no
/// room in the page store's tables until they are written to themselves.
///
/// A no-op on any other server: stock Postgres has no such function, and a
/// page store build without a page store cluster reports it unsupported.
async fn freeze_in_page_store(
    client: &Client,
    database: &str,
) -> Result<(), tokio_postgres::Error> {
    match client
        .execute("SELECT pg_pagestore_freeze($1)", &[&database])
        .await
    {
        Ok(_) => Ok(()),
        Err(err)
            if err.code() == Some(&SqlState::UNDEFINED_FUNCTION)
                || err.code() == Some(&SqlState::FEATURE_NOT_SUPPORTED) =>
        {
            Ok(())
        }
        Err(err) => Err(err),
    }
}

/// Creates `database` as a clone of the `template` database, sharing
/// its files where the server can.
///
/// A server with Encore's page store clones with `STRATEGY = SNAPSHOT`: the
/// clone reads the template's frozen files and stores its own writes.
/// Other servers reject that strategy and get the clone by
/// copying the template's files (`STRATEGY = FILE_COPY`), as a clone where it
/// can (`file_copy_method`, Postgres 18). On a filesystem with reflinks that
/// shares the template's blocks too; on one without it is an in-kernel copy. A
/// server older than 18 has no `file_copy_method`, and copies the files itself.
///
/// This requires no open connections to the template, so callers must finish
/// migrating/closing it first. Used to give each test instance its own copy of
/// a migrated database.
pub async fn clone_database_from_template(
    client: &Client,
    database: &str,
    template: &str,
    roles: Option<&DatabaseRoles>,
    mark: Option<&TestMark>,
) -> Result<(), SetupError> {
    let create_error = |source| SetupError::CreateDatabase {
        database: database.to_string(),
        source,
    };
    // A clone is its admin's, as its template is: what is inside it is
    // copied, but not who owns it, nor what its roles hold on it.
    let owner = roles
        .map(|roles| format!(" OWNER {}", quote_ident(&roles.admin)))
        .unwrap_or_default();
    let snapshot = client
        .batch_execute(&format!(
            "CREATE DATABASE {} TEMPLATE {} STRATEGY = SNAPSHOT{owner}",
            quote_ident(database),
            quote_ident(template),
        ))
        .await;
    match snapshot {
        Ok(()) => {}
        // An unknown strategy, or a cluster without the page store.
        Err(err)
            if err.code() == Some(&SqlState::INVALID_PARAMETER_VALUE)
                || err.code() == Some(&SqlState::FEATURE_NOT_SUPPORTED) =>
        {
            tracing::debug!(error = %err, "cannot clone by snapshot; cloning by file copy");
            // Best effort: the setting does not exist before Postgres 18.
            if let Err(err) = client.batch_execute("SET file_copy_method = clone").await {
                tracing::debug!(error = %err, "cannot set file_copy_method; cloning by copy");
            }
            client
                .batch_execute(&format!(
                    "CREATE DATABASE {} TEMPLATE {} STRATEGY = FILE_COPY{owner}",
                    quote_ident(database),
                    quote_ident(template),
                ))
                .await
                .map_err(create_error)?;
        }
        Err(err) => return Err(create_error(err)),
    }
    if let Some(roles) = roles {
        client
            .batch_execute(&roles::database_statements(database, roles))
            .await
            .map_err(|source| SetupError::Roles {
                database: database.to_string(),
                source,
            })?;
    }
    match mark {
        Some(mark) => client
            .batch_execute(&mark_statement(database, mark))
            .await
            .map_err(|source| SetupError::Query {
                database: database.to_string(),
                source,
            }),
        None => Ok(()),
    }
}

/// What a database in a test cluster is for, recorded as its comment. A test
/// cluster outlives the runs that use it, and the daemon that started it: the
/// marks are how a later run tells what it can reuse from what was left behind.
/// A database without one is not Encore's to judge, and is left alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TestMark {
    /// The migrated template of the database `database`, complete: built from
    /// the migration files that hash to `migrations`.
    Template {
        database: String,
        migrations: String,
    },
    /// A database of the test run `owner`: gone with the run.
    Run { owner: String },
    /// What the fixture `name` saved for the database `database`, for the app
    /// source `fingerprint` and the migrations `migrations`.
    Fixture {
        fingerprint: String,
        name: String,
        database: String,
        migrations: String,
    },
}

/// What a [`TestMark`] comment starts with.
const MARK_PREFIX: &str = "encore-test ";

/// The statement recording `mark` on `database`.
fn mark_statement(database: &str, mark: &TestMark) -> String {
    let comment = format!(
        "{MARK_PREFIX}{}",
        serde_json::to_string(mark).expect("a mark is plain data")
    );
    format!(
        "COMMENT ON DATABASE {} IS '{}'",
        quote_ident(database),
        comment.replace('\'', "''")
    )
}

/// Records what the databases `marks` names are for, all or none of them.
/// `setup.cloud_name` is not used.
pub async fn mark_databases(
    setup: &DatabaseSetup<'_>,
    marks: &[(&str, TestMark)],
) -> Result<(), SetupError> {
    let client = connect(setup, setup.root_database).await?;
    let mut statements = String::from("BEGIN;");
    for (database, mark) in marks {
        statements.push_str(&mark_statement(database, mark));
        statements.push(';');
    }
    statements.push_str("COMMIT;");
    client
        .batch_execute(&statements)
        .await
        .map_err(|source| SetupError::Query {
            database: setup.root_database.to_string(),
            source,
        })
}

/// The cluster's databases that carry a [`TestMark`], with it.
/// `setup.cloud_name` is not used.
pub async fn marked_databases(
    setup: &DatabaseSetup<'_>,
) -> Result<Vec<(String, TestMark)>, SetupError> {
    let client = connect(setup, setup.root_database).await?;
    let rows = client
        .query(
            "SELECT datname, shobj_description(oid, 'pg_database') FROM pg_database \
             WHERE NOT datistemplate ORDER BY datname",
            &[],
        )
        .await
        .map_err(|source| SetupError::Query {
            database: setup.root_database.to_string(),
            source,
        })?;
    Ok(rows
        .iter()
        .filter_map(|row| {
            let name: String = row.get(0);
            let comment: Option<String> = row.get(1);
            let mark = serde_json::from_str(comment?.strip_prefix(MARK_PREFIX)?).ok()?;
            Some((name, mark))
        })
        .collect())
}

/// What a test database made by this daemon is, besides its migrations: a
/// template or fixture made by a daemon of another layout (one from before
/// databases had roles, say) is not reused, but made again.
const TEST_DATABASE_LAYOUT: &[u8] = b"encore test database: roles 1\0";

/// A hash of the migration files in `dir`: their names and contents, in name
/// order. Two directories hash alike exactly when a database migrated from one
/// is what it would be from the other. `None` — a database without migrations
/// — hashes like an empty directory.
pub fn migrations_hash(dir: Option<&Path>) -> std::io::Result<String> {
    // Those below it too: Prisma's are a directory each.
    fn collect(dir: &Path, files: &mut Vec<PathBuf>) -> std::io::Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_file() {
                files.push(entry.path());
            } else if kind.is_dir() {
                collect(&entry.path(), files)?;
            }
        }
        Ok(())
    }
    let mut files = Vec::new();
    if let Some(dir) = dir {
        collect(dir, &mut files)?;
    }
    files.sort();
    let mut hasher = Sha256::new();
    hasher.update(TEST_DATABASE_LAYOUT);
    for file in files {
        let name = file
            .strip_prefix(dir.unwrap_or(Path::new("")))
            .unwrap_or(&file)
            .to_string_lossy();
        let contents = std::fs::read(&file)?;
        // Length-prefixed, so no two sets of files run together alike.
        hasher.update((name.len() as u64).to_le_bytes());
        hasher.update(name.as_bytes());
        hasher.update((contents.len() as u64).to_le_bytes());
        hasher.update(&contents);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// Closes `setup.cloud_name` to connections — refusing new ones, then ending
/// the open ones — so it can be cloned from as a template, which Postgres only
/// allows of a database nobody is connected to, and freezes it in the page
/// store where there is one (see [`freeze_in_page_store`]). Used to save a test
/// fixture: the database its setup ran against becomes what tests fork from.
pub async fn freeze_database(setup: &DatabaseSetup<'_>) -> Result<(), SetupError> {
    let client = connect(setup, setup.root_database).await?;
    let freeze = async {
        client
            .batch_execute(&format!(
                "ALTER DATABASE {} ALLOW_CONNECTIONS false",
                quote_ident(setup.cloud_name),
            ))
            .await?;
        client
            .execute(
                "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
                 WHERE datname = $1 AND pid <> pg_backend_pid()",
                &[&setup.cloud_name],
            )
            .await?;
        freeze_in_page_store(&client, setup.cloud_name).await
    };
    freeze.await.map_err(|source| SetupError::FreezeDatabase {
        database: setup.cloud_name.to_string(),
        source,
    })
}

/// Drops `setup.cloud_name`, forcibly terminating any open sessions to it
/// (`WITH (FORCE)`, Postgres 13+). `IF EXISTS` makes it idempotent. Used to tear
/// down a test instance's cloned database when the instance is released.
pub async fn drop_database_force(setup: &DatabaseSetup<'_>) -> Result<(), SetupError> {
    let client = connect(setup, setup.root_database).await?;
    drop_database_on(&client, setup.cloud_name).await
}

/// Drops a database on an already connected maintenance session.
pub(crate) async fn drop_database_on(client: &Client, database: &str) -> Result<(), SetupError> {
    client
        .batch_execute(&format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            quote_ident(database),
        ))
        .await
        .map_err(|source| SetupError::DropDatabase {
            database: database.to_string(),
            source,
        })
}

/// Drops the database described by `setup` and creates it again from its
/// migrations, so it comes back empty at the latest schema version. Backs
/// `encore postgres reset`.
///
/// The drop is forced, so a running app's open connections are terminated
/// rather than making the reset fail.
pub async fn recreate_database(setup: &DatabaseSetup<'_>) -> Result<(), SetupError> {
    drop_database_force(setup).await?;
    ensure_database(setup).await?;
    migrate(setup).await
}

/// Builds a [`Migrator`] for the database described by `setup`, reading the
/// migrations its metadata lists from disk and connecting to it as the
/// superuser. Errors with [`SetupError::NoMigrations`] if the database
/// declares no migrations, and [`SetupError::NonSequential`] if they may be
/// added out of order, which a migrator does not track.
async fn migrator_for(setup: &DatabaseSetup<'_>) -> Result<Migrator, SetupError> {
    let migrations = setup.migrations.ok_or_else(|| SetupError::NoMigrations {
        database: setup.cloud_name.to_string(),
    })?;
    if migrations.non_sequential {
        return Err(SetupError::NonSequential {
            database: setup.cloud_name.to_string(),
        });
    }
    let source = ListedSource::new(migrations).map_err(|source| SetupError::MigrationSource {
        database: setup.cloud_name.to_string(),
        source,
    })?;
    // Migrations run against the database itself, as the superuser.
    let db = PostgresDriver::connect_tls(
        build_config(setup, setup.cloud_name)?,
        super::cluster_tls(),
        PostgresOptions::default(),
    )
    .await
    .map_err(|source| SetupError::MigrationConnect {
        database: setup.cloud_name.to_string(),
        source,
    })?;
    Ok(Migrator::new(Box::new(source), Box::new(db)))
}

/// The migrations a [`Migrations`] lists, read from disk as they are applied:
/// as listed, rather than as a directory scan would find them, so every
/// layout the parser knows reads alike. A version with only a down file has
/// no up migration, so migrating up to it fails, as golang-migrate's does,
/// rather than recording it applied with nothing run.
pub(crate) struct ListedSource {
    /// Each version's up and down file.
    versions: BTreeMap<u64, ListedVersion>,
}

#[derive(Default)]
struct ListedVersion {
    up: Option<MigrationFile>,
    down: Option<MigrationFile>,
}

impl ListedSource {
    /// Errors with [`SourceError::Duplicate`] when two files apply, or two
    /// revert, the same version.
    pub(crate) fn new(migrations: &Migrations) -> Result<ListedSource, SourceError> {
        let mut versions = BTreeMap::<u64, ListedVersion>::new();
        for file in &migrations.files {
            let version = versions.entry(file.number).or_default();
            let (slot, direction) = match file.is_up {
                true => (&mut version.up, Direction::Up),
                false => (&mut version.down, Direction::Down),
            };
            if slot.is_some() {
                return Err(SourceError::Duplicate {
                    version: file.number,
                    direction,
                });
            }
            *slot = Some(file.clone());
        }
        Ok(ListedSource { versions })
    }

    async fn read(
        &self,
        version: u64,
        direction: Direction,
    ) -> Result<MigrationContent, SourceError> {
        let file = self
            .versions
            .get(&version)
            .and_then(|v| match direction {
                Direction::Up => v.up.as_ref(),
                Direction::Down => v.down.as_ref(),
            })
            .ok_or(SourceError::NotFound { version, direction })?;
        Ok(MigrationContent {
            identifier: file.description.clone(),
            sql: tokio::fs::read_to_string(&file.path).await?,
        })
    }
}

#[async_trait]
impl Source for ListedSource {
    fn first(&self) -> Option<u64> {
        self.versions.keys().next().copied()
    }

    fn prev(&self, version: u64) -> Option<u64> {
        self.versions.range(..version).next_back().map(|(v, _)| *v)
    }

    fn next(&self, version: u64) -> Option<u64> {
        use std::ops::Bound;
        self.versions
            .range((Bound::Excluded(version), Bound::Unbounded))
            .next()
            .map(|(v, _)| *v)
    }

    async fn read_up(&self, version: u64) -> Result<MigrationContent, SourceError> {
        self.read(version, Direction::Up).await
    }

    async fn read_down(&self, version: u64) -> Result<MigrationContent, SourceError> {
        self.read(version, Direction::Down).await
    }
}

/// The versions a database whose migrations may be added out of order
/// recorded applying, each with whether it is dirty: one row each, as Encore
/// v1 kept them. Empty before the first.
async fn applied_versions(
    client: &tokio_postgres::Client,
) -> Result<BTreeMap<u64, bool>, tokio_postgres::Error> {
    let rows = match client
        .query("SELECT version, dirty FROM schema_migrations", &[])
        .await
    {
        Ok(rows) => rows,
        Err(err) if err.code() == Some(&SqlState::UNDEFINED_TABLE) => return Ok(Default::default()),
        Err(err) => return Err(err),
    };
    Ok(rows
        .iter()
        // A sequential migrator's "none applied" row.
        .filter_map(|row| Some((u64::try_from(row.get::<_, i64>(0)).ok()?, row.get(1))))
        .collect())
}

/// Applies each migration of `migrations` the database has not recorded,
/// lowest version first: its SQL and the row recording it run as one
/// statement batch, so one that fails is neither applied nor recorded.
async fn migrate_non_sequential(
    setup: &DatabaseSetup<'_>,
    migrations: &Migrations,
) -> Result<(), SetupError> {
    let query_err = |source| SetupError::Query {
        database: setup.cloud_name.to_string(),
        source,
    };
    let client = connect(setup, setup.cloud_name).await?;
    // One migration run at a time, as golang-migrate's lock.
    client
        .batch_execute(
            "SELECT pg_advisory_lock(hashtext('encore schema_migrations'));\n\
             CREATE TABLE IF NOT EXISTS schema_migrations (\
                 version bigint NOT NULL PRIMARY KEY, dirty boolean NOT NULL DEFAULT false)",
        )
        .await
        .map_err(query_err)?;
    let applied = applied_versions(&client).await.map_err(query_err)?;
    for file in migrations.files.iter().filter(|f| f.is_up) {
        if applied.get(&file.number) == Some(&false) {
            continue;
        }
        let sql = tokio::fs::read_to_string(&file.path)
            .await
            .map_err(|source| SetupError::MigrationSource {
                database: setup.cloud_name.to_string(),
                source: source.into(),
            })?;
        let version = file.number;
        client
            .batch_execute(&format!(
                "{sql}\n;\nINSERT INTO schema_migrations (version, dirty) VALUES ({version}, false) \
                 ON CONFLICT (version) DO UPDATE SET dirty = false"
            ))
            .await
            .map_err(|source| SetupError::Migration {
                database: setup.cloud_name.to_string(),
                source: MigrateError::Database(encore_migrate::DatabaseError::Query(source)),
            })?;
    }
    Ok(())
}

/// The migrations of `migrations` the database `setup` describes has not
/// applied, by version, for one whose migrations may be added out of order.
pub async fn pending_non_sequential(
    setup: &DatabaseSetup<'_>,
    migrations: &Migrations,
) -> Result<Vec<u64>, SetupError> {
    let client = connect(setup, setup.cloud_name).await?;
    let applied = applied_versions(&client)
        .await
        .map_err(|source| SetupError::Query {
            database: setup.cloud_name.to_string(),
            source,
        })?;
    Ok(migrations
        .files
        .iter()
        .filter(|f| f.is_up && applied.get(&f.number) != Some(&false))
        .map(|f| f.number)
        .collect())
}

/// Applies the database's pending migrations from its on-disk migrations
/// directory. A no-op when the database has no migrations directory or nothing
/// is pending.
///
/// Migrations run as the superuser, as they always have: one may create an
/// extension only a superuser can. With [`roles`](DatabaseSetup::roles), what
/// they made is then the admin's, and granted to the database's roles.
async fn migrate(setup: &DatabaseSetup<'_>) -> Result<(), SetupError> {
    install_extensions(setup).await?;
    // A database without migrations is left empty.
    if let Some(migrations) = setup.migrations.filter(|m| m.non_sequential) {
        migrate_non_sequential(setup, migrations).await?;
    } else if setup.migrations.is_some() {
        let migrator = migrator_for(setup).await?;
        match migrator.up().await {
            // `NoChange` means the database is already up to date.
            Ok(()) | Err(MigrateError::NoChange) => {}
            Err(source) => {
                return Err(SetupError::Migration {
                    database: setup.cloud_name.to_string(),
                    source,
                });
            }
        }
    }
    grant_database(setup).await
}

/// Installs the optional extensions the database's migrations create
/// (`postgres/<extension>` components) before they run, when the cluster is
/// one the native driver runs: a Docker or external cluster has what it has.
/// Waits for them, so that a migration finds its extension; fails, saying
/// what to install, when one can't be installed.
async fn install_extensions(setup: &DatabaseSetup<'_>) -> Result<(), SetupError> {
    let Some(migrations) = setup.migrations else {
        return Ok(());
    };
    if !super::native::runs_host(setup.host) {
        return Ok(());
    }
    let manifest = encore_lib::components::Manifest::current();
    let mut wanted: Vec<(String, String)> = Vec::new();
    for file in migrations.files.iter().filter(|f| f.is_up) {
        let Ok(sql) = tokio::fs::read_to_string(&file.path).await else {
            continue;
        };
        for extension in crate::daemon::components::created_extensions(&sql) {
            if let Some(entry) = manifest.providing(&extension) {
                let name = entry.name.to_string();
                if !wanted.iter().any(|(n, _)| *n == name) {
                    wanted.push((name, extension));
                }
            }
        }
    }
    let installer = crate::components::Installer::global();
    for (component, extension) in wanted {
        installer
            .need(&component, encore_lib::components::Platform::host())
            .await
            .map_err(|err| SetupError::Extension {
                database: setup.cloud_name.to_string(),
                component,
                extension,
                error: err.to_string(),
            })?;
    }
    Ok(())
}

/// The version the database records, with the newest its migration files
/// have, when the database is ahead of them: migrated by code that has
/// migrations this checkout doesn't. `None` when it isn't, or the database
/// declares no migrations.
pub async fn ahead_of_migrations(
    setup: &DatabaseSetup<'_>,
) -> Result<Option<(u64, Option<u64>)>, SetupError> {
    // Out of order, no version is newest.
    if setup.migrations.is_none_or(|m| m.non_sequential) {
        return Ok(None);
    }
    let migrator = migrator_for(setup).await?;
    let (recorded, _) = migrator
        .version()
        .await
        .map_err(|source| SetupError::Migration {
            database: setup.cloud_name.to_string(),
            source,
        })?;
    let latest = migrator.latest();
    Ok(match recorded {
        Some(recorded) if latest.is_none_or(|latest| recorded > latest) => Some((recorded, latest)),
        _ => None,
    })
}

/// Runs migration operation `op` against the database described by `setup`,
/// returning the resulting schema version (`None` at the base) and dirty flag.
/// Backs `encore postgres migrate`.
pub async fn run_migration(
    setup: &DatabaseSetup<'_>,
    op: MigrateOp,
) -> Result<(Option<u64>, bool), SetupError> {
    if matches!(op, MigrateOp::Up(_)) {
        install_extensions(setup).await?;
    }
    if let Some(migrations) = setup.migrations.filter(|m| m.non_sequential) {
        if !matches!(op, MigrateOp::Up(None)) {
            return Err(SetupError::NonSequential {
                database: setup.cloud_name.to_string(),
            });
        }
        migrate_non_sequential(setup, migrations).await?;
        grant_database(setup).await?;
        return schema_version(setup).await;
    }
    let migrator = migrator_for(setup).await?;
    let result = match op {
        MigrateOp::Up(None) => migrator.up().await,
        MigrateOp::Up(Some(n)) => migrator.steps(n as i64).await,
        MigrateOp::Down(None) => migrator.down().await,
        MigrateOp::Down(Some(n)) => migrator.steps(-(n as i64)).await,
        MigrateOp::To(v) => migrator.migrate(v).await,
        MigrateOp::Set(v) => migrator.force(v).await,
    };
    match result {
        // `NoChange` means the request was already satisfied.
        Ok(()) | Err(MigrateError::NoChange) => {}
        Err(source) => {
            return Err(SetupError::Migration {
                database: setup.cloud_name.to_string(),
                source,
            });
        }
    }
    grant_database(setup).await?;
    migrator
        .version()
        .await
        .map_err(|source| SetupError::Migration {
            database: setup.cloud_name.to_string(),
            source,
        })
}

/// Reports the current schema version (`None` at the base) and dirty flag of the
/// database described by `setup`. Backs `encore postgres version`.
///
/// For one whose migrations may be added out of order, the newest it applied,
/// and whether any it recorded is dirty.
pub async fn schema_version(setup: &DatabaseSetup<'_>) -> Result<(Option<u64>, bool), SetupError> {
    if setup.migrations.is_some_and(|m| m.non_sequential) {
        let client = connect(setup, setup.cloud_name).await?;
        let applied = applied_versions(&client)
            .await
            .map_err(|source| SetupError::Query {
                database: setup.cloud_name.to_string(),
                source,
            })?;
        return Ok((
            applied.keys().next_back().copied(),
            applied.values().any(|dirty| *dirty),
        ));
    }
    let migrator = migrator_for(setup).await?;
    migrator
        .version()
        .await
        .map_err(|source| SetupError::Migration {
            database: setup.cloud_name.to_string(),
            source,
        })
}

/// The result of an ad-hoc query: the column names and the text-encoded rows
/// (a `None` cell is SQL `NULL`), plus the rows-affected count for statements
/// that return no rows (e.g. `INSERT`/`UPDATE`/DDL).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    pub rows_affected: Option<u64>,
}

/// Runs `sql` on an already-open client and parses the result, using the simple
/// query protocol so every value comes back text-encoded (no type handling
/// needed). Split out from [`run_query`] so a caller holding a persistent
/// connection can reuse it rather than reconnecting per query.
async fn query(
    client: &tokio_postgres::Client,
    sql: &str,
) -> Result<QueryResult, tokio_postgres::Error> {
    let messages = client.simple_query(sql).await?;

    let mut result = QueryResult::default();
    for message in messages {
        match message {
            SimpleQueryMessage::RowDescription(columns) => {
                result.columns = columns.iter().map(|c| c.name().to_string()).collect();
            }
            SimpleQueryMessage::Row(row) => {
                if result.columns.is_empty() {
                    result.columns = row.columns().iter().map(|c| c.name().to_string()).collect();
                }
                result.rows.push(
                    (0..row.len())
                        .map(|i| row.get(i).map(str::to_string))
                        .collect(),
                );
            }
            SimpleQueryMessage::CommandComplete(affected) => result.rows_affected = Some(affected),
            // `SimpleQueryMessage` is non-exhaustive.
            _ => {}
        }
    }
    Ok(result)
}

/// Runs a single query against the database described by `setup`, connecting as
/// the superuser. Backs `encore postgres query`.
///
/// `read_only` has the session refuse writes, so a query that was meant to
/// look does not change anything by mistake. It is a guard against accidents,
/// not a boundary: the session is still the superuser's, and SQL that sets
/// the session writable again can write.
pub async fn run_query(
    setup: &DatabaseSetup<'_>,
    sql: &str,
    read_only: bool,
) -> Result<QueryResult, SetupError> {
    let client = connect(setup, setup.cloud_name).await?;
    let failed = |source| SetupError::Query {
        database: setup.cloud_name.to_string(),
        source,
    };
    if read_only {
        client
            .batch_execute("SET default_transaction_read_only = on")
            .await
            .map_err(failed)?;
    }
    query(&client, sql).await.map_err(failed)
}

/// One SQL statement for [`run_statements`], and its positional parameters
/// in Postgres's text format (`None` is SQL `NULL`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Statement {
    pub sql: String,
    pub params: Vec<Option<String>>,
}

/// A column of a [`StatementResult`]: its name, and its type as Postgres
/// knows it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResultColumn {
    pub name: String,
    pub type_oid: u32,
    /// As the catalog names the type: "int4", "_text", an enum's name.
    pub type_name: String,
    /// The table and column the values come from, when they come from one.
    pub table_oid: Option<u32>,
    pub column_id: Option<i16>,
}

/// What one statement of [`run_statements`] came to, as data: the values in
/// Postgres's text format, whatever their type (`None` is SQL `NULL`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatementResult {
    pub columns: Vec<ResultColumn>,
    pub rows: Vec<Vec<Option<String>>>,
    pub rows_affected: Option<u64>,
}

/// Why [`run_statements`] failed.
#[derive(Debug, thiserror::Error)]
pub enum StatementError {
    /// The database could not be reached.
    #[error(transparent)]
    Connect(#[from] SetupError),
    /// A statement failed. When Postgres says why ([`as_db_error`]), it is
    /// the statement's fault and the message is the caller's to read; when it
    /// does not, the connection failed.
    ///
    /// [`as_db_error`]: tokio_postgres::Error::as_db_error
    #[error(transparent)]
    Sql(#[from] tokio_postgres::Error),
}

/// Runs `statements` in order on a connection of their own, returning each
/// one's result as data.
///
/// With `transaction` they run in one, which commits only if every statement
/// succeeds: a failure ends the call, and the connection closing on the way
/// out rolls back what came before. `read_only` makes the session refuse
/// writes.
///
/// Unlike [`run_query`], parameters are bound and results are typed: the
/// extended protocol prepares each statement, so Postgres says each column's
/// type. Values travel in text format both ways, so no type needs handling
/// here — Postgres parses each parameter as the type it infers, and a client
/// converts each value by the column's type.
pub async fn run_statements(
    setup: &DatabaseSetup<'_>,
    statements: &[Statement],
    transaction: bool,
    read_only: bool,
) -> Result<Vec<StatementResult>, StatementError> {
    let client = connect(setup, setup.cloud_name).await?;
    match (transaction, read_only) {
        (true, true) => client.batch_execute("BEGIN READ ONLY").await?,
        (true, false) => client.batch_execute("BEGIN").await?,
        (false, true) => {
            client
                .batch_execute("SET default_transaction_read_only = on")
                .await?
        }
        (false, false) => {}
    }
    let mut results = Vec::with_capacity(statements.len());
    for statement in statements {
        results.push(run_statement(&client, statement).await?);
    }
    if transaction {
        client.batch_execute("COMMIT").await?;
    }
    Ok(results)
}

async fn run_statement(
    client: &tokio_postgres::Client,
    statement: &Statement,
) -> Result<StatementResult, tokio_postgres::Error> {
    use tokio_stream::StreamExt as _;

    let prepared = client.prepare(&statement.sql).await?;
    let params = statement
        .params
        .iter()
        .map(|param| TextParam(param.as_deref()));
    let rows = client
        .query_raw_with_format(&prepared, params, tokio_postgres::ResultFormat::Text)
        .await?;
    let mut rows = std::pin::pin!(rows);
    let mut values = Vec::new();
    while let Some(row) = rows.next().await {
        let row = row?;
        values.push(
            (0..row.len())
                // The connection's client_encoding is UTF8, so text-format
                // values are UTF-8.
                .map(|i| {
                    row.col_buffer(i)
                        .map(|v| String::from_utf8_lossy(v).into_owned())
                })
                .collect(),
        );
    }
    Ok(StatementResult {
        columns: prepared
            .columns()
            .iter()
            .map(|column| ResultColumn {
                name: column.name().to_string(),
                type_oid: column.type_().oid(),
                type_name: column.type_().name().to_string(),
                table_oid: column.table_oid(),
                column_id: column.column_id(),
            })
            .collect(),
        rows: values,
        rows_affected: rows.rows_affected(),
    })
}

/// A parameter sent in Postgres's text format, so that Postgres parses it as
/// whatever type it infers for the parameter. `None` is SQL `NULL`.
#[derive(Debug)]
struct TextParam<'a>(Option<&'a str>);

impl tokio_postgres::types::ToSql for TextParam<'_> {
    fn to_sql(
        &self,
        _ty: &tokio_postgres::types::Type,
        out: &mut prost::bytes::BytesMut,
    ) -> Result<tokio_postgres::types::IsNull, Box<dyn std::error::Error + Sync + Send>> {
        match self.0 {
            Some(text) => {
                out.extend_from_slice(text.as_bytes());
                Ok(tokio_postgres::types::IsNull::No)
            }
            None => Ok(tokio_postgres::types::IsNull::Yes),
        }
    }

    fn accepts(_ty: &tokio_postgres::types::Type) -> bool {
        true
    }

    fn encode_format(&self, _ty: &tokio_postgres::types::Type) -> tokio_postgres::types::Format {
        tokio_postgres::types::Format::Text
    }

    tokio_postgres::types::to_sql_checked!();
}

impl QueryResult {
    /// Formats the result for display: an aligned text table for row-returning
    /// queries, or a status line otherwise.
    pub fn format(&self) -> String {
        let null = "NULL";
        let cell = |value: &Option<String>| value.as_deref().unwrap_or(null).to_string();

        if self.columns.is_empty() {
            return match self.rows_affected {
                Some(n) => format!("OK ({n} {})", plural(n, "row", "rows")),
                None => "OK".to_string(),
            };
        }

        // Column widths fit the header and every cell.
        let mut widths: Vec<usize> = self.columns.iter().map(|c| c.chars().count()).collect();
        for row in &self.rows {
            for (i, value) in row.iter().enumerate() {
                if let Some(w) = widths.get_mut(i) {
                    *w = (*w).max(cell(value).chars().count());
                }
            }
        }

        let pad = |text: &str, width: usize| format!(" {text:<width$} ");
        let mut out = String::new();

        // Header + separator.
        let header: Vec<String> = self
            .columns
            .iter()
            .enumerate()
            .map(|(i, c)| pad(c, widths[i]))
            .collect();
        out.push_str(&header.join("|"));
        out.push('\n');
        let separator: Vec<String> = widths.iter().map(|w| "-".repeat(w + 2)).collect();
        out.push_str(&separator.join("+"));
        out.push('\n');

        // Rows.
        for row in &self.rows {
            let cells: Vec<String> = (0..self.columns.len())
                .map(|i| {
                    let value = row.get(i).map(cell).unwrap_or_default();
                    pad(&value, widths[i])
                })
                .collect();
            out.push_str(&cells.join("|"));
            out.push('\n');
        }

        out.push_str(&format!(
            "({} {})",
            self.rows.len(),
            plural(self.rows.len() as u64, "row", "rows")
        ));
        out
    }
}

/// Returns `singular` when `n == 1`, otherwise `plural`.
fn plural<'a>(n: u64, singular: &'a str, plural: &'a str) -> &'a str {
    if n == 1 { singular } else { plural }
}

/// Connects to the maintenance database, never to the template or a clone.
pub(crate) async fn connect_maintenance(setup: &DatabaseSetup<'_>) -> Result<Client, SetupError> {
    connect(setup, setup.root_database).await
}

/// Opens a superuser connection to `database` on the cluster, driving the
/// connection task in the background for the life of the returned client.
async fn connect(
    setup: &DatabaseSetup<'_>,
    database: &str,
) -> Result<tokio_postgres::Client, SetupError> {
    let (client, connection) = build_config(setup, database)?
        .connect(super::cluster_tls())
        .await
        .map_err(SetupError::Connect)?;
    // The connection future drives the protocol; it completes once `client` is
    // dropped at the end of setup.
    tokio::spawn(async move {
        let _ = connection.await;
    });
    Ok(client)
}

/// Builds a superuser [`Config`] for `database` on the cluster.
fn build_config(setup: &DatabaseSetup<'_>, database: &str) -> Result<Config, SetupError> {
    let mut config = Config::new();
    config
        .user(setup.superuser_username)
        .password(setup.superuser_password)
        .dbname(database);
    super::apply_server(&mut config, setup.host, setup.tls)
        .map_err(|e| SetupError::InvalidHost(e.0))?;
    Ok(config)
}

/// Quotes a SQL identifier, escaping embedded double quotes.
pub(crate) fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// The migrations of database `db`, as its metadata lists them, with their
/// files resolved on disk. `None` when the database declares no migrations.
/// Shared by the run orchestrator and the `db` commands, which both provision
/// databases from parsed metadata.
pub(crate) fn migrations_for(meta: &AppProto, db: &str) -> Option<Migrations> {
    let resources = meta.data.resources.as_ref()?;
    let def = resources.sql_databases.get(db)?.def.as_ref()?;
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
    // A database without migrations is left empty.
    let first = files.first()?;
    let dir = match &def.migrations_dir {
        Some(dir) => encore_parser::source_index::resolve(index, dir)?,
        None => first.path.parent()?.to_path_buf(),
    };
    Some(Migrations {
        dir,
        files,
        non_sequential: def.allow_non_sequential_migrations,
    })
}

#[cfg(test)]
pub(crate) use test_support::NoopProvisioner;

#[cfg(test)]
mod test_support {
    use super::*;

    /// A provisioner that does nothing, for tests that exercise the unit graph
    /// without a real Postgres server.
    #[derive(Debug, Default)]
    pub(crate) struct NoopProvisioner;

    #[async_trait]
    impl DatabaseProvisioner for NoopProvisioner {
        async fn provision(&self, _setup: &DatabaseSetup<'_>) -> Result<(), SetupError> {
            Ok(())
        }

        async fn grant_services(
            &self,
            _setup: &DatabaseSetup<'_>,
            _access: &AppAccess,
        ) -> Result<(), SetupError> {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A version with only a down file has no up migration to apply, rather
    /// than an empty one a migrator would record applied.
    #[tokio::test]
    async fn a_down_only_migration_has_no_up() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["1_people.up.sql", "1_people.down.sql", "2_teams.down.sql"] {
            std::fs::write(dir.path().join(name), "SELECT 1").unwrap();
        }
        let source = ListedSource::new(&Migrations::in_dir(dir.path())).unwrap();
        assert_eq!(source.first(), Some(1));
        assert_eq!(source.next(1), Some(2));
        assert_eq!(source.prev(2), Some(1));
        assert_eq!(source.next(2), None);
        assert!(source.read_up(1).await.is_ok());
        assert!(source.read_down(2).await.is_ok());
        assert!(matches!(
            source.read_up(2).await,
            Err(SourceError::NotFound {
                version: 2,
                direction: Direction::Up
            })
        ));
    }

    #[test]
    fn migrations_hash_changes_exactly_when_the_migrations_do() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, contents: &str| {
            std::fs::write(dir.path().join(name), contents).unwrap();
        };
        // No directory hashes like an empty one.
        let empty = migrations_hash(None).unwrap();
        assert_eq!(migrations_hash(Some(dir.path())).unwrap(), empty);

        write("1_users.up.sql", "CREATE TABLE users ();");
        let one = migrations_hash(Some(dir.path())).unwrap();
        assert_ne!(one, empty);
        assert_eq!(one.len(), 64);
        // Reading it again, or writing the same thing, changes nothing.
        write("1_users.up.sql", "CREATE TABLE users ();");
        assert_eq!(migrations_hash(Some(dir.path())).unwrap(), one);

        // A new file, a changed one and a renamed one each do.
        write("2_teams.up.sql", "CREATE TABLE teams ();");
        let two = migrations_hash(Some(dir.path())).unwrap();
        assert_ne!(two, one);
        write("2_teams.up.sql", "CREATE TABLE teams (id int);");
        let edited = migrations_hash(Some(dir.path())).unwrap();
        assert_ne!(edited, two);
        std::fs::rename(
            dir.path().join("2_teams.up.sql"),
            dir.path().join("3_teams.up.sql"),
        )
        .unwrap();
        assert_ne!(migrations_hash(Some(dir.path())).unwrap(), edited);

        // Where one file ends and the next begins is part of it.
        let split = tempfile::tempdir().unwrap();
        std::fs::write(split.path().join("a"), "bc").unwrap();
        let joined = tempfile::tempdir().unwrap();
        std::fs::write(joined.path().join("ab"), "c").unwrap();
        assert_ne!(
            migrations_hash(Some(split.path())).unwrap(),
            migrations_hash(Some(joined.path())).unwrap()
        );

        assert!(migrations_hash(Some(&dir.path().join("missing"))).is_err());
    }

    /// Migrations added out of order, as Prisma's from another branch are,
    /// are each applied once, and the database records each it applied.
    /// Needs a PostgreSQL server: `ENCORE_TEST_PG_HOST` (default
    /// `127.0.0.1:5432`), as superuser `postgres` with no password.
    #[tokio::test]
    #[ignore = "needs a PostgreSQL server"]
    async fn migrations_added_out_of_order_are_each_applied_once() {
        let host = std::env::var("ENCORE_TEST_PG_HOST").unwrap_or("127.0.0.1:5432".into());
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, sql: &str| {
            let path = dir.path().join(name).join("migration.sql");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, sql).unwrap();
            MigrationFile {
                number: name.split('_').next().unwrap().parse().unwrap(),
                description: name.into(),
                is_up: true,
                path,
            }
        };
        let migrations = Migrations {
            dir: dir.path().to_path_buf(),
            files: vec![
                write("1_people", "CREATE TABLE people (id int)"),
                write("3_teams", "CREATE TABLE teams (id int)"),
            ],
            non_sequential: true,
        };
        let cloud_name = format!("encore_test_nonseq_{}", std::process::id());
        let setup = |migrations| DatabaseSetup {
            host: &host,
            superuser_username: "postgres",
            superuser_password: "",
            root_database: "postgres",
            tls: false,
            cloud_name: &cloud_name,
            migrations,
            roles: None,
        };
        drop_database_force(&setup(None)).await.unwrap();
        ensure_database(&setup(None)).await.unwrap();

        migrate(&setup(Some(&migrations))).await.unwrap();
        assert_eq!(
            schema_version(&setup(Some(&migrations))).await.unwrap(),
            (Some(3), false)
        );
        // Merged in from a branch made before 3: below the newest applied.
        let mut merged = migrations.clone();
        merged
            .files
            .insert(1, write("2_emails", "ALTER TABLE people ADD email text"));
        let migrations = merged;
        assert_eq!(
            pending_non_sequential(&setup(Some(&migrations)), &migrations)
                .await
                .unwrap(),
            [2]
        );
        migrate(&setup(Some(&migrations))).await.unwrap();
        assert!(
            pending_non_sequential(&setup(Some(&migrations)), &migrations)
                .await
                .unwrap()
                .is_empty()
        );
        // Applying again applies nothing again.
        migrate(&setup(Some(&migrations))).await.unwrap();
        let result = run_query(&setup(None), "SELECT email FROM people", true).await;
        assert!(result.is_ok(), "{result:?}");
        // Only applying is supported.
        assert!(matches!(
            run_migration(&setup(Some(&migrations)), MigrateOp::Down(Some(1))).await,
            Err(SetupError::NonSequential { .. })
        ));

        drop_database_force(&setup(None)).await.unwrap();
    }

    #[test]
    fn a_mark_is_a_comment_that_reads_back() {
        let mark = TestMark::Fixture {
            fingerprint: "abc".to_string(),
            name: "app::tests::it's SEEDED".to_string(),
            database: "users".to_string(),
            migrations: "f00d".to_string(),
        };
        let statement = mark_statement("we\"ird", &mark);
        // The name is quoted as an identifier, the comment as a literal.
        assert!(statement.starts_with("COMMENT ON DATABASE \"we\"\"ird\" IS 'encore-test {"));
        assert!(statement.contains("it''s SEEDED"), "{statement}");
        let comment = statement
            .split_once(" IS '")
            .unwrap()
            .1
            .trim_end_matches('\'')
            .replace("''", "'");
        let read: TestMark =
            serde_json::from_str(comment.strip_prefix(MARK_PREFIX).unwrap()).unwrap();
        assert_eq!(read, mark);
    }

    #[test]
    fn quotes_identifiers_and_escapes_quotes() {
        assert_eq!(quote_ident("helloworld"), "\"helloworld\"");
        assert_eq!(quote_ident("we\"ird"), "\"we\"\"ird\"");
    }

    #[test]
    fn query_result_formats_an_aligned_table() {
        let result = QueryResult {
            columns: vec!["id".to_string(), "name".to_string()],
            rows: vec![
                vec![Some("1".to_string()), Some("alice".to_string())],
                vec![Some("2".to_string()), None],
            ],
            rows_affected: Some(2),
        };
        // Columns are padded to fit the widest cell; NULL renders as "NULL".
        assert_eq!(
            result.format(),
            " id | name  \n----+-------\n 1  | alice \n 2  | NULL  \n(2 rows)"
        );
    }

    #[test]
    fn query_result_formats_non_row_statements_and_empty_results() {
        // A statement that returns no rows reports the affected count.
        let insert = QueryResult {
            rows_affected: Some(1),
            ..Default::default()
        };
        assert_eq!(insert.format(), "OK (1 row)");

        // A row-returning query with no rows still prints the header + count.
        let empty = QueryResult {
            columns: vec!["id".to_string()],
            rows: Vec::new(),
            rows_affected: Some(0),
        };
        assert_eq!(empty.format(), " id \n----\n(0 rows)");
    }

    #[test]
    fn apply_host_parses_forms() {
        use super::super::apply_host;

        let mut cfg = Config::new();
        apply_host(&mut cfg, "127.0.0.1:5432").unwrap();
        assert_eq!(cfg.get_ports().to_vec(), vec![5432]);

        let mut cfg = Config::new();
        apply_host(&mut cfg, "localhost:5432").unwrap();
        assert_eq!(
            cfg.get_hosts(),
            &[tokio_postgres::config::Host::Tcp("localhost".into())]
        );
        assert_eq!(cfg.get_ports(), &[5432]);

        let mut cfg = Config::new();
        #[cfg(unix)]
        {
            apply_host(&mut cfg, "/var/run/postgresql").unwrap();
            assert_eq!(
                cfg.get_hosts(),
                &[tokio_postgres::config::Host::Unix(
                    "/var/run/postgresql".into()
                )]
            );
        }
        #[cfg(not(unix))]
        {
            let err = apply_host(&mut cfg, "/var/run/postgresql").unwrap_err();
            assert!(err.to_string().contains("localhost:5432"));
            assert!(cfg.get_hosts().is_empty());
        }

        // A bare host parses without error (the port defaults at connect time).
        let mut cfg = Config::new();
        apply_host(&mut cfg, "db.internal").unwrap();

        // A non-numeric port is rejected.
        let mut cfg = Config::new();
        apply_host(&mut cfg, "127.0.0.1:notaport").unwrap_err();
    }
}
