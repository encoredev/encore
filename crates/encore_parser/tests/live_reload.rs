//! Live reload restarts exactly the services an edit affects (ADR 0005): a
//! service's fingerprint covers its own files plus the transitive import
//! closure of its sources, wherever those files live.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use encore_parser::Database;
use encore_parser::deps::service_closure;
use encore_parser::go_workspace::GoMirror;
use encore_parser::queries::{FileRole, SourceFile, Workspace};
use encore_parser::session::ParseSession;
use encore_parser::testing::executed_queries;
use encore_parser::watch::{EmbedContents, EmbeddedFile, Fingerprints, service_fingerprints};
use salsa::Setter;

/// `root/rel`, `rel` written with `/`, spelled as the platform spells the
/// paths the watcher reports.
fn at(root: &Path, rel: &str) -> PathBuf {
    rel.split('/')
        .fold(root.to_path_buf(), |path, part| path.join(part))
}

/// Writes `contents` at `root/rel`, creating parent directories.
fn write(root: &Path, rel: &str, contents: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

/// A service config for `name` in `lang`.
fn service(name: &str, lang: &str) -> String {
    format!(r#"{{ "name": "{name}", "lang": "{lang}" }}"#)
}

/// A `name -> hash` view of the per-service fingerprints.
fn fp_map(fps: &Fingerprints) -> HashMap<String, u64> {
    fps.entries
        .iter()
        .map(|f| (f.service.clone(), f.hash))
        .collect()
}

/// A Go app with two services and a shared library tree:
///
/// - `users` imports `lib/auth`, which imports `lib/crypto`;
/// - `billing` imports nothing;
/// - `lib/unused` is imported by no one.
fn go_app() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "go.mod", "module example.com/app\n\ngo 1.22\n");
    write(root, "users/encore.service.json", &service("users", "go"));
    write(
        root,
        "users/users.go",
        "package users\n\nimport \"example.com/app/lib/auth\"\n\nfunc Login() bool { return auth.Check() }\n",
    );
    write(
        root,
        "billing/encore.service.json",
        &service("billing", "go"),
    );
    write(
        root,
        "billing/billing.go",
        "package billing\n\nfunc Charge() int { return 1 }\n",
    );
    write(
        root,
        "lib/auth/auth.go",
        "package auth\n\nimport \"example.com/app/lib/crypto\"\n\nfunc Check() bool { return crypto.Verify() }\n",
    );
    write(
        root,
        "lib/crypto/crypto.go",
        "package crypto\n\nfunc Verify() bool { return true }\n",
    );
    write(
        root,
        "lib/unused/unused.go",
        "package unused\n\nfunc Nothing() {}\n",
    );
    dir
}

/// Edits `rel` under `root` and returns the fingerprints before and after.
fn edit(
    session: &mut ParseSession,
    root: &Path,
    rel: &str,
    contents: &str,
) -> (HashMap<String, u64>, HashMap<String, u64>) {
    let before = fp_map(&session.output().fingerprints);
    write(root, rel, contents);
    session.apply_changes(&[at(root, rel)]);
    (before, fp_map(&session.output().fingerprints))
}

#[test]
fn editing_an_imported_package_restarts_only_its_importers() {
    let dir = go_app();
    let root = dir.path();
    let mut session = ParseSession::seed(root.to_path_buf());

    let (before, after) = edit(
        &mut session,
        root,
        "lib/auth/auth.go",
        "package auth\n\nimport \"example.com/app/lib/crypto\"\n\nfunc Check() bool { return !crypto.Verify() }\n",
    );
    assert_ne!(before["users"], after["users"], "users imports lib/auth");
    assert_eq!(before["billing"], after["billing"], "billing does not");
}

#[test]
fn editing_a_transitive_import_restarts_the_importer() {
    let dir = go_app();
    let root = dir.path();
    let mut session = ParseSession::seed(root.to_path_buf());

    let (before, after) = edit(
        &mut session,
        root,
        "lib/crypto/crypto.go",
        "package crypto\n\nfunc Verify() bool { return false }\n",
    );
    assert_ne!(
        before["users"], after["users"],
        "users reaches lib/crypto via lib/auth"
    );
    assert_eq!(before["billing"], after["billing"]);
}

#[test]
fn editing_a_package_no_service_imports_restarts_nothing() {
    let dir = go_app();
    let root = dir.path();
    let mut session = ParseSession::seed(root.to_path_buf());

    let (before, after) = edit(
        &mut session,
        root,
        "lib/unused/unused.go",
        "package unused\n\nfunc Nothing() { println() }\n",
    );
    assert_eq!(before, after, "no service is compiled from lib/unused");
}

#[test]
fn a_new_import_edge_is_followed() {
    let dir = go_app();
    let root = dir.path();
    // The dependency walk visits this sibling first. A new import in
    // billing.go still changes the whole package's dependencies.
    write(root, "billing/other.go", "package billing\n");
    let mut session = ParseSession::seed(root.to_path_buf());

    // billing starts importing lib/unused…
    edit(
        &mut session,
        root,
        "billing/billing.go",
        "package billing\n\nimport \"example.com/app/lib/unused\"\n\nfunc Charge() int { unused.Nothing(); return 1 }\n",
    );
    // …so an edit there now restarts billing, and still not users.
    let (before, after) = edit(
        &mut session,
        root,
        "lib/unused/unused.go",
        "package unused\n\nfunc Nothing() { println() }\n",
    );
    assert_ne!(before["billing"], after["billing"]);
    assert_eq!(before["users"], after["users"]);
}

/// Attribution is by closure, not by directory: a service that imports a
/// package under another service's root restarts when that package changes.
#[test]
fn importing_another_services_package_follows_it() {
    let dir = go_app();
    let root = dir.path();
    write(
        root,
        "users/users.go",
        "package users\n\nimport \"example.com/app/billing\"\n\nfunc Login() bool { return billing.Charge() > 0 }\n",
    );
    let mut session = ParseSession::seed(root.to_path_buf());

    let (before, after) = edit(
        &mut session,
        root,
        "billing/billing.go",
        "package billing\n\nfunc Charge() int { return 2 }\n",
    );
    assert_ne!(before["billing"], after["billing"], "billing's own file");
    assert_ne!(before["users"], after["users"], "users imports billing");
}

/// `go.mod` pins every dependency version, so it is part of every Go
/// service's closure.
#[test]
fn editing_go_mod_restarts_every_service_in_the_module() {
    let dir = go_app();
    let root = dir.path();
    let mut session = ParseSession::seed(root.to_path_buf());

    let (before, after) = edit(
        &mut session,
        root,
        "go.mod",
        "module example.com/app\n\ngo 1.23\n",
    );
    assert_ne!(before["users"], after["users"]);
    assert_ne!(before["billing"], after["billing"]);
}

