//! Filesystem-backed tests for the incremental [`ParseSession`]: a real app
//! tree on disk, edited between calls, asserting that the right things recompute
//! and that `.gitignore` / `.encoreignore` are honored.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use encore_parser::session::ParseSession;
use encore_parser::watch::Fingerprints;

/// Writes a one-service app: an `encore.service.json` and an `api.ts` defining a
/// single bucket named `bucket`.
fn write_service(root: &Path, service: &str, bucket: &str) {
    let dir = root.join(service);
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("encore.service.json"),
        format!(
            r#"{{ "name": "{service}", "lang": "typescript",
                "dev": {{ "cmd": ["true"] }} }}"#
        ),
    )
    .unwrap();
    fs::write(
        dir.join("api.ts"),
        format!(
            "import {{ Bucket }} from \"@encore.dev/sdk/storage/objects\";\n\
             export const {bucket} = new Bucket(\"{bucket}\");\n"
        ),
    )
    .unwrap();
}

/// A `name -> hash` view of the per-service fingerprints, for easy comparison.
fn fp_map(fps: &Fingerprints) -> HashMap<String, u64> {
    fps.entries
        .iter()
        .map(|f| (f.service.clone(), f.hash))
        .collect()
}

#[test]
fn parses_services_and_honors_ignore_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_service(root, "users", "avatars");
    write_service(root, "billing", "invoices");

    // A `.gitignore`-excluded directory whose bucket must not be parsed.
    fs::write(root.join(".gitignore"), "ignored/\n").unwrap();
    let ignored = root.join("ignored");
    fs::create_dir_all(&ignored).unwrap();
    fs::write(
        ignored.join("secret.ts"),
        "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
         export const secret = new Bucket(\"secret\");\n",
    )
    .unwrap();

    // A `.encoreignore`-excluded file (same syntax) that must also be skipped.
    fs::write(root.join(".encoreignore"), "scratch.ts\n").unwrap();
    fs::write(
        root.join("scratch.ts"),
        "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
         export const scratch = new Bucket(\"scratch\");\n",
    )
    .unwrap();

    let session = ParseSession::seed(root.to_path_buf());
    let out = session.output();
    assert_eq!(out.diagnostics, Vec::new(), "unexpected diagnostics");

    // Both services discovered; neither ignored bucket parsed (so 2 resources).
    let services: Vec<&str> = out
        .metadata
        .services
        .iter()
        .map(|s| s.name.as_str())
        .collect();
    assert!(
        services.contains(&"users") && services.contains(&"billing"),
        "{services:?}"
    );
    assert_eq!(
        out.metadata.resources.len(),
        2,
        "ignored buckets must not be parsed"
    );

    // The ignored files are not in the watch set; the real sources are.
    let watched: Vec<&str> = out.watch_set.files.iter().map(|s| s.as_str()).collect();
    assert!(
        watched
            .iter()
            .any(|p| Path::new(p).ends_with("users/api.ts"))
    );
    assert!(
        !watched
            .iter()
            .any(|p| Path::new(p).ends_with("ignored/secret.ts"))
    );
    assert!(!watched.iter().any(|p| p.ends_with("scratch.ts")));
}

/// In one directory an `.encoreignore`'s rules decide before a
/// `.gitignore`'s, for the watch set as for the walk: a file the
/// `.gitignore` ignores and the `.encoreignore` keeps is parsed and watched,
/// every seed.
#[test]
fn an_encoreignore_decides_before_a_gitignore_in_its_directory() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_service(root, "users", "avatars");
    fs::write(root.join(".gitignore"), "kept.ts\n").unwrap();
    fs::write(root.join(".encoreignore"), "!kept.ts\n").unwrap();
    fs::write(
        root.join("kept.ts"),
        "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
         export const kept = new Bucket(\"kept\");\n",
    )
    .unwrap();

    for _ in 0..8 {
        let out = ParseSession::seed(root.to_path_buf()).output();
        assert_eq!(out.metadata.resources.len(), 2, "kept.ts is parsed");
        assert!(
            out.watch_set.files.iter().any(|p| p.ends_with("kept.ts")),
            "kept.ts is watched: {:?}",
            out.watch_set.files
        );
    }
}

#[test]
fn nested_ignore_rules_keep_their_precedence_in_large_trees() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let users = root.join("users");
    fs::create_dir(&users).unwrap();
    fs::write(root.join(".gitignore"), "root.ts\nkept.ts\n").unwrap();
    fs::write(users.join(".encoreignore"), "!kept.ts\n").unwrap();
    fs::write(
        users.join(".gitignore"),
        "kept.ts\nlocal.ts\ncache/\nfile.ts/\n",
    )
    .unwrap();
    fs::write(users.join("file.ts"), "").unwrap();
    fs::write(users.join("kept.ts"), "").unwrap();

    // Exercise both the small scan and the directory index with the same
    // rules. Ignore files in sibling directories must have no say.
    for siblings in [0, 16] {
        for i in 0..siblings {
            let sibling = root.join(format!("users{i}"));
            fs::create_dir(&sibling).unwrap();
            fs::write(sibling.join(".gitignore"), "*.ts\n").unwrap();
        }
        let session = ParseSession::seed(root.to_path_buf());
        let filter = session.watch_filter();
        let watched = session.output().watch_set;
        for file in ["file.ts", "kept.ts"] {
            assert!(
                watched
                    .files
                    .iter()
                    .any(|p| Path::new(p) == users.join(file))
            );
        }
        assert!(filter.should_reload(&users.join("new.ts")));
        assert!(filter.should_reload(&users.join("sub/kept.ts")));
        assert!(!filter.should_reload(&users.join("sub/root.ts")));
        assert!(!filter.should_reload(&users.join("local.ts")));
        assert!(!filter.should_reload(&users.join("cache/new.ts")));
    }
}

