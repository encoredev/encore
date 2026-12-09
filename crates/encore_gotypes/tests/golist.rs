//! End to end against a real toolchain: `go list` builds the dependency
//! index, stdlib source is parsed on demand from GOROOT, and the type and
//! constant layers answer real questions about it.
//!
//! Requires `go` on PATH, like the `encore_goparser` oracle tests; skipped
//! otherwise.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use salsa::{Durability, Setter};

use encore_gotypes::testing::TestDatabase;
use encore_gotypes::{
    Basic, BuildContext, ConstValue, FileLoader, GoWorkspace, Loader, Package, PkgVariant,
    SourceFile, Toolchain, TyKind, app_packages, const_value, def_type, golist, method_set,
    package_scope, underlying,
};

/// A disk loader that records which files it was asked for — pinning that
/// dependency source is read on demand, not eagerly.
#[derive(Default)]
struct CountingLoader {
    reads: Mutex<Vec<String>>,
    count: AtomicUsize,
}

impl FileLoader for CountingLoader {
    fn read(&self, path: &str) -> Option<Arc<str>> {
        self.count.fetch_add(1, Ordering::SeqCst);
        self.reads.lock().expect("poisoned").push(path.to_string());
        std::fs::read_to_string(path).ok().map(Arc::from)
    }

    fn list(&self, dir: &str) -> Option<Vec<Arc<str>>> {
        encore_gotypes::DiskLoader.list(dir)
    }
}

fn go_available() -> bool {
    std::process::Command::new("go")
        .arg("version")
        .output()
        .is_ok()
}

/// Writes a small app, runs `go list`, and builds the full workspace.
fn real_workspace(
    db: &TestDatabase,
) -> Option<(
    GoWorkspace,
    SourceFile,
    Arc<CountingLoader>,
    tempfile::TempDir,
)> {
    if !go_available() {
        return None;
    }
    let dir = tempfile::tempdir().expect("tempdir");
    // Canonical, because `go list` reports resolved paths and macOS tempdirs
    // are symlinks — a lexical prefix match must compare like with like.
    let root = dir.path().canonicalize().expect("canonicalize");
    std::fs::write(root.join("go.mod"), "module example.com/app\n\ngo 1.21\n")
        .expect("write go.mod");
    std::fs::create_dir_all(root.join("svc")).expect("mkdir");
    let source = concat!(
        "package svc\n\n",
        "import (\n\t\"strings\"\n\t\"time\"\n)\n\n",
        "const Timeout = 30 * time.Second\n\n",
        "type Req struct {\n\tWhen time.Duration\n\tB    strings.Builder\n}\n",
    );
    let file_path = root.join("svc").join("svc.go");
    std::fs::write(&file_path, source).expect("write svc.go");

    let listed = golist::run(std::path::Path::new("go"), &root).expect("go list runs");
    assert!(
        listed.packages.contains_key("time"),
        "the closure includes the stdlib"
    );
    assert_eq!(listed.modules.len(), 1, "one main module");

    let loader = Arc::new(CountingLoader::default());
    let toolchain = Toolchain::builder(
        Arc::new(listed.packages),
        Arc::new(encore_gotypes::ModuleGraph::default()),
        Loader(loader.clone()),
        BuildContext::default(),
        0,
    )
    .durability(Durability::HIGH)
    .new(db);

    let sf = SourceFile::new(
        db,
        Arc::from(file_path.to_string_lossy().as_ref()),
        Arc::from(source),
        0,
    );
    let modules = listed.modules;
    let ws = GoWorkspace::new(db, toolchain, vec![sf], modules, false);
    Some((ws, sf, loader, dir))
}

fn pkg<'db>(db: &'db TestDatabase, ws: GoWorkspace, path: &str) -> Package<'db> {
    *app_packages(db, ws)
        .iter()
        .find(|p| &**p.import_path(db) == path && p.variant(db) == PkgVariant::Normal)
        .unwrap_or_else(|| panic!("no package {path}"))
}

