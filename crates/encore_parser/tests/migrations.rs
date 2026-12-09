//! Filesystem-backed tests for the SQL database `migrations` directory
//! validation (`ENC0011` / [`ErrorCode::MissingMigrationsDir`]).
//!
//! A declared `migrations` directory that does not exist on disk is an error;
//! omitting the option is fine. The check reads the real filesystem, so these
//! tests build a real app tree on disk.

use std::fs;
use std::path::{Path, PathBuf};

use encore_parser::ir::{ErrorCode, Severity};
use encore_parser::session::ParseSession;

/// Writes a one-file app whose single service declares a SQL database, with the
/// given `db.ts` body, and returns the app root.
fn write_db_app(root: &Path, db_ts: &str) {
    let dir = root.join("users");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("encore.service.json"),
        r#"{ "name": "users", "lang": "typescript" }"#,
    )
    .unwrap();
    fs::write(dir.join("db.ts"), db_ts).unwrap();
}

/// Whether the parsed app has a `MissingMigrationsDir` error diagnostic.
fn has_missing_migrations_error(root: &Path) -> bool {
    let out = ParseSession::seed(root.to_path_buf()).output();
    out.diagnostics
        .iter()
        .any(|d| d.severity == Severity::Error && d.code == ErrorCode::MissingMigrationsDir)
}

#[test]
fn errors_when_declared_migrations_dir_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    // Declares `migrations: "./migrations"` but never creates the directory.
    write_db_app(
        dir.path(),
        "import { Database } from \"@encore.dev/sdk/storage/postgres\";\n\
         export const db = new Database(\"users\", { migrations: \"./migrations\" });\n",
    );
    assert!(
        has_missing_migrations_error(dir.path()),
        "expected a MissingMigrationsDir error"
    );
}

#[test]
fn ok_when_declared_migrations_dir_exists() {
    let dir = tempfile::tempdir().unwrap();
    write_db_app(
        dir.path(),
        "import { Database } from \"@encore.dev/sdk/storage/postgres\";\n\
         export const db = new Database(\"users\", { migrations: \"./migrations\" });\n",
    );
    // Create the directory the database points at (empty is fine).
    fs::create_dir(dir.path().join("users").join("migrations")).unwrap();
    assert!(
        !has_missing_migrations_error(dir.path()),
        "an existing migrations directory should not error"
    );
}

#[test]
fn ok_when_migrations_option_is_omitted() {
    let dir = tempfile::tempdir().unwrap();
    write_db_app(
        dir.path(),
        "import { Database } from \"@encore.dev/sdk/storage/postgres\";\n\
         export const db = new Database(\"users\", {});\n",
    );
    assert!(
        !has_missing_migrations_error(dir.path()),
        "omitting migrations should not error"
    );
}

const DB_WITH_MIGRATIONS: &str = "import { Database } from \"@encore.dev/sdk/storage/postgres\";\n\
     export const db = new Database(\"users\", { migrations: \"./migrations\" });\n";

/// The numbers of the `users` database's up migrations, as `metadata` lists them.
fn up_migrations(metadata: &encore_parser::AppMetadata) -> Vec<u64> {
    metadata
        .resources
        .iter()
        .find_map(|r| match &r.resource {
            encore_parser::ir::Resource::SqlDatabase(db) => Some(db),
            _ => None,
        })
        .expect("the users database")
        .migrations
        .iter()
        .filter(|m| m.is_up)
        .map(|m| m.number)
        .collect()
}

#[test]
fn a_migration_added_while_watched_is_listed() {
    use encore_parser::session::ParseSession;

    let dir = tempfile::tempdir().unwrap();
    write_db_app(dir.path(), DB_WITH_MIGRATIONS);
    let migrations = dir.path().join("users").join("migrations");
    fs::create_dir(&migrations).unwrap();
    fs::write(
        migrations.join("1_people.up.sql"),
        "CREATE TABLE people ();",
    )
    .unwrap();
    let mut session = ParseSession::seed(dir.path().to_path_buf());
    assert_eq!(up_migrations(&session.output().metadata), [1]);

    // Nothing parses it, and the watcher wakes for it all the same.
    let added = migrations.join("2_add_email.up.sql");
    assert!(session.watch_filter().should_reload(&added));
    fs::write(&added, "ALTER TABLE people ADD email text;").unwrap();
    session.apply_changes(std::slice::from_ref(&added));
    assert_eq!(up_migrations(&session.output().metadata), [1, 2]);

    fs::remove_file(&added).unwrap();
    session.apply_changes(&[added]);
    assert_eq!(up_migrations(&session.output().metadata), [1]);
}

