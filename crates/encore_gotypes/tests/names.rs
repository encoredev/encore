//! Name resolution, pinned — including the cases the legacy implementations
//! got wrong: an import whose package clause differs from its path's last
//! segment (v2 guessed by edit distance), colliding last segments, and dot
//! imports (fatal in v2).

use encore_gotypes::testing::{TestDatabase, TestWorkspace};
use encore_gotypes::{
    DefKind, FileOrigin, GoFile, GoWorkspace, IdentKind, Package, PkgVariant, Resolution,
    app_packages, body_names, file_scope, package_defs, package_scope, resolve_name,
    resolve_qualified,
};

/// The app package with the given import path (Normal variant).
fn pkg<'db>(db: &'db TestDatabase, ws: GoWorkspace, path: &str) -> Package<'db> {
    *app_packages(db, ws)
        .iter()
        .find(|p| &**p.import_path(db) == path && p.variant(db) == PkgVariant::Normal)
        .unwrap_or_else(|| panic!("no package {path}"))
}

/// The package's file at `path` (as the workspace names it).
fn file<'db>(
    db: &'db TestDatabase,
    files: &std::collections::BTreeMap<String, encore_gotypes::SourceFile>,
    path: &str,
) -> GoFile<'db> {
    GoFile::new(db, FileOrigin::App(files[path]))
}

#[test]
fn a_package_scope_holds_every_kind_but_methods() {
    let db = TestDatabase::new();
    let (ws, _) = TestWorkspace::new()
        .file(
            "svc/svc.go",
            "package svc\n\nconst C = 1\nvar V int\ntype T struct{}\nfunc F() {}\nfunc (t T) M() {}\n",
        )
        .build(&db);

    let svc = pkg(&db, ws, "example.com/svc");
    let scope = package_scope(&db, svc);
    let kinds: Vec<(&str, DefKind)> = scope
        .iter()
        .map(|(name, def)| (&**name, def.key(&db).kind))
        .collect();
    assert_eq!(
        kinds,
        [
            ("C", DefKind::Const),
            ("F", DefKind::Func),
            ("T", DefKind::Type),
            ("V", DefKind::Var),
        ]
    );

    // The method exists as a Def — method sets need it — but not in scope.
    assert_eq!(package_defs(&db, svc).len(), 5);
}

#[test]
fn an_imports_name_is_its_package_clause_not_its_path_segment() {
    // `example.com/lib/go-util` declares `package util`: the import's local
    // name is `util`, and `go-util` resolves to nothing. v2 answered this by
    // parsing candidates and ranking by edit distance; here it is read off
    // the package clause.
    let db = TestDatabase::new();
    let (ws, files) = TestWorkspace::new()
        .file("lib/go-util/util.go", "package util\n\nfunc Helper() {}\n")
        .file(
            "svc/svc.go",
            "package svc\n\nimport \"example.com/lib/go-util\"\n\nvar _ = util.Helper\n",
        )
        .build(&db);

    let svc = pkg(&db, ws, "example.com/svc");
    let f = file(&db, &files, "/app/svc/svc.go");
    let scope = file_scope(&db, ws, svc, f);

    match resolve_qualified(&db, ws, svc, scope, "util", "Helper") {
        Resolution::Def(def) => {
            assert_eq!(
                &**def.package(&db).import_path(&db),
                "example.com/lib/go-util"
            );
            assert_eq!(&*def.key(&db).name, "Helper");
        }
        other => panic!("expected a Def, got {other:?}"),
    }
    assert!(matches!(
        resolve_qualified(&db, ws, svc, scope, "go-util", "Helper"),
        Resolution::Unresolved
    ));
}

