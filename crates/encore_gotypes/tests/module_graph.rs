//! Dependency packages found through the module graph: a package's directory
//! is where its module (or the standard library) puts it, and its files are
//! the ones Go would build — chosen by name, then by build constraint.

use encore_gotypes::testing::{TestDatabase, TestWorkspace};
use encore_gotypes::{GoWorkspace, Package, dep_package, package_name};

fn dep<'db>(db: &'db TestDatabase, ws: GoWorkspace, path: &str) -> Option<Package<'db>> {
    dep_package(db, ws, path.into())
}

/// The file names of a package, without their directory.
fn file_names(db: &TestDatabase, pkg: Package<'_>) -> Vec<String> {
    pkg.files(db)
        .iter()
        .map(|f| match f.origin(db) {
            encore_gotypes::FileOrigin::Dep { path, .. } => {
                path.rsplit('/').next().unwrap().to_string()
            }
            encore_gotypes::FileOrigin::App(_) => unreachable!("a dependency's file"),
        })
        .collect()
}

#[test]
fn a_package_is_found_under_the_module_its_path_is_in() {
    let db = TestDatabase::new();
    let (ws, _) = TestWorkspace::new()
        .dep_module(
            "github.com/acme/lib",
            "/mod/github.com/acme/lib@v1.2.0",
            &[
                ("lib.go", "package lib\n"),
                ("sub/sub.go", "package subpkg\n"),
            ],
        )
        // Nested in the other's path: its packages are its own.
        .dep_module(
            "github.com/acme/lib/v2x",
            "/mod/github.com/acme/lib/v2x@v0.1.0",
            &[("x.go", "package x\n")],
        )
        .build(&db);

    let lib = dep(&db, ws, "github.com/acme/lib").expect("lib");
    assert_eq!(&**lib.dir(&db), "/mod/github.com/acme/lib@v1.2.0");
    assert_eq!(&**lib.name(&db), "lib");

    let sub = dep(&db, ws, "github.com/acme/lib/sub").expect("sub");
    assert_eq!(&**sub.dir(&db), "/mod/github.com/acme/lib@v1.2.0/sub");
    // The clause, not the path, names it.
    assert_eq!(
        package_name(&db, ws, "github.com/acme/lib/sub".into()).as_deref(),
        Some("subpkg")
    );

    let x = dep(&db, ws, "github.com/acme/lib/v2x").expect("x");
    assert_eq!(&**x.dir(&db), "/mod/github.com/acme/lib/v2x@v0.1.0");

    assert!(dep(&db, ws, "github.com/acme/other").is_none());
}

#[test]
fn only_the_files_that_build_for_the_target_are_the_package() {
    let db = TestDatabase::new();
    let (ws, _) = TestWorkspace::new()
        .dep_module(
            "example.org/m",
            "/mod/m",
            &[
                ("a.go", "package m\n"),
                ("a_test.go", "package m\n"),
                ("b_linux.go", "package m\n"),
                ("b_darwin.go", "package m\n"),
                ("c_arm64.go", "package m\n"),
                ("d.go", "//go:build windows\n\npackage m\n"),
                ("e.go", "//go:build linux && amd64\n\npackage m\n"),
                ("f.go", "// +build ignore\n\npackage main\n"),
                ("g.go", "package documentation\n"),
                ("_h.go", "package m\n"),
                (".i.go", "package m\n"),
                ("notes.txt", "not go"),
            ],
        )
        .build(&db);

    // The test target is linux/amd64.
    let m = dep(&db, ws, "example.org/m").expect("m");
    assert_eq!(file_names(&db, m), ["a.go", "b_linux.go", "e.go"]);
}

