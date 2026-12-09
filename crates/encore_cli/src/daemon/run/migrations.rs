//! Which migrations a database that is up has not applied.
//!
//! A database's start applies every migration on disk, so one that is up has
//! nothing pending until its migrations change under it: a file added while it
//! runs, or a migration undone with `encore postgres migrate`. The run reads what is
//! pending again whenever that may have happened, and reports it with the
//! database's state.

use std::path::Path;

use encore_parser::AppProto;

use super::resources::{SharedOutputs, SqlClusterOutput};
use crate::daemon::infra::postgres::setup::{
    DatabaseSetup, Migrations, migrations_for, pending_non_sequential, schema_version,
};
use crate::daemon::pb::RunMigration;

/// What it takes to read one database's pending migrations off the run's
/// task.
pub(super) struct Check {
    pub(super) name: String,
    cloud_name: String,
    cluster: SqlClusterOutput,
    /// Its migrations, as the database is migrated from them.
    files: Option<Migrations>,
    /// Every up migration it declares, oldest first.
    migrations: Vec<RunMigration>,
}

/// What reading the pending migrations of each of `names` takes, from the
/// app as last parsed. A database that isn't up, or isn't the cluster's to
/// migrate, is left out.
pub(super) fn checks(meta: &AppProto, outputs: &SharedOutputs, names: &[String]) -> Vec<Check> {
    let outputs = outputs.lock().unwrap();
    let Some(cluster) = outputs.sql_cluster.as_ref() else {
        return Vec::new();
    };
    names
        .iter()
        .filter_map(|name| {
            let conn = outputs.sql_databases.get(name)?;
            Some(Check {
                name: name.clone(),
                cloud_name: conn.cloud_name.clone(),
                cluster: cluster.clone(),
                files: migrations_for(meta, name),
                migrations: declared(meta, name),
            })
        })
        .collect()
}

/// Reads each database's schema version and says which of its migrations are
/// above it. A database whose version can't be read is left out: what is
/// pending in it is not known.
pub(super) async fn read(checks: Vec<Check>) -> Vec<(String, Vec<RunMigration>)> {
    let mut read = Vec::with_capacity(checks.len());
    for check in checks {
        let Some(files) = check.files.as_ref() else {
            // It declares no migrations, so has none to apply.
            read.push((check.name, Vec::new()));
            continue;
        };
        let setup = DatabaseSetup {
            host: &check.cluster.host,
            superuser_username: &check.cluster.superuser_username,
            superuser_password: &check.cluster.superuser_password,
            root_database: &check.cluster.root_database,
            tls: check.cluster.tls,
            cloud_name: &check.cloud_name,
            migrations: Some(files),
            // Reading the version changes nothing.
            roles: None,
        };
        // Out of order, each is applied or not on its own.
        if files.non_sequential {
            let Ok(versions) = pending_non_sequential(&setup, files).await else {
                continue;
            };
            let pending = check
                .migrations
                .iter()
                .filter(|m| versions.contains(&m.number))
                .cloned()
                .collect();
            read.push((check.name, pending));
            continue;
        }
        let Ok((version, dirty)) = schema_version(&setup).await else {
            continue;
        };
        read.push((check.name, pending(&check.migrations, version, dirty)));
    }
    read
}

/// The migrations of `migrations` a database at `version` has not applied:
/// those above it, and the one it is at if that one failed part-way. As the
/// migrator applies them: what is below the version is taken as applied.
pub(super) fn pending(
    migrations: &[RunMigration],
    version: Option<u64>,
    dirty: bool,
) -> Vec<RunMigration> {
    migrations
        .iter()
        .filter(|m| match version {
            None => true,
            Some(version) => m.number > version || (dirty && m.number == version),
        })
        .cloned()
        .collect()
}

/// Every up migration database `name` declares, oldest first.
fn declared(meta: &AppProto, name: &str) -> Vec<RunMigration> {
    let Some(def) = meta
        .data
        .resources
        .as_ref()
        .and_then(|r| r.sql_databases.get(name))
        .and_then(|db| db.def.as_ref())
    else {
        return Vec::new();
    };
    let index = meta.repo.source_index.as_ref();
    let mut migrations: Vec<RunMigration> = def
        .migrations
        .iter()
        .filter(|m| m.is_up)
        .map(|m| RunMigration {
            number: m.number,
            filename: m
                .file
                .as_ref()
                .zip(index)
                .and_then(|(file, index)| encore_parser::source_index::resolve(index, file))
                .as_deref()
                .and_then(Path::file_name)
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
            description: m.description.clone(),
        })
        .collect();
    migrations.sort_by_key(|m| m.number);
    migrations
}

#[cfg(test)]
mod tests {
    use super::*;

    fn migration(number: u64) -> RunMigration {
        RunMigration {
            number,
            filename: format!("{number}_m.up.sql"),
            description: "m".into(),
        }
    }

    fn numbers(pending: Vec<RunMigration>) -> Vec<u64> {
        pending.into_iter().map(|m| m.number).collect()
    }

    #[test]
    fn what_is_above_the_version_is_pending() {
        let all = [migration(1), migration(2), migration(3)];
        assert_eq!(numbers(pending(&all, Some(1), false)), [2, 3]);
        assert_eq!(numbers(pending(&all, Some(3), false)), Vec::<u64>::new());
    }

    #[test]
    fn with_nothing_applied_everything_is_pending() {
        let all = [migration(1), migration(2)];
        assert_eq!(numbers(pending(&all, None, false)), [1, 2]);
    }

    #[test]
    fn a_migration_that_failed_part_way_is_still_pending() {
        let all = [migration(1), migration(2), migration(3)];
        assert_eq!(numbers(pending(&all, Some(2), true)), [2, 3]);
    }
}