/// A file whose imports cannot be known keeps the conservative rule — here,
/// Go outside any module, where import paths mean nothing: every file outside
/// a service counts for its service.
#[test]
fn unknowable_edges_fall_back_to_restarting_on_shared_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "loose/encore.service.json", &service("loose", "go"));
    write(root, "loose/main.go", "package main\n\nfunc main() {}\n");
    write(root, "shared/util.go", "package shared\n\nfunc Util() {}\n");
    let mut session = ParseSession::seed(root.to_path_buf());

    let (before, after) = edit(
        &mut session,
        root,
        "shared/util.go",
        "package shared\n\nfunc Util() { println() }\n",
    );
    assert_ne!(
        before["loose"], after["loose"],
        "no go.mod: the edges are unknown"
    );
}

/// A Cargo workspace: `worker` (a service) depends on `lib` by path; `other`
/// is a package no one depends on.
fn rust_app() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "Cargo.toml",
        "[workspace]\nmembers = [\"worker\", \"lib\", \"other\"]\n",
    );
    write(
        root,
        "worker/encore.service.json",
        &service("worker", "rust"),
    );
    write(
        root,
        "worker/Cargo.toml",
        "[package]\nname = \"worker\"\nversion = \"0.1.0\"\n\n[dependencies]\nlib = { path = \"../lib\" }\n",
    );
    write(
        root,
        "worker/src/main.rs",
        "mod util;\n\nfn main() {\n    lib::f();\n    util::g();\n}\n",
    );
    write(root, "worker/src/util.rs", "pub fn g() {}\n");
    write(
        root,
        "lib/Cargo.toml",
        "[package]\nname = \"lib\"\nversion = \"0.1.0\"\n",
    );
    write(root, "lib/src/lib.rs", "pub mod inner;\n\npub fn f() {}\n");
    write(root, "lib/src/inner.rs", "pub fn h() {}\n");
    write(
        root,
        "other/Cargo.toml",
        "[package]\nname = \"other\"\nversion = \"0.1.0\"\n",
    );
    write(root, "other/src/lib.rs", "pub fn o() {}\n");
    dir
}

#[test]
fn rust_dependencies_are_expanded_once_per_package() {
    let dir = rust_app();
    let session = ParseSession::seed(dir.path().to_path_buf());
    let mut db = Database::with_event_log();
    let ws = encore_parser::build_workspace(&mut db, session.files_by_id());
    let config = *ws
        .files(&db)
        .iter()
        .find(|f| f.role(&db) == FileRole::EncoreService)
        .unwrap();

    db.take_events();
    let closure = service_closure(&db, ws, config).as_ref().unwrap();
    let mut paths: Vec<_> = closure.iter().map(|f| Path::new(f.path(&db))).collect();
    paths.sort();
    assert_eq!(
        paths,
        [
            "lib/Cargo.toml",
            "lib/src/inner.rs",
            "lib/src/lib.rs",
            "worker/Cargo.toml",
            "worker/src/main.rs",
            "worker/src/util.rs",
        ]
        .map(|p| at(dir.path(), p))
    );
    let ran = executed_queries(&db, &db.take_events());
    assert_eq!(ran.iter().filter(|q| *q == "rs_direct_deps").count(), 2);
}

#[test]
fn rust_services_restart_on_their_packages_and_path_dependencies() {
    let dir = rust_app();
    let root = dir.path();
    let mut session = ParseSession::seed(root.to_path_buf());

    for (file, contents) in [
        ("lib/src/inner.rs", "pub fn h() { }\n"),
        ("lib/src/lib.rs", "pub mod inner;\n\npub fn f() { }\n"),
        (
            "lib/Cargo.toml",
            "[package]\nname = \"lib\"\nversion = \"0.2.0\"\n",
        ),
    ] {
        let (before, after) = edit(&mut session, root, file, contents);
        assert_ne!(
            before["worker"], after["worker"],
            "worker is compiled from {file}"
        );
    }
    let (before, after) = edit(&mut session, root, "other/src/lib.rs", "pub fn o() { }\n");
    assert_eq!(before, after, "no service depends on other");
}

/// A Python app: `worker` imports `shared.util` (through the project root),
/// `helpers` (beside it, in its service root), and `shared.lazy` inside a
/// function; `shared/unused.py` is imported by no one.
fn py_app() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "pyproject.toml", "[project]\nname = \"app\"\n");
    write(
        root,
        "worker/encore.service.json",
        &service("worker", "python"),
    );
    write(
        root,
        "worker/main.py",
        "from shared.util import helper\nimport helpers\n\n\ndef run():\n    import shared.lazy\n    return helper(), helpers.x, shared.lazy.y\n",
    );
    write(root, "worker/helpers.py", "x = 1\n");
    write(
        root,
        "other/encore.service.json",
        &service("other", "python"),
    );
    write(root, "other/main.py", "print(1)\n");
    write(root, "shared/__init__.py", "");
    write(root, "shared/util.py", "def helper():\n    return 1\n");
    write(root, "shared/lazy.py", "y = 1\n");
    write(root, "shared/unused.py", "z = 1\n");
    dir
}

#[test]
fn python_services_restart_on_exactly_what_they_import() {
    let dir = py_app();
    let root = dir.path();
    let mut session = ParseSession::seed(root.to_path_buf());

    for (file, contents) in [
        ("shared/util.py", "def helper():\n    return 2\n"),
        ("shared/__init__.py", "VERSION = 1\n"),
        ("shared/lazy.py", "y = 2\n"),
        (
            "pyproject.toml",
            "[project]\nname = \"app\"\nversion = \"1\"\n",
        ),
    ] {
        let (before, after) = edit(&mut session, root, file, contents);
        assert_ne!(
            before["worker"], after["worker"],
            "worker is compiled from {file}"
        );
    }
    let (before, after) = edit(
        &mut session,
        root,
        "shared/util.py",
        "def helper():\n    return 3\n",
    );
    assert_eq!(
        before["other"], after["other"],
        "other imports nothing from shared"
    );

    let (before, after) = edit(&mut session, root, "shared/unused.py", "z = 2\n");
    assert_eq!(before, after, "no service imports shared/unused.py");
}

#[test]
fn python_imports_follow_modules_and_packages_added_after_seed() {
    let dir = py_app();
    let root = dir.path();
    write(root, "worker/main.py", "import shared.widgets\n");
    let mut session = ParseSession::seed(root.to_path_buf());
    let initial = fp_map(&session.output().fingerprints);

    for path in ["shared/widgets.py", "shared/widgets/__init__.py"] {
        let (_, added) = edit(&mut session, root, path, "x = 1\n");
        assert_ne!(initial["worker"], added["worker"], "{path}");
        assert_eq!(initial["other"], added["other"]);

        fs::remove_file(at(root, path)).unwrap();
        assert!(session.apply_changes(&[at(root, path)]));
        assert_eq!(initial, fp_map(&session.output().fingerprints));
    }
}

