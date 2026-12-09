//! `go list` runs in a synthesized workspace holding the app's modules and the
//! Infra SDK, so the dependency index resolves for an app with a `go.work` of
//! its own as well as for one without — the SDK resolving to the local copy
//! either way.
//!
//! Requires `go` on PATH, and may download the SDK's dependencies on a cold
//! module cache; skipped without `go`.

use std::fs;
use std::path::Path;

use encore_lib::paths::canonicalize;
use encore_parser::go_workspace::golist_facts::dependency_facts;

mod go_deps;
use go_deps::{compare_with_go_list, go_ready, hello_world};

fn write(root: &Path, rel: &str, contents: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

#[test]
fn dependency_facts_resolve_with_and_without_a_go_work() {
    if !go_ready() {
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    // Canonical: `go list` reports resolved paths, and macOS tempdirs are
    // symlinks.
    let root = canonicalize(dir.path()).unwrap();
    let app = root.join("app");

    // Module mode: no go.work anywhere above the app.
    write(&root, "app/go.mod", "module example.com/app\n\ngo 1.22\n");
    write(
        &root,
        "app/app.go",
        "package app\n\nimport (\n\t\"strings\"\n\n\t\"sdk.encore.dev/v2/storage/postgres\"\n)\n\n\
         var DB = postgres.NewDatabase(\"db\", postgres.DatabaseConfig{})\n\n\
         var S = strings.ToUpper(\"x\")\n",
    );
    let facts = dependency_facts(std::slice::from_ref(&app)).expect("module mode lists");
    assert!(facts.contains_key("strings"), "{:?}", facts.keys());

    // Workspace mode: the author's go.work adds a module outside the app, and
    // the list follows the app's import into it.
    write(&root, "go.work", "go 1.22\n\nuse (\n\t./app\n\t./lib\n)\n");
    write(&root, "lib/go.mod", "module example.com/lib\n\ngo 1.22\n");
    write(
        &root,
        "lib/lib.go",
        "package lib\n\nimport \"unicode\"\n\nvar U = unicode.IsUpper('x')\n",
    );
    write(
        &root,
        "app/app.go",
        "package app\n\nimport (\n\t\"strings\"\n\n\t\"example.com/lib\"\n\t\"sdk.encore.dev/v2/storage/postgres\"\n)\n\n\
         var DB = postgres.NewDatabase(\"db\", postgres.DatabaseConfig{})\n\n\
         var S = strings.ToUpper(\"x\")\n\nvar U = lib.U\n",
    );
    let facts = dependency_facts(std::slice::from_ref(&app)).expect("workspace mode lists");
    assert!(
        facts.contains_key("unicode"),
        "reached through the workspace module: {:?}",
        facts.keys()
    );
}

/// The packages found through the module graph are the ones `go list -deps`
/// lists — directory, name and files — for every dependency of a real app:
/// `tests/go/hello-world`, or the Go module directories `GO_DEPS_EQUIV` lists
/// (`:`-separated). What keeps the file selection in step with Go's own.
#[test]
fn packages_found_through_the_module_graph_are_the_ones_go_list_lists() {
    if !go_ready() {
        return;
    }
    let app_modules: Vec<std::path::PathBuf> = match std::env::var("GO_DEPS_EQUIV") {
        Ok(dirs) => std::env::split_paths(&dirs).collect(),
        Err(_) => vec![hello_world()],
    };
    compare_with_go_list(&app_modules);
}

/// A session keeps the dependency packages it found through the build list,
/// and the next takes them as known instead of finding them again: the same
/// packages, so the same output.
#[test]
fn a_session_knows_the_dependency_packages_an_earlier_one_found() {
    use encore_parser::go_workspace::golist_facts::{kept_packages, module_graph};
    use encore_parser::session::ParseSession;

    if !go_ready() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let app = canonicalize(dir.path()).unwrap();
    write(
        &app,
        "go.mod",
        "module example.com/cache-test\n\ngo 1.22\n\nrequire github.com/cespare/xxhash/v2 v2.3.0\n",
    );
    write(
        &app,
        "app.go",
        "package app\n\nimport (\n\t\"fmt\"\n\t\"github.com/cespare/xxhash/v2\"\n\t\"sdk.encore.dev/v2/env\"\n)\n\n\
         var _ = fmt.Sprint(xxhash.Sum64String(\"hello\"), env.NewLogHandler)\n",
    );
    let first = ParseSession::seed(app.clone()).output();

    let listing = module_graph(std::slice::from_ref(&app), false).expect("go list -m");
    let kept = kept_packages(&app, &listing);
    // The standard library's, and the module cache's.
    let fmt = kept.get("fmt").expect("fmt is kept");
    assert_eq!(&*fmt.name, "fmt");
    assert!(fmt.go_files.iter().any(|f| &**f == "print.go"));
    assert!(
        kept.contains_key("github.com/cespare/xxhash/v2"),
        "no module cache package kept: {:?}",
        kept.keys().collect::<Vec<_>>()
    );
    // Never the SDK's, which the installation has.
    assert!(
        !kept
            .keys()
            .any(|path| path.starts_with("sdk.encore.dev/v2"))
    );

    let second = ParseSession::seed(app).output();
    assert_eq!(
        format!("{:?}", second.metadata),
        format!("{:?}", first.metadata)
    );
    assert_eq!(
        format!("{:?}", second.diagnostics),
        format!("{:?}", first.diagnostics)
    );
}