#[test]
fn listing_migrations_again_parses_nothing_again() {
    use encore_parser::testing::executed_queries;
    use encore_parser::{Database, FileInput, build_workspace, migrations, queries};

    let dir = tempfile::tempdir().unwrap();
    let migrations_dir = dir.path().join("users").join("migrations");
    fs::create_dir_all(&migrations_dir).unwrap();
    fs::write(migrations_dir.join("1_people.up.sql"), "").unwrap();
    let path = |p: &str| dir.path().join(p).to_string_lossy().into_owned();
    let mut db = Database::with_event_log();
    let ws = build_workspace(
        &mut db,
        vec![
            FileInput::encore_service(
                path("users/encore.service.json"),
                r#"{ "name": "users", "lang": "typescript" }"#,
            ),
            FileInput::typescript(path("users/db.ts"), DB_WITH_MIGRATIONS),
        ],
    );
    assert!(migrations::refresh(&mut db, ws));
    let _ = queries::diagnostics(&db, ws);
    assert_eq!(up_migrations(&queries::app_metadata(&db, ws)), [1]);
    let first = executed_queries(&db, &db.take_events());
    // Listed again with nothing changed, the input is left as it is.
    assert!(!migrations::refresh(&mut db, ws));
    db.take_events();

    fs::write(migrations_dir.join("2_add_email.up.sql"), "").unwrap();
    assert!(migrations::refresh(&mut db, ws));
    let _ = queries::diagnostics(&db, ws);
    assert_eq!(up_migrations(&queries::app_metadata(&db, ws)), [1, 2]);
    let ran = executed_queries(&db, &db.take_events());
    assert!(ran.iter().any(|q| q == "app_metadata"), "{ran:?}");
    for q in ["module_items", "migration_dirs", "service"] {
        assert!(
            first.iter().any(|r| r == q),
            "{q} ran on the first parse: {first:?}"
        );
        assert!(!ran.iter().any(|r| r == q), "{q} must not re-run: {ran:?}");
    }
}

#[test]
fn a_migrations_dir_made_after_the_parse_is_no_longer_missing() {
    use encore_parser::session::ParseSession;

    let dir = tempfile::tempdir().unwrap();
    write_db_app(dir.path(), DB_WITH_MIGRATIONS);
    let mut session = ParseSession::seed(dir.path().to_path_buf());
    let missing = |session: &ParseSession| {
        session
            .output()
            .diagnostics
            .iter()
            .any(|d| d.code == ErrorCode::MissingMigrationsDir)
    };
    assert!(missing(&session));

    let migrations = dir.path().join("users").join("migrations");
    assert!(session.watch_filter().should_reload(&migrations));
    fs::create_dir(&migrations).unwrap();
    session.apply_changes(&[migrations]);
    assert!(!missing(&session));
}

/// A one-shot parse reads nothing off the disk: a file's path is a label, and
/// a migrations directory beside it is not the parse's to list.
#[test]
fn a_one_shot_parse_lists_no_migrations() {
    use encore_parser::{FileInput, parse_app};

    let dir = tempfile::tempdir().unwrap();
    let migrations_dir = dir.path().join("users").join("migrations");
    fs::create_dir_all(&migrations_dir).unwrap();
    fs::write(migrations_dir.join("1_people.up.sql"), "").unwrap();
    let path = |p: &str| dir.path().join(p).to_string_lossy().into_owned();
    let files = |db_ts: &str| {
        vec![
            FileInput::encore_service(
                path("users/encore.service.json"),
                r#"{ "name": "users", "lang": "typescript" }"#,
            ),
            FileInput::typescript(path("users/db.ts"), db_ts),
        ]
    };

    let (metadata, diagnostics) = parse_app(files(DB_WITH_MIGRATIONS));
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    assert!(up_migrations(&metadata).is_empty());

    // Nor is one that isn't there known to be missing.
    let elsewhere = DB_WITH_MIGRATIONS.replace("./migrations", "./nowhere");
    let (_, diagnostics) = parse_app(files(&elsewhere));
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
}