#[test]
fn colliding_last_segments_resolve_exactly() {
    // Two imports both end in `util`; their clauses differ. Each local name
    // resolves to exactly its package — no ranking, no ambiguity.
    let db = TestDatabase::new();
    let (ws, files) = TestWorkspace::new()
        .file("a/util/a.go", "package util\n\nfunc A() {}\n")
        .file("b/util/b.go", "package butil\n\nfunc B() {}\n")
        .file(
            "svc/svc.go",
            "package svc\n\nimport (\n\t\"example.com/a/util\"\n\t\"example.com/b/util\"\n)\n\nvar _ = util.A\nvar _ = butil.B\n",
        )
        .build(&db);

    let svc = pkg(&db, ws, "example.com/svc");
    let f = file(&db, &files, "/app/svc/svc.go");
    let scope = file_scope(&db, ws, svc, f);

    let target = |alias: &str, name: &str| match resolve_qualified(&db, ws, svc, scope, alias, name)
    {
        Resolution::Def(def) => def.package(&db).import_path(&db).to_string(),
        other => panic!("expected a Def for {alias}.{name}, got {other:?}"),
    };
    assert_eq!(target("util", "A"), "example.com/a/util");
    assert_eq!(target("butil", "B"), "example.com/b/util");
}

#[test]
fn dot_imports_join_the_file_scope() {
    // Fatal in v2 ("dot imports are currently unsupported"); here the
    // imported package's exported names join the file scope, below package
    // scope.
    let db = TestDatabase::new();
    let (ws, files) = TestWorkspace::new()
        .file(
            "strutil/strutil.go",
            "package strutil\n\nfunc Trim() {}\nfunc clean() {}\n",
        )
        .file(
            "svc/svc.go",
            "package svc\n\nimport . \"example.com/strutil\"\n\nvar _ = Trim\n",
        )
        .build(&db);

    let svc = pkg(&db, ws, "example.com/svc");
    let f = file(&db, &files, "/app/svc/svc.go");
    let scope = file_scope(&db, ws, svc, f);

    match resolve_name(&db, ws, svc, scope, "Trim") {
        Resolution::Def(def) => {
            assert_eq!(&**def.package(&db).import_path(&db), "example.com/strutil");
        }
        other => panic!("expected a Def, got {other:?}"),
    }
    // Unexported names do not travel through a dot import.
    assert!(matches!(
        resolve_name(&db, ws, svc, scope, "clean"),
        Resolution::Unresolved
    ));
}

#[test]
fn a_package_scope_name_shadows_an_import() {
    // `var postgres = …` at package scope makes `postgres.Query` a field
    // access on the variable, not a qualified reference into the import.
    let db = TestDatabase::new();
    let (ws, files) = TestWorkspace::new()
        .file("postgres/db.go", "package postgres\n\nfunc Query() {}\n")
        .file(
            "svc/svc.go",
            "package svc\n\nimport \"example.com/postgres\"\n\nvar postgres = 1\n",
        )
        .build(&db);

    let svc = pkg(&db, ws, "example.com/svc");
    let f = file(&db, &files, "/app/svc/svc.go");
    let scope = file_scope(&db, ws, svc, f);

    // The bare name resolves to the package-scope var…
    match resolve_name(&db, ws, svc, scope, "postgres") {
        Resolution::Def(def) => assert_eq!(def.key(&db).kind, DefKind::Var),
        other => panic!("expected the var, got {other:?}"),
    }
    // …and a qualified reference through it resolves to nothing.
    assert!(matches!(
        resolve_qualified(&db, ws, svc, scope, "postgres", "Query"),
        Resolution::Unresolved
    ));
}

#[test]
fn a_dependency_resolves_through_the_toolchain_index() {
    // The port of v2's external_module case: the dependency's declarations
    // come from parsing its source on demand, and its name from `go list`.
    let db = TestDatabase::new();
    let (ws, files) = TestWorkspace::new()
        .dep(
            "rsc.io/quote",
            "quote",
            &[("quote.go", "package quote\n\nfunc Hello() string { return \"h\" }\nfunc Glass() string { return \"g\" }\n")],
        )
        .file(
            "svc/svc.go",
            "package svc\n\nimport \"rsc.io/quote\"\n\nvar _ = quote.Hello\n",
        )
        .build(&db);

    let svc = pkg(&db, ws, "example.com/svc");
    let f = file(&db, &files, "/app/svc/svc.go");
    let scope = file_scope(&db, ws, svc, f);

    match resolve_qualified(&db, ws, svc, scope, "quote", "Hello") {
        Resolution::Def(def) => {
            assert_eq!(&**def.package(&db).import_path(&db), "rsc.io/quote");
            assert_eq!(def.key(&db).kind, DefKind::Func);
        }
        other => panic!("expected a Def, got {other:?}"),
    }
}