/// A service directory moved away as a whole is one event, for the directory,
/// and the service it held is gone; moved back in, it is found again.
#[test]
fn a_service_directory_moved_away_and_back_is_followed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_service(root, "users", "avatars");
    write_service(root, "billing", "invoices");
    let mut session = ParseSession::seed(root.to_path_buf());
    let names = |session: &ParseSession| -> Vec<String> {
        let mut names: Vec<String> = session
            .output()
            .metadata
            .services
            .iter()
            .map(|s| s.name.clone())
            .collect();
        names.sort();
        names
    };
    assert_eq!(names(&session), ["billing", "users"]);

    // Out of the app altogether.
    let away = tempfile::tempdir().unwrap();
    let moved = away.path().join("billing");
    fs::rename(root.join("billing"), &moved).unwrap();
    session.apply_changes(&[root.join("billing")]);
    assert_eq!(names(&session), ["users"]);

    fs::rename(&moved, root.join("billing")).unwrap();
    session.apply_changes(&[root.join("billing")]);
    assert_eq!(names(&session), ["billing", "users"]);
}

#[test]
fn a_removed_ancestor_reloads_only_its_own_subtree() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_service(root, "orders", "invoices");
    let group = root.join("orders/group");
    fs::create_dir_all(group.join("nested")).unwrap();
    fs::write(group.join("nested/items.ts"), "export const item = 1;").unwrap();
    // A sibling whose name shares a byte prefix with the removed directory.
    let sibling = root.join("orders/group-extra.ts");
    fs::write(&sibling, "export const extra = 2;").unwrap();
    let mut session = ParseSession::seed(root.to_path_buf());
    let filter = session.watch_filter();

    fs::remove_dir_all(&group).unwrap();
    assert!(filter.should_reload(&group));
    assert!(!filter.should_reload(&root.join("orders/grou")));
    assert!(session.apply_changes(std::slice::from_ref(&group)));

    let filter = session.watch_filter();
    assert!(!filter.should_reload(&group));
    assert!(filter.should_reload(&sibling));
    let files = session.output().watch_set.files;
    assert!(files.iter().any(|file| Path::new(file) == sibling));
    assert!(!files.iter().any(|file| Path::new(file).starts_with(&group)));
}