/// A migrations directory must stay inside the directory of the file that
/// declares the database, whatever language declares it: an absolute path, or
/// `..` steps that climb out of that directory, are refused, and nothing is
/// listed from them.
#[test]
fn a_migrations_dir_outside_the_declaring_directory_is_refused() {
    use encore_parser::{FileInput, parse_app};

    let root = tempfile::tempdir().unwrap();
    let svc = root.path().join("svc");
    fs::create_dir_all(svc.join("migrations")).unwrap();
    let path = |rel: &str| svc.join(rel).to_string_lossy().into_owned();
    let declare = |lang: &str, migrations: &str| -> Vec<FileInput> {
        let service = FileInput::encore_service(
            path("encore.service.json"),
            format!(r#"{{ "name": "svc", "lang": "{lang}" }}"#),
        );
        let source = match lang {
            "go" => FileInput::go(
                path("db.go"),
                format!(
                    "package svc\n\nimport \"sdk.encore.dev/v2/storage/postgres\"\n\n\
                     var DB = postgres.NewDatabase(\"orders\", postgres.DatabaseConfig{{\n\
                     \tMigrations: {migrations:?},\n}})\n"
                ),
            ),
            _ => FileInput::rust(
                path("lib.rs"),
                format!(
                    "use encore::storage::postgres::Database;\n\n\
                     static DB: Database = Database::new(\"orders\").migrations({migrations:?});\n"
                ),
            ),
        };
        vec![service, source]
    };
    let outside = |lang: &str, migrations: &str| {
        let (metadata, diagnostics) = parse_app(declare(lang, migrations));
        let refused = diagnostics
            .iter()
            .any(|d| d.code == ErrorCode::MissingMigrationsDir && d.message.contains("is outside"));
        let dir = metadata.resources.iter().find_map(|r| match &r.resource {
            encore_parser::ir::Resource::SqlDatabase(db) => Some(db.migrations_dir.clone()),
            _ => None,
        });
        (refused, dir.expect("the orders database"))
    };

    for lang in ["go", "rust"] {
        for escaping in ["../outside", "/etc", "a/../../outside", "./../outside"] {
            let (refused, dir) = outside(lang, escaping);
            assert!(refused, "{lang}: {escaping:?} is refused");
            assert_eq!(dir, None, "{lang}: {escaping:?} resolves to nothing");
        }
        for inside in ["./migrations", "migrations", "x/../migrations"] {
            let (refused, dir) = outside(lang, inside);
            assert!(!refused, "{lang}: {inside:?} is accepted");
            assert!(dir.is_some(), "{lang}: {inside:?} resolves");
        }
    }
}

/// The users database declared with its migrations in `source`'s layout.
fn db_with_source(source: &str) -> String {
    format!(
        "import {{ Database }} from \"@encore.dev/sdk/storage/postgres\";\n\
         export const db = new Database(\"users\", {{ migrations: {{ path: \"./migrations\", \
         source: \"{source}\" }} }});\n"
    )
}

/// The users database's migrations, as (number, path relative to its
/// migrations directory).
fn listed(root: &Path) -> Vec<(u64, PathBuf)> {
    let metadata = ParseSession::seed(root.to_path_buf()).output().metadata;
    let migrations = root.join("users").join("migrations");
    metadata
        .resources
        .iter()
        .find_map(|r| match &r.resource {
            encore_parser::ir::Resource::SqlDatabase(db) => Some(db),
            _ => None,
        })
        .expect("the users database")
        .migrations
        .iter()
        .map(|m| {
            let path = Path::new(&m.path).strip_prefix(&migrations).unwrap();
            (m.number, path.to_path_buf())
        })
        .collect()
}

#[test]
fn orm_migrations_are_listed_in_their_tools_layout() {
    let write = |root: &Path, files: &[&str]| {
        for file in files {
            let path = root.join("users").join("migrations").join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "SELECT 1;").unwrap();
        }
    };

    let dir = tempfile::tempdir().unwrap();
    write_db_app(dir.path(), &db_with_source("prisma"));
    write(
        dir.path(),
        &[
            "20240102000000_add_email/migration.sql",
            "20240101000000_init/migration.sql",
            "migration_lock.toml",
        ],
    );
    assert_eq!(
        listed(dir.path()),
        [
            (20240101000000, "20240101000000_init/migration.sql".into()),
            (
                20240102000000,
                "20240102000000_add_email/migration.sql".into()
            ),
        ]
    );

    let dir = tempfile::tempdir().unwrap();
    write_db_app(dir.path(), &db_with_source("drizzle"));
    write(
        dir.path(),
        &["0000_init.sql", "0001_add_email.sql", "meta/_journal.json"],
    );
    assert_eq!(
        listed(dir.path()),
        [
            (0, "0000_init.sql".into()),
            (1, "0001_add_email.sql".into())
        ]
    );

    let dir = tempfile::tempdir().unwrap();
    write_db_app(dir.path(), &db_with_source("drizzle/v1"));
    write(
        dir.path(),
        &[
            "0000_init/migration.sql",
            "0000_init/snapshot.json",
            "meta/migration.sql",
        ],
    );
    assert_eq!(listed(dir.path()), [(0, "0000_init/migration.sql".into())]);
}