#[test]
fn an_external_test_package_sees_the_test_variant() {
    // `package svc_test` importing `example.com/svc` resolves against the
    // package *as its tests see it* — including test-file declarations.
    // v2 merged all three variants into one scope; this is the sound version.
    let db = TestDatabase::new();
    let (ws, files) = TestWorkspace::new()
        .file("svc/svc.go", "package svc\n\nfunc Real() {}\n")
        .file(
            "svc/helper_test.go",
            "package svc\n\nfunc TestHelper() {}\n",
        )
        .file(
            "svc/black_test.go",
            "package svc_test\n\nimport \"example.com/svc\"\n\nvar _ = svc.TestHelper\n",
        )
        .parse_tests(true)
        .build(&db);

    let external = *app_packages(&db, ws)
        .iter()
        .find(|p| p.variant(&db) == PkgVariant::ExternalTest)
        .expect("the external test package exists");
    let f = file(&db, &files, "/app/svc/black_test.go");
    let scope = file_scope(&db, ws, external, f);

    // A test-file declaration of the package under test is visible…
    assert!(matches!(
        resolve_qualified(&db, ws, external, scope, "svc", "TestHelper"),
        Resolution::Def(_)
    ));
    // …and so is a real one.
    assert!(matches!(
        resolve_qualified(&db, ws, external, scope, "svc", "Real"),
        Resolution::Def(_)
    ));
}

#[test]
fn body_names_classify_locals_shadowing_and_imports() {
    let db = TestDatabase::new();
    let (ws, files) = TestWorkspace::new()
        .file("postgres/db.go", "package postgres\n\nfunc Query() {}\n")
        .file(
            "svc/svc.go",
            concat!(
                "package svc\n\n",
                "import \"example.com/postgres\"\n\n",
                "var global = 1\n\n",
                "func F(param int) {\n",
                "\tpostgres.Query()\n",  // import
                "\tpostgres := param\n", // define: now a local
                "\t_ = postgres\n",      // local (shadowing the import)
                "\t_ = global\n",        // package scope
                "\tfor i := range make([]int, 3) {\n",
                "\t\t_ = i\n", // range-bound local
                "\t}\n",
                "}\n",
            ),
        )
        .build(&db);

    let svc = pkg(&db, ws, "example.com/svc");
    let f = file(&db, &files, "/app/svc/svc.go");
    let names = body_names(&db, ws, svc, f);

    let kinds_of = |name: &str| -> Vec<IdentKind> {
        names
            .iter()
            .filter(|o| &*o.name == name)
            .map(|o| o.kind)
            .collect()
    };

    // `postgres`: the qualified call sees the import; the `:=` and everything
    // after see the local.
    assert_eq!(
        kinds_of("postgres"),
        [IdentKind::Import, IdentKind::Local, IdentKind::Local]
    );
    assert_eq!(kinds_of("param"), [IdentKind::Local, IdentKind::Local]);
    assert_eq!(kinds_of("global"), [IdentKind::PkgScope]);
    assert_eq!(kinds_of("i"), [IdentKind::Local, IdentKind::Local]);
    // `Query` is a selector field, not an identifier occurrence.
    assert_eq!(kinds_of("Query"), Vec::<IdentKind>::new());
    // `make` is the universe's.
    assert_eq!(kinds_of("make"), [IdentKind::Universe]);
}