#[test]
fn python_imports_prefer_the_service_then_ancestor_projects() {
    let dir = py_app();
    let root = dir.path();
    write(
        root,
        "worker/main.py",
        "import helpers\nimport util\nimport extra\n",
    );
    // worker/helpers.py wins over helpers.py. The app root wins over a
    // sibling's deeper src/ root for util, but only that root has extra.
    write(root, "helpers.py", "x = 1\n");
    write(root, "util.py", "x = 1\n");
    write(root, "lib/pyproject.toml", "[project]\nname = \"lib\"\n");
    write(root, "lib/src/util.py", "x = 1\n");
    write(root, "lib/src/extra.py", "x = 1\n");
    let mut session = ParseSession::seed(root.to_path_buf());

    for path in ["helpers.py", "lib/src/util.py"] {
        let (before, after) = edit(&mut session, root, path, "x = 2\n");
        assert_eq!(before, after, "{path} is shadowed");
    }
    for path in ["util.py", "lib/src/extra.py"] {
        let (before, after) = edit(&mut session, root, path, "x = 2\n");
        assert_ne!(before["worker"], after["worker"], "{path}");
        assert_eq!(before["other"], after["other"]);
    }
}

/// A TypeScript app: `web` imports `../shared/util` relatively, `@lib/db`
/// through tsconfig `paths`, the workspace package `@acme/common` by name, and
/// `./lazy` dynamically; `shared/unused.ts` is imported by no one.
fn ts_app() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "package.json",
        r#"{ "name": "app", "private": true }"#,
    );
    write(
        root,
        "tsconfig.json",
        r#"{ "compilerOptions": { "baseUrl": ".", "paths": { "@lib/*": ["lib/*"] } } }"#,
    );
    write(
        root,
        "web/encore.service.json",
        &service("web", "typescript"),
    );
    write(
        root,
        "web/api.ts",
        "import { util } from \"../shared/util\";\n\
         import { db } from \"@lib/db\";\n\
         import { common } from \"@acme/common\";\n\
         export async function handler() {\n\
           const lazy = await import(\"./lazy\");\n\
           return [util, db, common, lazy];\n\
         }\n",
    );
    write(root, "web/lazy.ts", "export const lazy = 1;\n");
    write(
        root,
        "admin/encore.service.json",
        &service("admin", "typescript"),
    );
    write(root, "admin/api.ts", "export const admin = 1;\n");
    write(root, "shared/util.ts", "export const util = 1;\n");
    write(root, "shared/unused.ts", "export const unused = 1;\n");
    write(root, "lib/db.ts", "export const db = 1;\n");
    write(
        root,
        "packages/common/package.json",
        r#"{ "name": "@acme/common", "exports": { ".": { "types": "./dist/index.d.ts" } } }"#,
    );
    write(
        root,
        "packages/common/src/index.ts",
        "export const common = 1;\n",
    );
    dir
}

#[test]
fn services_track_imports_even_from_a_frontend() {
    let dir = ts_app();
    let root = dir.path();
    // Frontend sources are skipped when attributing files to services, but
    // an explicit import still makes the source part of that service's build.
    write(
        root,
        "ui/encore.frontend.json",
        r#"{ "name": "ui", "lang": "typescript" }"#,
    );
    write(root, "ui/theme.ts", "export const color = 1;\n");
    write(
        root,
        "worker/encore.service.json",
        &service("worker", "typescript"),
    );
    for path in ["web/theme.ts", "worker/theme.ts"] {
        write(root, path, "export { color } from \"../ui/theme\";\n");
    }
    let mut session = ParseSession::seed(root.to_path_buf());
    let (before, after) = edit(
        &mut session,
        root,
        "ui/theme.ts",
        "export const color = 2;\n",
    );
    assert_ne!(before["web"], after["web"]);
    assert_ne!(before["worker"], after["worker"]);
    assert_eq!(before["admin"], after["admin"]);

    edit(
        &mut session,
        root,
        "web/theme.ts",
        "export const color = 0;\n",
    );
    let (before, after) = edit(
        &mut session,
        root,
        "ui/theme.ts",
        "export const color = 3;\n",
    );
    assert_eq!(before["web"], after["web"]);
    assert_ne!(before["worker"], after["worker"]);
    assert_eq!(before["admin"], after["admin"]);
}

#[test]
fn typescript_services_restart_on_exactly_what_they_import() {
    let dir = ts_app();
    let root = dir.path();
    let mut session = ParseSession::seed(root.to_path_buf());

    for (file, contents) in [
        ("shared/util.ts", "export const util = 2;\n"),
        ("lib/db.ts", "export const db = 2;\n"),
        ("packages/common/src/index.ts", "export const common = 2;\n"),
        ("web/lazy.ts", "export const lazy = 2;\n"),
    ] {
        let (before, after) = edit(&mut session, root, file, contents);
        assert_ne!(before["web"], after["web"], "web imports {file}");
        assert_eq!(
            before["admin"], after["admin"],
            "admin does not import {file}"
        );
    }

    let (before, after) = edit(
        &mut session,
        root,
        "shared/unused.ts",
        "export const unused = 2;\n",
    );
    assert_eq!(before, after, "no service imports shared/unused.ts");
}

#[test]
fn typescript_unresolved_entries_share_one_scan_per_package() {
    use encore_parser::deps::direct_deps;
    use encore_parser::{FileInput, build_workspace};

    let mut db = Database::with_event_log();
    let ts = |path, text| FileInput::new(path, text, FileRole::TypeScript);
    let ws = build_workspace(
        &mut db,
        vec![
            ts("/app/web/api.ts", "import '@acme/common';"),
            ts("/app/web/page.ts", "import '@acme/common/widget';"),
            FileInput::new(
                "/app/common/package.json",
                r#"{ "name": "@acme/common", "main": "./dist/bundle.js" }"#,
                FileRole::PackageJson,
            ),
            ts("/app/common/src/a.ts", "export const a = 1;"),
            ts("/app/common/src/b.ts", "export const b = 2;"),
            ts("/app/common-extra/other.ts", "export {};"),
        ],
    );
    let files = ws.files(&db);
    db.take_events();
    for &importer in &files[..2] {
        let paths: Vec<_> = direct_deps(&db, ws, importer)
            .unwrap()
            .iter()
            .map(|file| file.path(&db).as_str())
            .collect();
        assert_eq!(paths, ["/app/common/src/a.ts", "/app/common/src/b.ts"]);
    }
    let ran = executed_queries(&db, &db.take_events());
    assert_eq!(
        ran.iter()
            .filter(|q| *q == "workspace_package_sources")
            .count(),
        1
    );
}