#[test]
fn stdlib_types_and_constants_resolve_through_go_list() {
    let mut db = TestDatabase::new();
    let Some((ws, sf, loader, _dir)) = real_workspace(&db) else {
        eprintln!("skipping: go not on PATH");
        return;
    };

    let svc = pkg(&db, ws, "example.com/app/svc");

    // Nothing has been read from disk yet: the index is facts, not source.
    assert_eq!(loader.count.load(Ordering::SeqCst), 0);

    // A constant multiplying a real stdlib constant: 30 * time.Second.
    let timeout = *package_scope(&db, svc).get("Timeout").expect("Timeout");
    assert_eq!(
        const_value(&db, timeout),
        ConstValue::Int(30_000_000_000),
        "time.Second propagates from GOROOT source"
    );

    // A field type from the stdlib, expanded: time.Duration is int64.
    let req = *package_scope(&db, svc).get("Req").expect("Req");
    let fields = encore_gotypes::own_fields(&db, def_type(&db, req));
    assert!(matches!(
        underlying(&db, fields[0].ty).kind(&db),
        TyKind::Basic(Basic::Int64)
    ));

    // A method set from the stdlib: strings.Builder has WriteString.
    let methods = method_set(&db, fields[1].ty);
    assert!(
        methods.iter().any(|m| &*m.name == "WriteString"),
        "strings.Builder's methods resolve: {:?}",
        methods.iter().map(|m| m.name.clone()).collect::<Vec<_>>()
    );

    // Laziness: only the packages something actually referenced were read.
    // The closure contains dozens (fmt, os, syscall, …); none were touched.
    let reads = loader.reads.lock().expect("poisoned").clone();
    let touched: std::collections::BTreeSet<&str> = reads
        .iter()
        .filter_map(|path| {
            std::path::Path::new(path)
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
        })
        .collect();
    for pkg in ["fmt", "os", "sort"] {
        assert!(
            !touched.contains(pkg),
            "{pkg} was read but nothing referenced it: {touched:?}"
        );
    }

    // Durability: an app edit revalidates the dependency tier in O(1) —
    // no further disk reads.
    let reads_before = loader.count.load(Ordering::SeqCst);
    let edited = "package svc\n\nimport (\n\t\"strings\"\n\t\"time\"\n)\n\nconst Timeout = 60 * time.Second\n\ntype Req struct {\n\tWhen time.Duration\n\tB    strings.Builder\n}\n";
    sf.set_text(&mut db).to(Arc::from(edited));

    let svc = pkg(&db, ws, "example.com/app/svc");
    let timeout = *package_scope(&db, svc).get("Timeout").expect("Timeout");
    assert_eq!(const_value(&db, timeout), ConstValue::Int(60_000_000_000));
    assert_eq!(
        loader.count.load(Ordering::SeqCst),
        reads_before,
        "an app edit must not re-read dependency source"
    );
}

#[test]
fn parse_partitions_main_modules_from_dependencies() {
    // Pure decoding: no toolchain needed.
    let output = br#"
{"ImportPath": "time", "Name": "time", "Dir": "/goroot/src/time", "GoFiles": ["time.go", "zoneinfo.go"], "Standard": true}
{"ImportPath": "rsc.io/quote", "Name": "quote", "Dir": "/cache/rsc.io/quote@v1.5.2", "GoFiles": ["quote.go"], "Module": {"Path": "rsc.io/quote", "Dir": "/cache/rsc.io/quote@v1.5.2", "Main": false}}
{"ImportPath": "example.com/app/svc", "Name": "svc", "Dir": "/app/svc", "GoFiles": ["svc.go"], "Module": {"Path": "example.com/app", "Dir": "/app", "Main": true}}
"#;
    let out = golist::parse(output).expect("parses");

    let paths: Vec<&str> = out.packages.keys().map(|k| &**k).collect();
    assert_eq!(paths, ["rsc.io/quote", "time"]);
    assert_eq!(&*out.packages["time"].name, "time");

    // The app's own package became a module entry, not facts.
    let modules: BTreeMap<&str, &str> = out.modules.iter().map(|m| (&*m.path, &*m.dir)).collect();
    assert_eq!(modules, BTreeMap::from([("example.com/app", "/app")]));
}