#[test]
fn composite_literal_field_keys_are_not_references() {
    let db = TestDatabase::new();
    let (ws, files) = TestWorkspace::new()
        .file(
            "svc/svc.go",
            concat!(
                "package svc\n\n",
                "type Point struct{ X, Y int }\n\n",
                "var X = 9\n\n",
                "func F() Point {\n",
                "\treturn Point{X: X, Y: 2}\n",
                "}\n",
            ),
        )
        .build(&db);

    let svc = pkg(&db, ws, "example.com/svc");
    let f = file(&db, &files, "/app/svc/svc.go");
    let names = body_names(&db, ws, svc, f);

    // Inside F: `Point` (the literal's type), and exactly ONE `X` — the
    // value; the field key is not an occurrence.
    let in_f: Vec<(&str, IdentKind)> = names
        .iter()
        .filter(|o| matches!(&*o.name, "Point" | "X" | "Y"))
        .map(|o| (&*o.name, o.kind))
        .collect();
    assert_eq!(
        in_f,
        [
            ("Point", IdentKind::PkgScope), // the result type
            ("Point", IdentKind::PkgScope), // the literal
            ("X", IdentKind::PkgScope),     // the value, not the key
        ]
    );
}

#[test]
fn an_unresolvable_import_falls_back_to_its_last_segment() {
    // A package outside the index (no `go list` yet): the last path segment
    // is Go's overwhelming naming convention, and resolving something beats
    // dropping the import.
    let db = TestDatabase::new();
    let (ws, files) = TestWorkspace::new()
        .file(
            "svc/svc.go",
            "package svc\n\nimport \"github.com/unknown/dep\"\n\nvar _ = dep.Thing\n",
        )
        .build(&db);

    let svc = pkg(&db, ws, "example.com/svc");
    let f = file(&db, &files, "/app/svc/svc.go");
    let names = body_names(&db, ws, svc, f);

    let dep: Vec<IdentKind> = names
        .iter()
        .filter(|o| &*o.name == "dep")
        .map(|o| o.kind)
        .collect();
    assert_eq!(dep, [IdentKind::Import]);

    // But resolving *through* it finds nothing: the package has no source.
    let scope = file_scope(&db, ws, svc, f);
    assert!(matches!(
        resolve_qualified(&db, ws, svc, scope, "dep", "Thing"),
        Resolution::Unresolved
    ));
}

#[test]
fn type_parameters_scope_over_the_signature_and_body() {
    let db = TestDatabase::new();
    let (ws, files) = TestWorkspace::new()
        .file(
            "svc/svc.go",
            concat!(
                "package svc\n\n",
                "func Map[T any, U any](in []T, f func(T) U) []U {\n",
                "\tout := make([]U, 0, len(in))\n",
                "\tfor _, v := range in {\n",
                "\t\tout = append(out, f(v))\n",
                "\t}\n",
                "\treturn out\n",
                "}\n",
            ),
        )
        .build(&db);

    let svc = pkg(&db, ws, "example.com/svc");
    let f = file(&db, &files, "/app/svc/svc.go");
    let names = body_names(&db, ws, svc, f);

    // Every T and U — in the signature and the body — is the type parameter.
    for occurrence in names.iter().filter(|o| matches!(&*o.name, "T" | "U")) {
        assert_eq!(
            occurrence.kind,
            IdentKind::Local,
            "{} at {:?}",
            occurrence.name,
            occurrence.range
        );
    }
    assert!(!names.iter().any(|o| o.kind == IdentKind::Unresolved));
}

/// The external-import set: what the session's `go list` guard watches. Only
/// paths leaving the app's own modules count, `import "C"` is cgo's
/// pseudo-package, and the set follows import edits.
#[test]
fn external_imports_are_the_paths_leaving_the_apps_modules() {
    let db = TestDatabase::default();
    let ws = TestWorkspace::new()
        .file(
            "svc/svc.go",
            concat!(
                "package svc\n\n",
                "import (\n",
                "\t\"context\"\n",
                "\t\"C\"\n",
                "\t\"example.com/other\"\n",
                "\t\"github.com/acme/widgets\"\n",
                ")\n",
            ),
        )
        .build(&db)
        .0;

    let got = encore_gotypes::external_import_paths(&db, ws);
    let got: Vec<&str> = got.iter().map(|p| &**p).collect();
    // `example.com/other` is inside the app module; `C` is not a path.
    assert_eq!(got, ["context", "github.com/acme/widgets"]);
}