#[test]
fn typescript_fallback_tracks_new_sources_until_the_entry_resolves() {
    let dir = ts_app();
    let root = dir.path();
    let entry = "packages/common/src/index.ts";
    fs::remove_file(at(root, entry)).unwrap();
    let mut session = ParseSession::seed(root.to_path_buf());

    let helper = "packages/common/src/helper.ts";
    let (before, after) = edit(&mut session, root, helper, "export const helper = 1;");
    assert_ne!(before["web"], after["web"]);
    assert_eq!(before["admin"], after["admin"]);

    // Once the entry exists, only files reachable from it should restart web.
    edit(&mut session, root, entry, "export const common = 1;");
    let (before, after) = edit(&mut session, root, helper, "export const helper = 2;");
    assert_eq!(before, after);
}

/// A `package.json` or `tsconfig.json` is a build input of the code it
/// governs, and editing one re-resolves imports.
#[test]
fn typescript_config_edits_restart_and_re_resolve() {
    let dir = ts_app();
    let root = dir.path();
    let mut session = ParseSession::seed(root.to_path_buf());

    let (before, after) = edit(
        &mut session,
        root,
        "package.json",
        r#"{ "name": "app", "private": true, "type": "module" }"#,
    );
    assert_ne!(before["web"], after["web"]);
    assert_ne!(before["admin"], after["admin"]);

    // Re-point `@lib/*`: web now compiles against shared/, not lib/.
    edit(
        &mut session,
        root,
        "tsconfig.json",
        r#"{ "compilerOptions": { "baseUrl": ".", "paths": { "@lib/*": ["shared/*"] } } }"#,
    );
    write(root, "shared/db.ts", "export const db = 3;\n");
    session.apply_changes(&[at(root, "shared/db.ts")]);
    let (before, after) = edit(&mut session, root, "lib/db.ts", "export const db = 4;\n");
    assert_eq!(
        before["web"], after["web"],
        "lib/db.ts is no longer imported"
    );
    let (before, after) = edit(&mut session, root, "shared/db.ts", "export const db = 5;\n");
    assert_ne!(before["web"], after["web"], "shared/db.ts is");
}

#[test]
fn services_share_one_source_scan_and_follow_a_rename() {
    use encore_parser::{FileInput, build_workspace};

    let mut db = Database::with_event_log();
    let config = |name| {
        FileInput::new(
            format!("/app/{name}/encore.service.json"),
            service(name, "typescript"),
            FileRole::EncoreService,
        )
    };
    let ws = build_workspace(
        &mut db,
        vec![
            config("web"),
            config("admin"),
            FileInput::new("/app/web/api.ts", "export {};", FileRole::TypeScript),
            FileInput::new("/app/admin/api.ts", "export {};", FileRole::TypeScript),
            FileInput::new("/app/web/script.py", "x = 1", FileRole::Python),
        ],
    );
    let web = ws.files(&db)[0];
    let admin = ws.files(&db)[1];
    let sources = |db: &Database, config| {
        service_closure(db, ws, config)
            .as_ref()
            .unwrap()
            .iter()
            .map(|file| file.path(db).clone())
            .collect::<Vec<_>>()
    };
    db.take_events();
    assert_eq!(sources(&db, web), ["/app/web/api.ts"]);
    assert_eq!(sources(&db, admin), ["/app/admin/api.ts"]);
    let ran = executed_queries(&db, &db.take_events());
    assert_eq!(ran.iter().filter(|q| *q == "service_sources").count(), 1);

    // The paths stay the same, but the service now looks up its files by a new name.
    web.set_text(&mut db).to(service("store", "typescript"));
    assert_eq!(sources(&db, web), ["/app/web/api.ts"]);
    assert_eq!(sources(&db, admin), ["/app/admin/api.ts"]);
}

#[test]
fn go_dependencies_are_expanded_once_per_package() {
    use encore_parser::{FileInput, build_workspace};

    let mut db = Database::with_event_log();
    let ws = build_workspace(
        &mut db,
        vec![
            FileInput::encore_service("/app/users/encore.service.json", service("users", "go")),
            FileInput::new("/app/go.mod", "module example.com/app\n", FileRole::GoMod),
            FileInput::go(
                "/app/users/a.go",
                "package users\nimport _ \"example.com/app/auth\"\n",
            ),
            FileInput::go("/app/users/b.go", "package users\n"),
            FileInput::go(
                "/app/auth/a.go",
                "package auth\nimport _ \"example.com/app/keys\"\n",
            ),
            FileInput::go("/app/auth/b.go", "package auth\n"),
            FileInput::go("/app/keys/keys.go", "package keys\n"),
        ],
    );
    let files = ws.files(&db);
    db.take_events();
    let closure = service_closure(&db, ws, files[0]).as_ref().unwrap();
    assert_eq!(
        closure.iter().map(|f| f.file_id(&db)).collect::<Vec<_>>(),
        [1, 2, 3, 4, 5, 6]
    );
    let ran = executed_queries(&db, &db.take_events());
    assert_eq!(ran.iter().filter(|q| *q == "go_direct_deps").count(), 3);
}

/// A body edit leaves every import edge unchanged, so no closure query
/// re-runs — only the file hash feeding the fingerprint.
#[test]
fn a_body_edit_re_runs_no_closure_query() {
    let mut db = Database::with_event_log();
    let file = |db: &Database, path: &str, text: &str, role: FileRole, id: u32| {
        SourceFile::new(db, path.to_string(), text.to_string(), role, id)
    };
    let auth_src = "package auth\n\nfunc Check() bool { return true }\n";
    let files = vec![
        file(
            &db,
            "/app/go.mod",
            "module example.com/app\n\ngo 1.22\n",
            FileRole::GoMod,
            0,
        ),
        file(
            &db,
            "/app/users/encore.service.json",
            &service("users", "go"),
            FileRole::EncoreService,
            1,
        ),
        file(
            &db,
            "/app/users/users.go",
            "package users\n\nimport \"example.com/app/lib/auth\"\n\nfunc Login() bool { return auth.Check() }\n",
            FileRole::Go,
            2,
        ),
        file(&db, "/app/lib/auth/auth.go", auth_src, FileRole::Go, 3),
    ];
    let auth = files[3];
    let config = files[1];
    let mut mirror = GoMirror::new(&mut db, &files, Default::default());
    let ws = Workspace::new(&db, files, Some(mirror.ws));
    let embeds = EmbedContents::new(&db, Vec::new());

    let closure = |db: &Database, ws: Workspace| -> Vec<String> {
        service_closure(db, ws, config)
            .as_ref()
            .expect("go closures are tracked")
            .iter()
            .map(|f| f.path(db).clone())
            .collect()
    };
    assert_eq!(
        closure(&db, ws),
        vec![
            "/app/go.mod",
            "/app/users/users.go",
            "/app/lib/auth/auth.go"
        ],
    );
    let _ = service_fingerprints(&db, ws, embeds);
    db.take_events();

    let edited = auth_src.replace("true", "false");
    mirror.set_text(&mut db, "/app/lib/auth/auth.go", &edited);
    auth.set_text(&mut db).to(edited);
    let _ = service_fingerprints(&db, ws, embeds);
    let ran = executed_queries(&db, &db.take_events());

    assert!(ran.iter().any(|q| q == "file_hash"), "{ran:?}");
    assert!(ran.iter().any(|q| q == "service_fingerprints"), "{ran:?}");
    for q in [
        "fingerprint_files",
        "service_sources",
        "service_closure",
        "go_direct_deps",
        "package_imports",
    ] {
        assert!(!ran.iter().any(|r| r == q), "{q} must not re-run: {ran:?}");
    }
}