#[test]
fn filters_keep_their_own_ignore_rules_and_embedded_files() {
    use encore_parser::watch::EmbeddedFile;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_service(root, "orders", "invoices");
    let mut session = ParseSession::seed(root.to_path_buf());
    let original = session.watch_filter();
    let future = root.join("orders/future.ts");
    let asset = root.join("orders/data.bin");

    // Only the rules change. No file in the workspace matches yet.
    let ignore = root.join(".encoreignore");
    fs::write(&ignore, "future.ts\n").unwrap();
    assert!(session.apply_changes(&[ignore]));
    let ignored = session.watch_filter();
    assert!(!ignored.should_reload(&future));
    assert!(original.should_reload(&future));

    // An embedded file can enter and leave the watch set without changing
    // the workspace file list or the ignore rules.
    session.set_embeds(vec![EmbeddedFile {
        embedder: root.join("orders/api.ts").to_string_lossy().into_owned(),
        path: asset.to_string_lossy().into_owned(),
        hash: 1,
    }]);
    let embedded = session.watch_filter();
    session.set_embeds(Vec::new());
    assert!(!session.watch_filter().should_reload(&asset));
    assert!(embedded.should_reload(&asset));
    assert!(!ignored.should_reload(&asset));
}

#[test]
fn editing_one_service_only_changes_its_fingerprint() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_service(root, "users", "avatars");
    write_service(root, "billing", "invoices");

    let mut session = ParseSession::seed(root.to_path_buf());
    let before = fp_map(&session.output().fingerprints);
    assert_eq!(before.len(), 2);

    // Edit only the `users` service's source.
    let users_api = root.join("users").join("api.ts");
    fs::write(
        &users_api,
        "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
         export const avatars = new Bucket(\"avatars\", { versioned: true });\n",
    )
    .unwrap();
    session.apply_changes(&[users_api]);
    let after = fp_map(&session.output().fingerprints);

    assert_ne!(
        before["users"], after["users"],
        "users fingerprint should change"
    );
    assert_eq!(
        before["billing"], after["billing"],
        "billing fingerprint must be unchanged"
    );
}

#[test]
fn frontend_membership_changes_which_edits_restart_a_service() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_service(root, "orders", "invoices");
    let web = root.join("orders/web");
    fs::create_dir(&web).unwrap();
    let source = web.join("index.ts");
    let config = web.join("encore.frontend.json");
    fs::write(&source, "export const x = 1;").unwrap();
    let mut session = ParseSession::seed(root.to_owned());
    let initial = session.output().fingerprints;

    fs::write(&config, r#"{"name":"web","lang":"typescript"}"#).unwrap();
    assert!(session.apply_changes(std::slice::from_ref(&config)));
    let separate = session.output().fingerprints;
    assert_ne!(initial, separate);
    fs::write(&source, "export const x = 2;").unwrap();
    assert!(session.apply_changes(std::slice::from_ref(&source)));
    assert_eq!(separate, session.output().fingerprints);

    fs::remove_file(&config).unwrap();
    assert!(session.apply_changes(&[config]));
    let together = session.output().fingerprints;
    assert_ne!(separate, together);
    assert_ne!(initial, together);
    fs::write(&source, "export const x = 1;").unwrap();
    assert!(session.apply_changes(&[source]));
    assert_eq!(initial, session.output().fingerprints);
}

/// `encore.app.json` is descriptive: editing it re-parses the app without changing
/// how any service builds or runs, so no fingerprint moves.
#[test]
fn editing_the_manifest_keeps_every_fingerprint() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("encore.app.json"), r#"{ "id": "first" }"#).unwrap();
    write_service(root, "users", "avatars");
    write_service(root, "billing", "invoices");

    let mut session = ParseSession::seed(root.to_path_buf());
    let before = fp_map(&session.output().fingerprints);
    assert_eq!(before.len(), 2);

    let manifest = root.join("encore.app.json");
    fs::write(&manifest, r#"{ "id": "second" }"#).unwrap();
    session.apply_changes(&[manifest]);
    assert_eq!(before, fp_map(&session.output().fingerprints));
}