/// An app module whose path is a prefix of a dependency's — a local
/// `replace sdk.encore.dev => …`, or a `go.mod` in the app tree declaring
/// `module sdk.encore.dev` — does not claim the dependency's packages: Go
/// puts an import in the module with the longest path it is in, and a
/// package known outright from the toolchain is never the app's.
#[test]
fn an_app_module_does_not_claim_a_longer_dependency_modules_packages() {
    let db = TestDatabase::new();
    let (ws, files) = TestWorkspace::new()
        .modules(&[
            ("example.com/repro", "/app"),
            ("sdk.encore.dev", "/app/legacy-sdk"),
        ])
        .file("legacy-sdk/sdk.go", "package sdk\n")
        // The runtime modules' facts leave the name to the package clause.
        .dep(
            "sdk.encore.dev/v2/storage/postgres",
            "",
            &[("postgres.go", "package postgres\n\nfunc NewDatabase() {}\n")],
        )
        .file(
            "orders/orders.go",
            "package orders\n\nimport \"sdk.encore.dev/v2/storage/postgres\"\n\nvar _ = postgres.NewDatabase\n",
        )
        .build(&db);

    let orders = pkg(&db, ws, "example.com/repro/orders");
    let f = file(&db, &files, "/app/orders/orders.go");
    let scope = file_scope(&db, ws, orders, f);

    assert_eq!(
        scope.imports.get("postgres").map(|p| &**p),
        Some("sdk.encore.dev/v2/storage/postgres")
    );
    match resolve_qualified(&db, ws, orders, scope, "postgres", "NewDatabase") {
        Resolution::Def(def) => assert_eq!(
            &**def.package(&db).import_path(&db),
            "sdk.encore.dev/v2/storage/postgres"
        ),
        other => panic!("expected a Def, got {other:?}"),
    }

    // The import leaves the app, so it is external and no app edge.
    let external = encore_gotypes::external_import_paths(&db, ws);
    assert!(external.contains("sdk.encore.dev/v2/storage/postgres"));
    assert!(encore_gotypes::package_imports(&db, ws, orders).is_empty());
}

/// The same through the build list: a dependency module nested in an app
/// module's path owns its packages, while the build list's copy of an app
/// module (the main module is in it) does not displace the app's own.
#[test]
fn the_longest_module_path_owns_an_import() {
    let db = TestDatabase::new();
    let (ws, files) = TestWorkspace::new()
        .modules(&[("example.com", "/app"), ("github.com/acme/lib", "/lib")])
        .dep_module(
            "github.com/acme/lib/v2",
            "/mod/github.com/acme/lib/v2@v2.0.0",
            &[("x/x.go", "package x\n\nfunc X() {}\n")],
        )
        .dep_module(
            "example.com",
            "/disk/app",
            &[("util/util.go", "package util\n\nfunc Stale() {}\n")],
        )
        .file("util/util.go", "package util\n\nfunc Helper() {}\n")
        .file(
            "svc/svc.go",
            concat!(
                "package svc\n\n",
                "import (\n",
                "\t\"example.com/util\"\n",
                "\t\"github.com/acme/lib/v2/x\"\n",
                ")\n\n",
                "var _ = x.X\n",
                "var _ = util.Helper\n",
            ),
        )
        .build(&db);

    let svc = pkg(&db, ws, "example.com/svc");
    let f = file(&db, &files, "/app/svc/svc.go");
    let scope = file_scope(&db, ws, svc, f);

    let dir_of = |alias: &str, name: &str| match resolve_qualified(&db, ws, svc, scope, alias, name)
    {
        Resolution::Def(def) => def.package(&db).dir(&db).to_string(),
        other => panic!("expected a Def for {alias}.{name}, got {other:?}"),
    };
    assert_eq!(dir_of("x", "X"), "/mod/github.com/acme/lib/v2@v2.0.0/x");
    assert_eq!(dir_of("util", "Helper"), "/app/util");

    let external = encore_gotypes::external_import_paths(&db, ws);
    let external: Vec<&str> = external.iter().map(|p| &**p).collect();
    assert_eq!(external, ["github.com/acme/lib/v2/x"]);
    let edges: Vec<String> = encore_gotypes::package_imports(&db, ws, svc)
        .iter()
        .map(|p| p.import_path(&db).to_string())
        .collect();
    assert_eq!(edges, ["example.com/util"]);
}
