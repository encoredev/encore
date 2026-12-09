//! What the `go list` tests share: whether `go` is there, and the check of
//! the packages found through the module graph against `go list -deps`'s.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use encore_parser::go_workspace::golist_facts::{
    build_context_of, dependency_facts, graph_of, in_runtime_module, list_groups, module_graph,
};

/// Whether `go` can be run, and the Infra SDK resolved to this checkout's:
/// set once, before a test reads the environment.
pub fn go_ready() -> bool {
    static READY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *READY.get_or_init(|| {
        if Command::new("go").arg("version").output().is_err() {
            return false;
        }
        let sdk = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sdk/go");
        // SAFETY: set before anything in this test binary reads the environment.
        unsafe {
            std::env::set_var("ENCORE_SDK_PATH", &sdk);
        }
        true
    })
}

/// `tests/go/hello-world`: an app with the standard library, the SDK's
/// dependencies and OpenTelemetry's to compare.
pub fn hello_world() -> PathBuf {
    encore_lib::paths::canonicalize(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/go/hello-world"),
    )
    .unwrap()
}

/// Checks that the packages found through the module graph are the ones
/// `go list -deps` lists — directory, name and files — for every dependency
/// of the app with Go modules at `app_modules`, in the environment as it is.
#[allow(dead_code)]
pub fn compare_with_go_list(app_modules: &[PathBuf]) {
    let db = encore_parser::Database::default();
    let mut compared = 0;
    let mut mismatches = Vec::new();
    for group in list_groups(app_modules) {
        let listed = dependency_facts(&group).expect("go list -deps");
        let listing = module_graph(&group, true).expect("go list -m");
        let toolchain = encore_gotypes::Toolchain::new(
            &db,
            Arc::new(Default::default()),
            Arc::new(graph_of(&listing)),
            encore_gotypes::Loader(Arc::new(encore_gotypes::DiskLoader)),
            build_context_of(&listing),
            0,
        );
        let ws = encore_gotypes::GoWorkspace::new(&db, toolchain, Vec::new(), Vec::new(), false);
        for (path, facts) in &listed {
            // The app's own packages are not dependencies.
            if in_runtime_module(path)
                || app_modules
                    .iter()
                    .any(|m| Path::new(&*facts.dir).starts_with(m))
            {
                continue;
            }
            compared += 1;
            let Some(pkg) = encore_gotypes::dep_package(&db, ws, path.clone()) else {
                // Listed with no files to build is as good as not there.
                if !facts.go_files.is_empty() {
                    mismatches.push(format!("{path}: not found (go list: {})", facts.dir));
                }
                continue;
            };
            let mut want: Vec<&str> = facts
                .go_files
                .iter()
                .map(|f| &**f)
                .filter(|f| !f.ends_with("encore.gen.go"))
                .collect();
            want.sort();
            let got: Vec<String> = pkg
                .files(&db)
                .iter()
                .filter_map(|f| match f.origin(&db) {
                    encore_gotypes::FileOrigin::Dep { path, .. } => {
                        path.rsplit('/').next().map(str::to_string)
                    }
                    encore_gotypes::FileOrigin::App(_) => None,
                })
                .collect();
            // The same directory, however it is spelled: the graph joins an
            // import path's `/`-separated rest onto it, `go list` spells it
            // natively.
            let same_dir = Path::new(&**pkg.dir(&db)) == Path::new(&*facts.dir);
            if !same_dir || **pkg.name(&db) != *facts.name || got != want {
                mismatches.push(format!(
                    "{path}: dir {} vs {}, name {} vs {}, files {got:?} vs {want:?}",
                    pkg.dir(&db),
                    facts.dir,
                    pkg.name(&db),
                    facts.name
                ));
            }
        }
    }
    assert!(compared > 0, "nothing compared");
    assert!(
        mismatches.is_empty(),
        "{} of {compared} packages differ:\n{}",
        mismatches.len(),
        mismatches
            .iter()
            .take(30)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}