#[test]
fn adding_a_file_grows_the_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_service(root, "users", "avatars");

    let mut session = ParseSession::seed(root.to_path_buf());
    assert_eq!(session.output().metadata.resources.len(), 1);

    // A new source file with another resource.
    let more = root.join("users").join("more.ts");
    fs::write(
        &more,
        "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
         export const uploads = new Bucket(\"uploads\");\n",
    )
    .unwrap();
    session.apply_changes(std::slice::from_ref(&more));
    assert_eq!(session.output().metadata.resources.len(), 2);

    // Removing it again shrinks the workspace back.
    fs::remove_file(&more).unwrap();
    session.apply_changes(&[more]);
    assert_eq!(session.output().metadata.resources.len(), 1);
}

/// A batch of paths that are as the session last read them changes
/// nothing, and says so: a change the session was told of and the watcher
/// then reports, or a file saved unchanged. One that does change, says that.
#[test]
fn a_change_taken_in_again_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_service(root, "users", "avatars");
    let mut session = ParseSession::seed(root.to_path_buf());

    write_service(root, "orders", "receipts");
    let orders = root.join("orders");
    let changed = [
        orders.clone(),
        orders.join("encore.service.json"),
        orders.join("api.ts"),
    ];
    assert!(session.apply_changes(&changed));
    assert_eq!(session.output().metadata.resources.len(), 2);

    assert!(!session.apply_changes(&changed), "taken in again");
    let api = root.join("users").join("api.ts");
    fs::write(&api, fs::read(&api).unwrap()).unwrap();
    assert!(
        !session.apply_changes(std::slice::from_ref(&api)),
        "saved unchanged"
    );
    assert!(!session.rescan(), "found nothing new");
    assert_eq!(session.output().metadata.resources.len(), 2);

    fs::write(&api, "export const nothing = 1;\n").unwrap();
    assert!(session.apply_changes(&[api]));
    assert_eq!(session.output().metadata.resources.len(), 1);
}

#[test]
fn growing_past_a_small_walk_preserves_ignores_and_fingerprints() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_service(root, "users", "avatars");
    write_service(root, "hidden", "receipts");
    fs::write(root.join(".gitignore"), "hidden/\n").unwrap();
    fs::write(root.join("users/.encoreignore"), "skip.ts\n").unwrap();
    fs::write(root.join("users/skip.ts"), "invalid source!").unwrap();
    let mut session = ParseSession::seed(root.to_path_buf());
    let initial = session.output();
    assert_eq!(initial.metadata.resources.len(), 1);
    assert!(initial.diagnostics.is_empty());

    // Enough unrelated entries to use the parallel walker on the same tree.
    let extra = root.join("extra");
    fs::create_dir(&extra).unwrap();
    for i in 0..64 {
        fs::write(extra.join(format!("{i}.txt")), "data").unwrap();
    }
    assert!(!session.rescan());
    let large = ParseSession::seed(root.to_path_buf()).output();
    assert_eq!(initial.content_identity(), large.content_identity());
    assert_eq!(initial.watch_set, large.watch_set);

    fs::remove_dir_all(extra).unwrap();
    fs::write(root.join(".gitignore"), "").unwrap();
    assert!(session.rescan());
    assert_eq!(session.output().metadata.resources.len(), 2);
}