/// Whether the session's watch set holds a file ending in `suffix`.
fn watches(session: &ParseSession, suffix: &str) -> bool {
    session
        .output()
        .watch_set
        .files
        .iter()
        .any(|f| Path::new(f).ends_with(suffix))
}

/// An app at `root/app` whose `users` service imports `example.com/lib`, a
/// module outside the app at `root/lib`.
fn app_with_lib(app_go_mod: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "app/go.mod", app_go_mod);
    write(
        root,
        "app/users/encore.service.json",
        &service("users", "go"),
    );
    write(
        root,
        "app/users/users.go",
        "package users\n\nimport \"example.com/lib\"\n\nfunc Login() bool { return lib.Check() }\n",
    );
    write(root, "lib/go.mod", "module example.com/lib\n\ngo 1.22\n");
    write(
        root,
        "lib/lib.go",
        "package lib\n\nfunc Check() bool { return true }\n",
    );
    // Not Go: a local module contributes only its Go sources and go.mod.
    write(root, "lib/tool.ts", "export const x = 1;\n");
    dir
}

#[test]
fn a_locally_replaced_module_is_parsed_watched_and_followed() {
    let dir = app_with_lib(
        "module example.com/app\n\ngo 1.22\n\nrequire example.com/lib v0.0.0\n\nreplace example.com/lib => ../lib\n",
    );
    let root = dir.path();
    let mut session = ParseSession::seed(root.join("app"));

    assert!(watches(&session, "lib/lib.go"));
    assert!(!watches(&session, "lib/tool.ts"), "only Go files join");
    assert_eq!(session.watch_filter().roots(), [root.join("lib")]);

    let (before, after) = edit(
        &mut session,
        root,
        "lib/lib.go",
        "package lib\n\nfunc Check() bool { return false }\n",
    );
    assert_ne!(
        before["users"], after["users"],
        "users is compiled from lib"
    );

    // A new non-Go file there stays out, as the walk would have left it.
    write(root, "lib/more.ts", "export const y = 1;\n");
    session.apply_changes(&[at(root, "lib/more.ts")]);
    assert!(!watches(&session, "lib/more.ts"));
}

#[test]
fn go_in_a_directory_go_ignores_in_a_local_module_is_neither_parsed_nor_watched() {
    let dir = app_with_lib(
        "module example.com/app\n\ngo 1.22\n\nrequire example.com/lib v0.0.0\n\nreplace example.com/lib => ../lib\n",
    );
    let root = dir.path();
    // Not Go a parse could take: it would be reported if it were parsed.
    write(root, "lib/testdata/x.go", "package (\n");
    let mut session = ParseSession::seed(root.join("app"));
    assert!(watches(&session, "lib/lib.go"));
    assert!(!watches(&session, "lib/testdata/x.go"));

    // Neither an edit there nor a new file in a directory Go ignores wakes the
    // watcher, nor joins the workspace when the session is told of it.
    let filter = session.watch_filter();
    assert!(!filter.should_reload(&root.join("lib/testdata/x.go")));
    assert!(!filter.should_reload(&root.join("lib/_old/old.go")));
    assert!(!filter.should_reload(&root.join("lib/.hidden/h.go")));
    assert!(filter.should_reload(&root.join("lib/lib.go")));
    assert!(filter.should_reload(&root.join("lib/more.go")));

    let (before, after) = edit(&mut session, root, "lib/testdata/y.go", "package (\n");
    assert!(!watches(&session, "lib/testdata/y.go"));
    assert_eq!(before, after);
}

#[test]
fn a_go_work_module_joins_only_once_imported() {
    let dir = app_with_lib("module example.com/app\n\ngo 1.22\n");
    let root = dir.path();
    write(
        root,
        "go.work",
        "go 1.22\n\nuse (\n\t./app\n\t./lib\n\t./other\n)\n",
    );
    write(
        root,
        "other/go.mod",
        "module example.com/other\n\ngo 1.22\n",
    );
    write(root, "other/other.go", "package other\n\nfunc Other() {}\n");
    let mut session = ParseSession::seed(root.join("app"));

    assert!(watches(&session, "lib/lib.go"), "users imports lib");
    assert!(
        !watches(&session, "other/other.go"),
        "nothing imports other"
    );
    assert!(watches(&session, "go.work"), "the go.work is watched");

    // Importing it brings it in.
    edit(
        &mut session,
        root,
        "app/users/users.go",
        "package users\n\nimport (\n\t\"example.com/lib\"\n\t\"example.com/other\"\n)\n\nfunc Login() bool { other.Other(); return lib.Check() }\n",
    );
    assert!(watches(&session, "other/other.go"));
    let (before, after) = edit(
        &mut session,
        root,
        "other/other.go",
        "package other\n\nfunc Other() { println() }\n",
    );
    assert_ne!(before["users"], after["users"]);
}

#[test]
fn dropping_a_replace_drops_the_module() {
    let with = "module example.com/app\n\ngo 1.22\n\nrequire example.com/lib v0.0.0\n\nreplace example.com/lib => ../lib\n";
    let dir = app_with_lib(with);
    let root = dir.path();
    let mut session = ParseSession::seed(root.join("app"));
    assert!(watches(&session, "lib/lib.go"));

    edit(
        &mut session,
        root,
        "app/go.mod",
        "module example.com/app\n\ngo 1.22\n",
    );
    assert!(!watches(&session, "lib/lib.go"));
    assert!(session.watch_filter().roots().is_empty());
}

/// A local module whose path is a prefix of Encore's SDK's does not provide
/// the SDK's packages, so importing the SDK does not bring it in: Go puts an
/// import in the module with the longest path it is in.
#[test]
fn a_local_module_under_a_prefix_of_the_sdks_path_is_not_the_sdk() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "app/go.mod",
        "module example.com/app\n\ngo 1.22\n\n\
         require sdk.encore.dev/v2 v2.0.0\n\n\
         replace sdk.encore.dev => ../legacy-sdk\n",
    );
    write(
        root,
        "app/orders/encore.service.json",
        &service("orders", "go"),
    );
    write(
        root,
        "app/orders/orders.go",
        "package orders\n\nimport \"sdk.encore.dev/v2/config\"\n\nvar _ = config.Load\n",
    );
    write(
        root,
        "legacy-sdk/go.mod",
        "module sdk.encore.dev\n\ngo 1.22\n",
    );
    write(
        root,
        "legacy-sdk/legacy.go",
        "package sdk\n\nfunc Old() {}\n",
    );

    let session = ParseSession::seed(root.join("app"));
    assert!(
        !watches(&session, "legacy-sdk/legacy.go"),
        "nothing imports the legacy module"
    );
}