#[test]
fn an_unknown_migrations_source_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    write_db_app(dir.path(), &db_with_source("flyway"));
    fs::create_dir(dir.path().join("users").join("migrations")).unwrap();
    let out = ParseSession::seed(dir.path().to_path_buf()).output();
    let error = out
        .diagnostics
        .iter()
        .find(|d| d.severity == Severity::Error && d.code == ErrorCode::InvalidConfig)
        .expect("an InvalidConfig error");
    assert!(error.message.contains("\"flyway\""), "{}", error.message);
}

#[test]
fn a_migrations_source_changed_while_watched_lists_them_again() {
    let dir = tempfile::tempdir().unwrap();
    write_db_app(dir.path(), DB_WITH_MIGRATIONS);
    let migration = dir
        .path()
        .join("users/migrations/20240101000000_init/migration.sql");
    fs::create_dir_all(migration.parent().unwrap()).unwrap();
    fs::write(&migration, "CREATE TABLE people ();").unwrap();
    let mut session = ParseSession::seed(dir.path().to_path_buf());
    assert_eq!(up_migrations(&session.output().metadata), [0u64; 0]);

    // The same directory, now in Prisma's layout.
    let db_ts = dir.path().join("users").join("db.ts");
    fs::write(&db_ts, db_with_source("prisma")).unwrap();
    session.apply_changes(std::slice::from_ref(&db_ts));
    assert_eq!(up_migrations(&session.output().metadata), [20240101000000]);

    fs::write(&db_ts, DB_WITH_MIGRATIONS).unwrap();
    session.apply_changes(&[db_ts]);
    assert_eq!(up_migrations(&session.output().metadata), [0u64; 0]);
}

const CLICKHOUSE_WITH_MIGRATIONS: &str = "import { Database } from \"@encore.dev/sdk/storage/clickhouse\";\n\
     export const events = new Database(\"events\", { migrations: \"./migrations\" });\n";

/// A ClickHouse database's migrations are listed as a SQL database's are, in
/// Encore's layout, and carried into the metadata.
#[test]
fn clickhouse_migrations_are_listed_in_encores_layout() {
    let dir = tempfile::tempdir().unwrap();
    write_db_app(dir.path(), CLICKHOUSE_WITH_MIGRATIONS);
    let migrations = dir.path().join("users").join("migrations");
    fs::create_dir(&migrations).unwrap();
    for name in [
        "2_add_country.up.sql",
        "1_events.down.sql",
        "1_events.up.sql",
        "README.md",
    ] {
        fs::write(migrations.join(name), "").unwrap();
    }
    let out = ParseSession::seed(dir.path().to_path_buf()).output();
    assert!(
        out.diagnostics
            .iter()
            .all(|d| d.severity != Severity::Error),
        "{:#?}",
        out.diagnostics
    );
    let db = out
        .metadata
        .resources
        .iter()
        .find_map(|r| match &r.resource {
            encore_parser::ir::Resource::ClickHouseDatabase(db) => Some(db),
            _ => None,
        })
        .expect("the events database");
    assert_eq!(
        db.migrations_dir.as_deref(),
        Some(migrations.to_str().unwrap())
    );
    let listed: Vec<(u64, &str, bool)> = db
        .migrations
        .iter()
        .map(|m| (m.number, m.description.as_str(), m.is_up))
        .collect();
    assert_eq!(
        listed,
        [
            (1, "events", true),
            (1, "events", false),
            (2, "add_country", true)
        ]
    );

    // The metadata keeps them as a SQL database's, as files beside the
    // directory.
    let proto =
        encore_parser::app_metadata_to_proto(&out.metadata, &[], &[], &[], &Default::default());
    let resources = proto.data.resources.unwrap();
    let def = resources.clickhouse_databases["events"]
        .def
        .clone()
        .unwrap();
    assert_eq!(
        def.migrations
            .iter()
            .map(|m| (m.number, m.description.as_str(), m.is_up))
            .collect::<Vec<_>>(),
        listed
    );
    assert!(def.migrations.iter().all(|m| m.file.is_some()));
    assert!(def.migrations_dir.is_some());
}

#[test]
fn a_clickhouse_databases_missing_migrations_dir_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    write_db_app(dir.path(), CLICKHOUSE_WITH_MIGRATIONS);
    let out = ParseSession::seed(dir.path().to_path_buf()).output();
    let missing: Vec<&str> = out
        .diagnostics
        .iter()
        .filter(|d| d.code == ErrorCode::MissingMigrationsDir)
        .map(|d| d.message.as_str())
        .collect();
    assert_eq!(
        missing,
        ["migrations directory \"migrations\" does not exist for ClickHouse database \"events\""]
    );
}