/// Changes nobody named, as when the watcher dropped their events, are
/// found by a rescan: what was added, edited, removed and newly ignored, as
/// a fresh seed would find it.
#[test]
fn a_rescan_finds_what_changed_unnamed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_service(root, "users", "avatars");
    write_service(root, "billing", "invoices");
    write_service(root, "orders", "receipts");

    let mut session = ParseSession::seed(root.to_path_buf());
    assert_eq!(session.output().metadata.resources.len(), 3);

    fs::write(
        root.join("users").join("more.ts"),
        "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
         export const uploads = new Bucket(\"uploads\");\n",
    )
    .unwrap();
    fs::write(
        root.join("billing").join("api.ts"),
        "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
         export const statements = new Bucket(\"statements\");\n",
    )
    .unwrap();
    fs::write(root.join(".gitignore"), "orders/\n").unwrap();
    session.rescan();

    let mut buckets: Vec<String> = session
        .output()
        .metadata
        .resources
        .iter()
        .filter_map(|r| r.bind_name.clone())
        .collect();
    buckets.sort();
    assert_eq!(buckets, ["avatars", "statements", "uploads"]);
}

/// A virtual environment is no part of the app whatever it is called: a
/// change in one wakes nothing, and a path in one that is handed over all
/// the same is not taken in.
#[test]
fn a_virtual_environment_is_no_part_of_the_app() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_service(root, "users", "avatars");
    let mut session = ParseSession::seed(root.to_path_buf());
    assert_eq!(session.output().metadata.resources.len(), 1);

    // `python -m venv env` while the app runs, then a package installed.
    fs::create_dir_all(root.join("env/lib")).unwrap();
    fs::write(root.join("env/pyvenv.cfg"), "home = /usr/bin\n").unwrap();
    let installed = root.join("env/lib/pkg/index.ts");
    fs::create_dir_all(installed.parent().unwrap()).unwrap();
    fs::write(
        &installed,
        "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
         export const vendored = new Bucket(\"vendored\");\n",
    )
    .unwrap();
    let cached = root.join("users/.venv/lib/pkg/index.ts");
    fs::create_dir_all(cached.parent().unwrap()).unwrap();
    fs::write(&cached, "export {};\n").unwrap();

    let filter = session.watch_filter();
    assert!(!filter.should_reload(&installed));
    assert!(!filter.should_reload(&root.join("env/lib/pkg/.gitignore")));
    assert!(!filter.should_reload(&cached));
    assert!(filter.should_reload(&root.join("users/more.ts")));

    session.apply_changes(&[installed, cached]);
    assert_eq!(session.output().metadata.resources.len(), 1);
    session.rescan();
    assert_eq!(session.output().metadata.resources.len(), 1);
}

/// The directories a walk skips are skipped below the app root only: an app
/// checked out under one (a migration's worktree in `~/.encore`, an app in
/// `build/`) still reloads on its edits, and still skips its own.
#[test]
fn an_app_under_a_skipped_directory_still_reloads() {
    let skipped = encore_parser::discover::SKIP_DIRS
        .iter()
        .chain(encore_parser::discover::ENVIRONMENT_DIRS);
    for name in skipped {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(name).join("app");
        write_service(&root, "users", "avatars");
        let session = ParseSession::seed(root.clone());
        let filter = session.watch_filter();
        assert!(
            filter.should_reload(&root.join("users/more.ts")),
            "an app under {name}/ reloads on a new file"
        );
        assert!(
            filter.should_reload(&root.join("users/encore.service.json")),
            "an app under {name}/ reloads on its manifests"
        );
        assert!(
            !filter.should_reload(&root.join(name).join("more.ts")),
            "{name}/ in the app is skipped still"
        );
    }
}

/// A directory of source that becomes a virtual environment while the app
/// runs drops out of it, and comes back when it no longer is one, as a
/// fresh seed would have it.
#[test]
fn a_directory_made_a_virtual_environment_drops_out_of_the_app() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_service(root, "users", "avatars");
    let tools = root.join("users/tools/index.ts");
    fs::create_dir_all(tools.parent().unwrap()).unwrap();
    fs::write(
        &tools,
        "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
         export const tools = new Bucket(\"tools\");\n",
    )
    .unwrap();
    let mut session = ParseSession::seed(root.to_path_buf());
    assert_eq!(session.output().metadata.resources.len(), 2);

    let marker = root.join("users/tools/pyvenv.cfg");
    fs::write(&marker, "home = /usr/bin\n").unwrap();
    assert!(session.watch_filter().should_reload(&marker));
    session.apply_changes(std::slice::from_ref(&marker));
    assert_eq!(session.output().metadata.resources.len(), 1);

    fs::remove_file(&marker).unwrap();
    assert!(session.watch_filter().should_reload(&marker));
    session.apply_changes(std::slice::from_ref(&marker));
    assert_eq!(session.output().metadata.resources.len(), 2);
}

/// JavaScript beside the TypeScript it would be compiled from is no source:
/// the TypeScript coming or going takes the JavaScript out or brings it in,
/// as a fresh seed would.
#[test]
fn typescript_beside_javascript_decides_whether_it_is_source() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_service(root, "users", "avatars");
    fs::write(root.join("users/package.json"), r#"{ "type": "module" }"#).unwrap();
    let (js, ts) = (root.join("users/legacy.js"), root.join("users/legacy.ts"));
    fs::write(
        &js,
        "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
         export const uploads = new Bucket(\"uploads\");\n",
    )
    .unwrap();
    let write_ts = || {
        fs::write(
            &ts,
            "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
             export const renamed = new Bucket(\"renamed\");\n",
        )
        .unwrap()
    };
    let binds = |session: &ParseSession| -> Vec<String> {
        let mut binds: Vec<String> = session
            .output()
            .metadata
            .resources
            .iter()
            .filter_map(|r| r.bind_name.clone())
            .collect();
        binds.sort();
        binds
    };

    let mut session = ParseSession::seed(root.to_path_buf());
    assert_eq!(binds(&session), ["avatars", "uploads"]);

    write_ts();
    session.apply_changes(std::slice::from_ref(&ts));
    assert_eq!(binds(&session), ["avatars", "renamed"]);

    fs::remove_file(&ts).unwrap();
    session.apply_changes(std::slice::from_ref(&ts));
    assert_eq!(binds(&session), ["avatars", "uploads"]);

    // Seeded with both, the JavaScript is admitted once the TypeScript goes.
    write_ts();
    let mut session = ParseSession::seed(root.to_path_buf());
    assert_eq!(binds(&session), ["avatars", "renamed"]);
    fs::remove_file(&ts).unwrap();
    session.apply_changes(&[ts]);
    assert_eq!(binds(&session), ["avatars", "uploads"]);
}

#[test]
fn one_batch_can_hide_and_reveal_javascript_for_different_sources() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_service(root, "users", "avatars");
    let users = root.join("users");
    fs::write(users.join("package.json"), "{}").unwrap();
    let view = users.join("view.tsx");
    let other = users.join("other.mts");
    for name in ["view.js", "view.jsx", "other.mjs", "other.mts"] {
        fs::write(users.join(name), "export {};").unwrap();
    }
    let mut session = ParseSession::seed(root.to_path_buf());
    let visible = |session: &ParseSession| {
        let files = session.output().watch_set.files;
        ["view.js", "view.jsx", "other.mjs"]
            .map(|name| files.iter().any(|file| Path::new(file) == users.join(name)))
    };
    assert_eq!(visible(&session), [true, true, false]);

    fs::write(&view, "export {};").unwrap();
    fs::remove_file(&other).unwrap();
    session.apply_changes(&[view.clone(), other]);
    assert_eq!(visible(&session), [false, false, true]);

    fs::write(&view, "export const x = 1;").unwrap();
    session.apply_changes(std::slice::from_ref(&view));
    assert_eq!(visible(&session), [false, false, true]);

    fs::remove_file(&view).unwrap();
    session.apply_changes(&[view]);
    assert_eq!(visible(&session), [true, true, true]);
}

#[test]
fn ignored_typescript_reloads_siblings_only_in_source_directories() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("package.json"), "{}").unwrap();
    fs::write(root.join(".gitignore"), "*.tsx\n").unwrap();
    for folder in ["src", "encore_gen"] {
        let folder = root.join(folder);
        fs::create_dir(&folder).unwrap();
        for ext in ["js", "jsx"] {
            fs::write(folder.join(format!("view.{ext}")), "").unwrap();
        }
    }

    let filter = ParseSession::seed(root.to_path_buf()).watch_filter();
    // An ignored .tsx appearing or disappearing changes whether the
    // JavaScript beside it is source, but generated clients stay out.
    let tsx = root.join("src/view.tsx");
    assert!(!filter.should_reload(&tsx));
    assert_eq!(
        filter.reload_paths(&tsx),
        [root.join("src/view.js"), root.join("src/view.jsx")]
    );
    assert!(
        filter
            .reload_paths(&root.join("encore_gen/view.tsx"))
            .is_empty()
    );
}