/// A checkout's or a bundle's build points the app at Encore's SDKs' local
/// sources; their code is still not the app's.
#[test]
fn encores_own_sdks_at_a_local_path_are_not_the_apps() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "app/go.mod",
        "module example.com/app\n\ngo 1.22\n\n\
         require (\n\tframework.encore.dev/v2 v2.0.0\n\tsdk.encore.dev/v2 v2.0.0\n)\n\n\
         replace (\n\tframework.encore.dev/v2 => ../sdk/go-api\n\tsdk.encore.dev/v2 => ../sdk/go\n)\n",
    );
    write(
        root,
        "app/users/encore.service.json",
        &service("users", "go"),
    );
    write(
        root,
        "app/users/users.go",
        "package users\n\nimport (\n\t\"framework.encore.dev/v2/api\"\n\t\"sdk.encore.dev/v2/config\"\n)\n\n\
         var _ = api.Listen\nvar _ = config.Load\n",
    );
    write(
        root,
        "sdk/go/go.mod",
        "module sdk.encore.dev/v2\n\ngo 1.22\n",
    );
    write(
        root,
        "sdk/go/config/config.go",
        "package config\n\nfunc Load() {}\n",
    );
    write(
        root,
        "sdk/go-api/go.mod",
        "module framework.encore.dev/v2\n\ngo 1.22\n",
    );
    write(
        root,
        "sdk/go-api/api/listen.go",
        "package api\n\nimport \"os\"\n\nfunc Listen() string { return os.Getenv(\"PORT\") }\n",
    );

    write(
        root,
        "app/package.json",
        r#"{ "name": "app", "dependencies": { "@encore.dev/sdk": "file:../sdk/ts/infra" } }"#,
    );
    write(
        root,
        "app/web/encore.service.json",
        &service("web", "typescript"),
    );
    write(
        root,
        "app/web/api.ts",
        "import { log } from \"@encore.dev/sdk/log\";\nexport const x = log;\n",
    );
    write(
        root,
        "sdk/ts/infra/package.json",
        r#"{ "name": "@encore.dev/sdk" }"#,
    );
    write(
        root,
        "sdk/ts/infra/log/index.ts",
        "export const log = process.env.ENCORE_LOG;\n",
    );

    write(
        root,
        "app/pyproject.toml",
        "[project]\nname = \"app\"\n\n[tool.uv.sources]\nencore-dev = { path = \"../sdk/py/infra\" }\n",
    );
    write(
        root,
        "app/worker/encore.service.json",
        &service("worker", "python"),
    );
    write(root, "app/worker/main.py", "import encore\n");
    write(
        root,
        "sdk/py/infra/pyproject.toml",
        "[project]\nname = \"encore-dev\"\n",
    );
    write(
        root,
        "sdk/py/infra/encore/__init__.py",
        "import os\n\nPORT = os.environ.get(\"PORT\")\n",
    );

    write(
        root,
        "app/billing/encore.service.json",
        &service("billing", "rust"),
    );
    write(
        root,
        "app/billing/Cargo.toml",
        "[package]\nname = \"billing\"\nversion = \"0.1.0\"\n\n\
         [dependencies]\nencore-dev = { path = \"../../sdk/rs/encore\" }\n",
    );
    write(root, "app/billing/src/main.rs", "fn main() {}\n");
    write(
        root,
        "sdk/rs/encore/Cargo.toml",
        "[package]\nname = \"encore-dev\"\nversion = \"0.1.0\"\n",
    );
    write(root, "sdk/rs/encore/src/lib.rs", "pub fn f() {}\n");

    let session = ParseSession::seed(root.join("app"));

    for sdk_file in [
        "sdk/go/config/config.go",
        "sdk/go-api/api/listen.go",
        "sdk/ts/infra/log/index.ts",
        "sdk/py/infra/encore/__init__.py",
        "sdk/rs/encore/src/lib.rs",
    ] {
        assert!(!watches(&session, sdk_file), "{sdk_file} is the app's");
    }
    assert!(session.watch_filter().roots().is_empty());
}

#[test]
fn a_file_dependency_outside_the_app_joins_once_imported() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "app/package.json",
        r#"{ "name": "app", "dependencies": { "shared-lib": "file:../shared-lib" } }"#,
    );
    write(
        root,
        "app/web/encore.service.json",
        &service("web", "typescript"),
    );
    write(root, "app/web/api.ts", "export const x = 1;\n");
    write(
        root,
        "shared-lib/package.json",
        r#"{ "name": "shared-lib", "main": "./index.ts" }"#,
    );
    write(root, "shared-lib/index.ts", "export const lib = 1;\n");
    let mut session = ParseSession::seed(root.join("app"));
    assert!(
        !watches(&session, "shared-lib/index.ts"),
        "nothing imports it yet"
    );

    edit(
        &mut session,
        root,
        "app/web/api.ts",
        "import { lib } from \"shared-lib\";\nexport const x = lib;\n",
    );
    assert!(watches(&session, "shared-lib/index.ts"));
    assert_eq!(session.watch_filter().roots(), [root.join("shared-lib")]);
    let (before, after) = edit(
        &mut session,
        root,
        "shared-lib/index.ts",
        "export const lib = 2;\n",
    );
    assert_ne!(before["web"], after["web"]);
}

/// The same directory is reached from two roots. The enclosing npm
/// package contributes its TypeScript and the nested crate its Rust.
#[test]
fn nested_local_modules_each_contribute_their_own_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "app/web/encore.service.json",
        &service("web", "typescript"),
    );
    write(
        root,
        "app/package.json",
        r#"{ "dependencies": { "lib": "file:../lib" } }"#,
    );
    write(
        root,
        "app/web/api.ts",
        "import { x } from 'lib'; export const value = x;\n",
    );
    write(
        root,
        "app/Cargo.toml",
        "[dependencies]\nnative = { path = \"../lib/native\" }\n",
    );
    write(
        root,
        "lib/package.json",
        r#"{ "name": "lib", "main": "./native/index.ts" }"#,
    );
    write(root, "lib/native/index.ts", "export const x = 1;\n");
    write(
        root,
        "lib/native/Cargo.toml",
        "[package]\nname = \"native\"\nversion = \"0.1.0\"\n",
    );
    write(root, "lib/native/src/lib.rs", "pub fn f() {}\n");
    write(root, "lib/native/tests/helper.rs", "fn helper() {}\n");
    write(root, "lib/native/.gitignore", "skipped.ts\n");
    write(root, "lib/native/skipped.ts", "export const skipped = 1;\n");

    let mut session = ParseSession::seed(root.join("app"));
    assert_eq!(session.watch_filter().roots().len(), 2);
    assert!(watches(&session, "lib/native/index.ts"));
    assert!(watches(&session, "lib/native/src/lib.rs"));
    assert!(!watches(&session, "lib/native/tests/helper.rs"));
    assert!(!watches(&session, "lib/native/skipped.ts"));
    assert!(!session.rescan());
}