#[test]
fn the_standard_library_is_under_goroot_and_its_vendored_copy_last() {
    let db = TestDatabase::new();
    let (ws, _) = TestWorkspace::new()
        .goroot(
            "/goroot",
            &[
                ("src/fmt/print.go", "package fmt\n"),
                (
                    "src/vendor/golang.org/x/net/http/httpguts/guts.go",
                    "package httpguts\n",
                ),
            ],
        )
        .dep_module(
            "golang.org/x/text",
            "/mod/golang.org/x/text@v0.20.0",
            &[("unicode/norm/norm.go", "package norm\n")],
        )
        .build(&db);

    assert_eq!(
        &**dep(&db, ws, "fmt").expect("fmt").dir(&db),
        "/goroot/src/fmt"
    );
    // In the build list: the module's.
    assert_eq!(
        &**dep(&db, ws, "golang.org/x/text/unicode/norm")
            .expect("norm")
            .dir(&db),
        "/mod/golang.org/x/text@v0.20.0/unicode/norm"
    );
    // Only the standard library's own copy has it.
    assert_eq!(
        &**dep(&db, ws, "golang.org/x/net/http/httpguts")
            .expect("httpguts")
            .dir(&db),
        "/goroot/src/vendor/golang.org/x/net/http/httpguts"
    );
    assert!(dep(&db, ws, "nosuchstd").is_none());
}

#[test]
fn facts_known_outright_win_over_the_module_graph() {
    let db = TestDatabase::new();
    let (ws, _) = TestWorkspace::new()
        .dep(
            "sdk.encore.dev/v2/storage",
            "storage",
            &[("s.go", "package storage\n")],
        )
        .dep_module(
            "sdk.encore.dev/v2",
            "/elsewhere/sdk",
            &[("storage/other.go", "package other\n")],
        )
        .build(&db);

    let storage = dep(&db, ws, "sdk.encore.dev/v2/storage").expect("storage");
    assert_eq!(&**storage.dir(&db), "/dep/storage");
    assert_eq!(&**storage.name(&db), "storage");
}

/// A file's clause is read from its head, unless the head cuts it off: a
/// long comment above it, or a cut in the middle of the package's name.
#[test]
fn a_clause_past_the_head_of_a_file_is_read_all_the_same() {
    // Puts `package longname` across the head's end (8 KiB in).
    // `//`, the x's and a newline are 8,182 bytes: the head ends at `package lo`.
    let straddling = format!("//{}\npackage longname\n", "x".repeat(8 * 1024 - 13));
    let long_comment = format!("/*\n{}\n*/\n\npackage longname\n", "license ".repeat(4000));
    let db = TestDatabase::new();
    let (ws, _) = TestWorkspace::new()
        .dep_module(
            "example.org/long",
            "/mod/long",
            &[("a.go", &straddling), ("b.go", &long_comment)],
        )
        .build(&db);

    let long = dep(&db, ws, "example.org/long").expect("long");
    assert_eq!(&**long.name(&db), "longname");
    assert_eq!(file_names(&db, long), ["a.go", "b.go"]);
}

/// An import path Go would reject — `..` or `.` elements, empty ones, a
/// leading `/`, a backslash — names no directory: joined to a module's or the
/// standard library's, it could reach outside them.
#[test]
fn an_import_path_that_could_leave_its_root_names_no_directory() {
    use encore_gotypes::{DepModule, ModuleGraph};
    use std::sync::Arc;

    let graph = ModuleGraph::new(
        vec![DepModule {
            path: Arc::from("github.com/acme/lib"),
            dir: Arc::from("/mod/github.com/acme/lib@v1.2.0"),
        }],
        Some(Arc::from("/goroot")),
    );
    for path in [
        "github.com/acme/lib/../../../../etc",
        "github.com/acme/lib/./sub",
        "github.com/acme/lib//sub",
        "github.com/acme/lib/..",
        "fmt/../../../etc",
        "..",
        "/etc",
        "github.com/acme/lib/sub\\..\\..",
        "",
    ] {
        assert_eq!(graph.package_dirs(path), Vec::<String>::new(), "{path:?}");
    }
    assert_eq!(
        graph.package_dirs("github.com/acme/lib/sub"),
        [
            "/mod/github.com/acme/lib@v1.2.0/sub",
            "/goroot/src/vendor/github.com/acme/lib/sub"
        ]
    );
    // Dots inside an element are a name like any other.
    assert_eq!(graph.package_dirs("gopkg.in/yaml.v3").len(), 1);
}