/// Ignored JavaScript stays out when the TypeScript beside it goes.
#[test]
fn ignored_javascript_stays_out_when_its_typescript_goes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_service(root, "users", "avatars");
    fs::write(root.join("users/package.json"), r#"{ "type": "module" }"#).unwrap();
    fs::write(root.join(".gitignore"), "*.js\n").unwrap();
    let (js, ts) = (root.join("users/legacy.js"), root.join("users/legacy.ts"));
    fs::write(
        &js,
        "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
         export const uploads = new Bucket(\"uploads\");\n",
    )
    .unwrap();
    fs::write(&ts, "export const legacy = 1;\n").unwrap();

    let mut session = ParseSession::seed(root.to_path_buf());
    assert_eq!(session.output().metadata.resources.len(), 1);
    fs::remove_file(&ts).unwrap();
    session.apply_changes(&[ts]);
    assert_eq!(session.output().metadata.resources.len(), 1);
}

/// A change naming a path through a symlink adds nothing, as the seed's walk
/// would not have: what the link leads to may be outside the checkout.
#[cfg(unix)]
#[test]
fn a_change_through_a_symlink_adds_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (root, outside) = (dir.path().join("app"), dir.path().join("outside"));
    write_service(&root, "users", "avatars");
    write_service(&outside, "billing", "invoices");
    fs::write(
        outside.join("secret.ts"),
        "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
         export const leaked = new Bucket(\"leaked\");\n",
    )
    .unwrap();
    let mut session = ParseSession::seed(root.clone());

    std::os::unix::fs::symlink(&outside, root.join("linked")).unwrap();
    std::os::unix::fs::symlink(outside.join("secret.ts"), root.join("users/secret.ts")).unwrap();
    session.apply_changes(&[
        root.join("linked/billing/encore.service.json"),
        root.join("linked/billing/api.ts"),
        root.join("users/secret.ts"),
    ]);
    let out = session.output();
    let services: Vec<&str> = out
        .metadata
        .services
        .iter()
        .map(|s| s.name.as_str())
        .collect();
    assert_eq!(services, ["users"]);
    assert_eq!(out.metadata.resources.len(), 1);
}

/// A tracked file replaced by a symlink is dropped, as a fresh seed would
/// not find it: its target is not read.
#[cfg(unix)]
#[test]
fn a_file_made_a_symlink_is_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let (root, outside) = (dir.path().join("app"), dir.path().join("outside"));
    write_service(&root, "users", "avatars");
    fs::create_dir_all(&outside).unwrap();
    fs::write(
        outside.join("secret.ts"),
        "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
         export const leaked = new Bucket(\"leaked\");\n",
    )
    .unwrap();
    let mut session = ParseSession::seed(root.clone());
    assert_eq!(session.output().metadata.resources.len(), 1);

    let api = root.join("users/api.ts");
    fs::remove_file(&api).unwrap();
    std::os::unix::fs::symlink(outside.join("secret.ts"), &api).unwrap();
    session.apply_changes(std::slice::from_ref(&api));
    assert!(session.output().metadata.resources.is_empty());
}

/// `encore secret` checks a name against these, and points at the line.
#[test]
fn reports_where_each_secret_is_declared() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write_service(root, "users", "avatars");
    fs::write(
        root.join("users/keys.ts"),
        "import { secret } from \"@encore.dev/sdk/config\";\n\
         \n\
         export const signingKey = secret(\"SigningKey\");\n\
         export const apiKey = secret(\"ApiKey\", { scope: \"shared\" });\n",
    )
    .unwrap();

    let found = ParseSession::seed(root.to_path_buf()).secret_declarations();
    assert!(found.complete);
    let seen: Vec<(&str, Option<&str>, u32)> = found
        .declarations
        .iter()
        .map(|d| (d.name.as_str(), d.service.as_deref(), d.line))
        .collect();
    assert_eq!(
        seen,
        [("SigningKey", Some("users"), 3), ("ApiKey", None, 4)]
    );
    assert!(Path::new(&found.declarations[0].path).ends_with("users/keys.ts"));
}