#[test]
fn an_enclosing_npm_workspace_contributes_the_packages_the_app_imports() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "package.json",
        r#"{ "private": true, "workspaces": ["packages/*", "app"] }"#,
    );
    write(
        root,
        "packages/shared/package.json",
        r#"{ "name": "@acme/shared", "types": "./src/index.ts" }"#,
    );
    write(
        root,
        "packages/shared/src/index.ts",
        "export const shared = 1;\n",
    );
    write(
        root,
        "packages/other/package.json",
        r#"{ "name": "@acme/other" }"#,
    );
    write(root, "packages/other/index.ts", "export const other = 1;\n");
    write(root, "app/package.json", r#"{ "name": "app" }"#);
    write(
        root,
        "app/web/encore.service.json",
        &service("web", "typescript"),
    );
    write(
        root,
        "app/web/api.ts",
        "import { shared } from \"@acme/shared\";\nexport const x = shared;\n",
    );
    let mut session = ParseSession::seed(root.join("app"));

    assert!(watches(&session, "packages/shared/src/index.ts"));
    assert!(
        !watches(&session, "packages/other/index.ts"),
        "the app does not import it"
    );
    let (before, after) = edit(
        &mut session,
        root,
        "packages/shared/src/index.ts",
        "export const shared = 2;\n",
    );
    assert_ne!(before["web"], after["web"]);
}

#[test]
fn a_python_path_dependency_outside_the_app_joins_once_imported() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "app/pyproject.toml",
        "[project]\nname = \"app\"\n\n[tool.uv.sources]\nacme-lib = { path = \"../lib\" }\nacme-util = { path = \"../util\" }\n",
    );
    write(
        root,
        "app/worker/encore.service.json",
        &service("worker", "python"),
    );
    write(root, "app/worker/main.py", "print(1)\n");
    write(
        root,
        "lib/pyproject.toml",
        "[project]\nname = \"acme-lib\"\n",
    );
    write(
        root,
        "lib/src/acme_lib/__init__.py",
        "from .core import f\n",
    );
    write(
        root,
        "lib/src/acme_lib/core.py",
        "from acme_util import value\n\ndef f():\n    return value\n",
    );
    write(
        root,
        "util/pyproject.toml",
        "[project]\nname = \"acme-util\"\n",
    );
    write(root, "util/src/acme_util/__init__.py", "value = 1\n");
    let mut session = ParseSession::seed(root.join("app"));
    assert!(
        !watches(&session, "acme_lib/core.py"),
        "nothing imports it yet"
    );
    assert!(!watches(&session, "acme_util/__init__.py"));

    edit(
        &mut session,
        root,
        "app/worker/main.py",
        "from acme_lib import f\n\nprint(f())\n",
    );
    assert!(watches(&session, "acme_lib/core.py"));
    // The newly adopted library is the only file importing acme_util.
    assert!(watches(&session, "acme_util/__init__.py"));
    let (before, after) = edit(
        &mut session,
        root,
        "lib/src/acme_lib/core.py",
        "from acme_util import value\n\ndef f():\n    return value + 1\n",
    );
    assert_ne!(
        before["worker"], after["worker"],
        "worker imports acme_lib, which imports core"
    );
}

#[test]
fn a_cargo_path_dependency_outside_the_app_joins_and_is_followed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "app/worker/encore.service.json",
        &service("worker", "rust"),
    );
    write(
        root,
        "app/worker/Cargo.toml",
        "[package]\nname = \"worker\"\nversion = \"0.1.0\"\n\n[dependencies]\nshared = { path = \"../../shared\" }\n",
    );
    write(
        root,
        "app/worker/src/main.rs",
        "fn main() {\n    shared::f();\n}\n",
    );
    write(
        root,
        "shared/Cargo.toml",
        "[package]\nname = \"shared\"\nversion = \"0.1.0\"\n",
    );
    write(root, "shared/src/lib.rs", "pub fn f() {}\n");
    write(root, "shared/README.md", "not Rust\n");
    let mut session = ParseSession::seed(root.join("app"));

    assert!(
        watches(&session, "shared/src/lib.rs"),
        "a declared path dependency is compiled in"
    );
    assert_eq!(session.watch_filter().roots(), [root.join("shared")]);
    let (before, after) = edit(&mut session, root, "shared/src/lib.rs", "pub fn f() { }\n");
    assert_ne!(before["worker"], after["worker"]);
}

/// A path dependency is compiled from its library, not from its examples, its
/// integration tests or its benchmarks: those are targets Cargo builds for the
/// package itself, so what they declare is none of the app's.
#[test]
fn a_cargo_path_dependencys_own_targets_do_not_join() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(
        root,
        "app/worker/encore.service.json",
        &service("worker", "rust"),
    );
    write(
        root,
        "app/worker/Cargo.toml",
        "[package]\nname = \"worker\"\nversion = \"0.1.0\"\n\n[dependencies]\nshared = { path = \"../../shared\" }\n",
    );
    write(
        root,
        "app/worker/src/main.rs",
        "fn main() {\n    shared::f();\n}\n",
    );
    write(
        root,
        "shared/Cargo.toml",
        "[package]\nname = \"shared\"\nversion = \"0.1.0\"\n",
    );
    write(root, "shared/src/lib.rs", "pub fn f() {}\n");
    // A module of the library that happens to be called `tests` is the
    // library's.
    write(root, "shared/src/tests/mod.rs", "pub fn g() {}\n");
    for target in ["examples/demo.rs", "tests/it.rs", "benches/speed.rs"] {
        write(root, &format!("shared/{target}"), "fn main() {}\n");
    }
    let mut session = ParseSession::seed(root.join("app"));

    assert!(watches(&session, "shared/src/lib.rs"));
    assert!(watches(&session, "shared/src/tests/mod.rs"));
    for target in ["examples/demo.rs", "tests/it.rs", "benches/speed.rs"] {
        assert!(
            !watches(&session, &format!("shared/{target}")),
            "{target} is not compiled into a dependent"
        );
    }

    // Nor does one that appears later.
    let (before, after) = edit(
        &mut session,
        root,
        "shared/examples/new.rs",
        "fn main() {}\n",
    );
    assert_eq!(before["worker"], after["worker"]);
    assert!(!watches(&session, "shared/examples/new.rs"));
}