/// What a declaration documents comes with it, as the metadata has it: the doc
/// comment, else the `description` option.
#[test]
fn reports_what_each_declaration_documents() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    write_service(root, "users", "avatars");
    fs::write(
        root.join("users/keys.ts"),
        "import { secret } from \"@encore.dev/sdk/config\";\n\
         \n\
         /** Signs session cookies. */\n\
         export const signingKey = secret(\"SigningKey\");\n\
         export const apiKey = secret(\"ApiKey\", { description: \"Issued by Acme Pay.\" });\n\
         export const plain = secret(\"Plain\");\n",
    )
    .unwrap();

    let found = ParseSession::seed(root.to_path_buf()).secret_declarations();
    let docs: Vec<(&str, Option<&str>)> = found
        .declarations
        .iter()
        .map(|d| (d.name.as_str(), d.doc.as_deref()))
        .collect();
    assert_eq!(
        docs,
        [
            ("SigningKey", Some("Signs session cookies.")),
            ("ApiKey", Some("Issued by Acme Pay.")),
            ("Plain", None),
        ]
    );
}

/// A module named by a prefix of the Infra SDK's path — `sdk.encore.dev`,
/// replaced with a local directory or declared by a `go.mod` in the app's
/// tree — does not take the SDK's packages: the resources declared through
/// `sdk.encore.dev/v2` are still the app's.
#[test]
fn a_module_under_a_prefix_of_the_sdks_path_keeps_the_sdks_resources() {
    for in_tree in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let write = |rel: &str, contents: &str| {
            let path = root.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        };
        let (replace, legacy) = match in_tree {
            false => ("\nreplace sdk.encore.dev => ../legacy-sdk\n", "legacy-sdk"),
            true => ("", "app/legacy-sdk"),
        };
        write(
            "app/go.mod",
            &format!(
                "module example.com/repro\n\ngo 1.22\n\nrequire sdk.encore.dev/v2 v2.0.0\n{replace}"
            ),
        );
        write(
            "app/orders/encore.service.json",
            r#"{ "name": "orders", "lang": "go", "dev": { "cmd": ["true"] } }"#,
        );
        write(
            "app/orders/orders.go",
            "package orders\n\nimport (\n\
             \t\"sdk.encore.dev/v2/secrets\"\n\
             \t\"sdk.encore.dev/v2/storage/postgres\"\n)\n\n\
             var DB = postgres.NewDatabase(\"orders\", postgres.DatabaseConfig{})\n\n\
             var Key = secrets.New[string](\"stripe-key\")\n",
        );
        write(
            &format!("{legacy}/go.mod"),
            "module sdk.encore.dev\n\ngo 1.22\n",
        );
        write(&format!("{legacy}/legacy.go"), "package sdk\n");

        let output = ParseSession::seed(root.join("app")).output();
        let mut names: Vec<&str> = output
            .metadata
            .resources
            .iter()
            .filter_map(|r| r.bind_name.as_deref())
            .collect();
        names.sort();
        assert_eq!(
            names,
            ["DB", "Key"],
            "legacy module in the app's tree: {in_tree}"
        );
    }
}