/// A Go app whose `web` service embeds `static` and `templates/*.html`, and
/// imports `lib/tmpl`, which embeds `base.html`; `unused` embeds a file no
/// service is compiled from; `dist` is gitignored build output `web` embeds.
fn embed_app() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "go.mod", "module example.com/app\n\ngo 1.22\n");
    write(root, ".gitignore", "dist/\n");
    write(root, "web/encore.service.json", &service("web", "go"));
    write(
        root,
        "web/web.go",
        "package web\n\nimport (\n\t\"embed\"\n\n\t\"example.com/app/lib/tmpl\"\n)\n\n\
         //go:embed static templates/*.html\nvar assets embed.FS\n\n\
         //go:embed dist\nvar frontend embed.FS\n\nvar _ = tmpl.Base\n",
    );
    write(root, "web/static/app.js", "1");
    write(root, "web/static/.env", "SECRET=1");
    write(root, "web/templates/page.html", "<p>");
    write(root, "web/templates/notes.txt", "notes");
    write(root, "web/dist/index.html", "<html>");
    write(root, "api/encore.service.json", &service("api", "go"));
    write(root, "api/api.go", "package api\n\nfunc Ping() {}\n");
    write(
        root,
        "lib/tmpl/tmpl.go",
        "package tmpl\n\nimport _ \"embed\"\n\n//go:embed base.html\nvar Base string\n",
    );
    write(root, "lib/tmpl/base.html", "<base>");
    write(
        root,
        "unused/unused.go",
        "package unused\n\nimport _ \"embed\"\n\n//go:embed data.txt\nvar Data string\n",
    );
    write(root, "unused/data.txt", "data");
    dir
}

#[test]
fn embedded_files_restart_the_services_compiled_from_their_embedder() {
    let dir = embed_app();
    let root = dir.path();
    let mut session = ParseSession::seed(root.to_path_buf());

    for file in [
        "web/static/app.js",
        "web/templates/page.html",
        "lib/tmpl/base.html",
        "web/dist/index.html",
    ] {
        let (before, after) = edit(&mut session, root, file, "changed");
        assert_ne!(before["web"], after["web"], "web embeds {file}");
        assert_eq!(before["api"], after["api"], "api embeds nothing");
    }
    for file in [
        "web/static/.env",
        "web/templates/notes.txt",
        "unused/data.txt",
    ] {
        let (before, after) = edit(&mut session, root, file, "changed");
        assert_eq!(before, after, "{file} is not embedded into any service");
    }
}

#[test]
fn embedded_files_keep_their_order_across_runs_of_the_same_embedder() {
    let dir = embed_app();
    let root = dir.path();
    let mut session = ParseSession::seed(root.to_path_buf());
    let asset = |source: &str, path: &str| EmbeddedFile {
        embedder: at(root, source).to_string_lossy().into_owned(),
        path: at(root, path).to_string_lossy().into_owned(),
        hash: 0,
    };
    let mut files = vec![
        asset("web/web.go", "web/static/a.js"),
        asset("web/web.go", "web/static/b.js"),
        asset("lib/tmpl/tmpl.go", "lib/tmpl/base.html"),
        asset("web/web.go", "web/static/c.js"),
    ];
    let mut fingerprints = |files: &[EmbeddedFile]| {
        session.set_embeds(files.to_vec());
        fp_map(&session.output().fingerprints)
    };
    let initial = fingerprints(&files);
    files[1].hash += 1;
    let changed = fingerprints(&files);
    assert_ne!(initial["web"], changed["web"]);
    assert_eq!(initial["api"], changed["api"]);

    // Combining non-adjacent runs would give the same order in both cases.
    files.swap(2, 3);
    let reordered = fingerprints(&files);
    assert_ne!(changed["web"], reordered["web"]);
    assert_eq!(changed["api"], reordered["api"]);
}

#[test]
fn a_new_file_under_an_embedded_directory_joins_what_is_embedded() {
    let dir = embed_app();
    let root = dir.path();
    let mut session = ParseSession::seed(root.to_path_buf());

    let filter = session.watch_filter();
    assert!(filter.should_reload(&root.join("web/static/new.css")));
    assert!(
        filter.should_reload(&root.join("web/dist/chunk.js")),
        "gitignored, still embedded"
    );
    assert!(!filter.should_reload(&root.join("api/README.md")));

    let (before, after) = edit(&mut session, root, "web/static/new.css", "body {}");
    assert_ne!(before["web"], after["web"]);
}

/// A literal embed pattern starts watching the directory itself when it
/// appears, even if it is empty and no database input changed. A wildcard
/// pattern may already be watching that same directory.
#[test]
fn an_empty_embed_directory_only_changes_the_watch_set_when_new() {
    for (patterns, changed) in [("static", true), ("static static/*", false)] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "web/web.go",
            &format!("package web\nimport \"embed\"\n//go:embed {patterns}\nvar assets embed.FS\n"),
        );
        let mut session = ParseSession::seed(root.to_path_buf());
        let before = session.output().watch_set;
        let assets = root.join("web/static");
        fs::create_dir(&assets).unwrap();
        assert_eq!(
            session.apply_changes(std::slice::from_ref(&assets)),
            changed
        );
        let after = session.output().watch_set;
        assert_eq!(before.files, after.files);
        assert!(after.dirs.iter().any(|d| Path::new(d) == assets));
        assert_eq!(before.dirs != after.dirs, changed);

        fs::remove_dir(&assets).unwrap();
        assert_eq!(session.rescan(), changed);
        assert_eq!(session.output().watch_set, before);
    }
}

#[test]
fn a_package_glob_tracks_new_matches_and_changes_to_the_directive() {
    let dir = embed_app();
    let root = dir.path();
    let mut session = ParseSession::seed(root.to_path_buf());
    let source = |pattern: &str| {
        format!("package web\nimport \"embed\"\n//go:embed {pattern}\nvar pages embed.FS\n")
    };
    edit(&mut session, root, "web/web.go", &source("*.html"));
    let (before, after) = edit(&mut session, root, "web/new.html", "<p>");
    assert_ne!(before["web"], after["web"]);
    assert_eq!(before["api"], after["api"]);

    edit(&mut session, root, "web/web.go", &source("all:*.txt"));
    let (before, after) = edit(&mut session, root, "web/new.html", "<div>");
    assert_eq!(before, after);
    let (before, after) = edit(&mut session, root, "web/new.txt", "hello");
    assert_ne!(before["web"], after["web"]);
    let path = root.join("web/new.txt");
    fs::remove_file(&path).unwrap();
    assert!(session.apply_changes(&[path]));
    assert_eq!(before, fp_map(&session.output().fingerprints));
}

#[test]
fn dropping_a_directive_stops_tracking_its_files() {
    let dir = embed_app();
    let root = dir.path();
    let mut session = ParseSession::seed(root.to_path_buf());

    edit(
        &mut session,
        root,
        "web/web.go",
        "package web\n\nimport \"example.com/app/lib/tmpl\"\n\nvar _ = tmpl.Base\n",
    );
    let (before, after) = edit(&mut session, root, "web/static/app.js", "changed again");
    assert_eq!(before["web"], after["web"], "static is no longer embedded");
    let (before, after) = edit(&mut session, root, "lib/tmpl/base.html", "changed again");
    assert_ne!(before["web"], after["web"], "tmpl still embeds base.html");
}
