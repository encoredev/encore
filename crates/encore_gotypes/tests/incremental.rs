//! The firewall, pinned: which queries re-run — and which must not — for each
//! kind of edit. These are the invariants the whole crate is shaped around;
//! if one of these fails, incrementality is broken even though every result
//! is still correct.

use std::sync::Arc;

use salsa::Setter;

use encore_gotypes::testing::{
    TestDatabase, TestWorkspace, assert_query_not_run, assert_query_ran, executed_queries,
};
use encore_gotypes::{
    DefKind, FileOrigin, GoFile, GoWorkspace, PkgVariant, SourceFile, app_packages, body_names,
    doc_index, field_doc_index, file_scope, item_tree, package_by_path, package_defs,
    package_imports, package_scope, parse, pragma_index, structure,
};

/// A downstream consumer of the semantic view, so backdating is observable:
/// if `item_tree`'s output is unchanged, this must not re-run.
#[salsa::tracked]
fn decl_names<'db>(db: &'db dyn salsa::Database, f: GoFile<'db>) -> Vec<Arc<str>> {
    item_tree(db, f)
        .decls
        .iter()
        .map(|(key, _)| key.name.clone())
        .collect()
}

/// A downstream consumer of the documentary view.
#[salsa::tracked]
fn doc_texts<'db>(db: &'db dyn salsa::Database, f: GoFile<'db>) -> Vec<Arc<str>> {
    doc_index(db, f)
        .iter()
        .filter_map(|(_, doc)| doc.clone())
        .collect()
}

/// A downstream consumer of the pragma view.
#[salsa::tracked]
fn pragma_lines<'db>(db: &'db dyn salsa::Database, f: GoFile<'db>) -> Vec<Arc<str>> {
    pragma_index(db, f)
        .iter()
        .flat_map(|(_, pragmas)| pragmas.iter().cloned())
        .collect()
}

const BASE: &str = "package svc\n\n// Get returns a thing.\nfunc Get(id string) (string, error) {\n\treturn id, nil\n}\n";

/// Builds a one-file workspace and warms every query under test. The
/// [`GoFile`] handle is revision-scoped, so callers re-intern it (same id)
/// after each edit rather than holding one across a mutation.
fn warmed(db: &TestDatabase, text: &str) -> (GoWorkspace, SourceFile) {
    let (ws, files) = TestWorkspace::new().file("svc/svc.go", text).build(db);
    let sf = files["/app/svc/svc.go"];
    let f = GoFile::new(db, FileOrigin::App(sf));
    let _ = decl_names(db, f);
    let _ = doc_texts(db, f);
    let _ = pragma_lines(db, f);
    let _ = app_packages(db, ws);
    db.take_events();
    (ws, sf)
}

/// Applies an edit. Callers re-intern their [`GoFile`] handle afterwards
/// (same id — interning is stable for equal data).
fn edit(db: &mut TestDatabase, sf: SourceFile, text: String) {
    sf.set_text(db).to(Arc::from(text));
}

#[test]
fn a_body_edit_rebuilds_the_item_tree_but_nothing_semantic_re_runs() {
    let mut db = TestDatabase::new();
    let (_ws, sf) = warmed(&db, BASE);

    // Change the body: `return id` → `return id + "!"`.
    edit(
        &mut db,
        sf,
        BASE.replace("return id, nil", "return id + \"!\", nil"),
    );
    let f = GoFile::new(&db, FileOrigin::App(sf));

    let _ = decl_names(&db, f);
    let events = db.take_events();

    // The parse and the lowering re-run (a body is structural)…
    assert_query_ran(&db, parse, f, &events);
    assert_query_ran(&db, item_tree, f, &events);
    // …but the item tree came out equal, so nothing reading it re-runs.
    assert_query_not_run(&db, decl_names, f, &events);
}

#[test]
fn a_whitespace_edit_stops_at_the_structural_firewall() {
    let mut db = TestDatabase::new();
    let (_ws, sf) = warmed(&db, BASE);

    edit(
        &mut db,
        sf,
        BASE.replace("func Get(id string)", "func  Get(id  string)"),
    );
    let f = GoFile::new(&db, FileOrigin::App(sf));

    let _ = decl_names(&db, f);
    let events = db.take_events();

    assert_query_ran(&db, parse, f, &events);
    assert_query_ran(&db, structure, f, &events);
    // The structural view backdated, so the lowering never ran at all.
    assert_query_not_run(&db, item_tree, f, &events);
    assert_query_not_run(&db, decl_names, f, &events);
}

#[test]
fn a_doc_comment_edit_reaches_docs_but_not_the_item_tree() {
    let mut db = TestDatabase::new();
    let (_ws, sf) = warmed(&db, BASE);

    edit(
        &mut db,
        sf,
        BASE.replace("// Get returns a thing.", "// Get returns the thing."),
    );
    let f = GoFile::new(&db, FileOrigin::App(sf));

    let _ = decl_names(&db, f);
    let _ = doc_texts(&db, f);
    let _ = pragma_lines(&db, f);
    let events = db.take_events();

    // Comments are outside the structural equality, so the semantic side is
    // untouched…
    assert_query_not_run(&db, item_tree, f, &events);
    assert_query_not_run(&db, decl_names, f, &events);
    // …the documentary view re-ran and changed (its consumer re-runs),
    // while the pragma view re-ran, came out equal, and backdated — so
    // directive discovery would not re-run on a prose edit.
    assert_query_ran(&db, doc_index, f, &events);
    assert_query_ran(&db, doc_texts, f, &events);
    assert_query_ran(&db, pragma_index, f, &events);
    assert_query_not_run(&db, pragma_lines, f, &events);
}

#[test]
fn a_field_doc_edit_reaches_the_field_docs_but_not_the_item_tree() {
    const TEXT: &str = "package svc\n\ntype Params struct {\n\t// ID identifies it.\n\tID string\n\tName, Alias string // Names it.\n\tUndocumented int\n}\n";
    let mut db = TestDatabase::new();
    let (_ws, sf) = warmed(&db, TEXT);
    let f = GoFile::new(&db, FileOrigin::App(sf));
    let docs: Vec<Option<&str>> = field_doc_index(&db, f)[0]
        .1
        .iter()
        .map(|d| d.as_deref())
        .collect();
    // One per field as the type layer lowers them: a name each.
    assert_eq!(
        docs,
        [
            Some(" ID identifies it."),
            Some(" Names it."),
            Some(" Names it."),
            None
        ]
    );
    db.take_events();

    edit(
        &mut db,
        sf,
        TEXT.replace("// ID identifies it.", "// ID is its identity."),
    );
    let f = GoFile::new(&db, FileOrigin::App(sf));
    let _ = decl_names(&db, f);
    let docs = field_doc_index(&db, f)[0].1[0].clone();
    let events = db.take_events();

    assert_eq!(docs.as_deref(), Some(" ID is its identity."));
    assert_query_ran(&db, field_doc_index, f, &events);
    assert_query_not_run(&db, item_tree, f, &events);
    assert_query_not_run(&db, decl_names, f, &events);
}

#[test]
fn adding_a_directive_re_runs_pragma_consumers_but_not_the_lowering() {
    let mut db = TestDatabase::new();
    let (_ws, sf) = warmed(&db, BASE);

    // Adding `//encore:api` is adding a comment: invisible to the structural
    // view, load-bearing for any pragma-reading consumer. This is the edit
    // that MUST re-run discovery — the whole reason docs get their own edge.
    edit(
        &mut db,
        sf,
        BASE.replace(
            "// Get returns a thing.",
            "// Get returns a thing.\n//encore:api public",
        ),
    );
    let f = GoFile::new(&db, FileOrigin::App(sf));

    let _ = decl_names(&db, f);
    let _ = pragma_lines(&db, f);
    let events = db.take_events();

    assert_query_not_run(&db, item_tree, f, &events);
    assert_query_not_run(&db, decl_names, f, &events);
    assert_query_ran(&db, pragma_lines, f, &events);

    assert_eq!(
        pragma_lines(&db, f),
        vec![Arc::<str>::from("encore:api public")]
    );
}

#[test]
fn a_signature_edit_propagates_through_the_item_tree() {
    let mut db = TestDatabase::new();
    let (_ws, sf) = warmed(&db, BASE);

    // The mirror of the body-edit test: a *signature* change is semantic and
    // must reach consumers of the item tree.
    edit(
        &mut db,
        sf,
        BASE.replace("func Get(id string)", "func Got(id string)"),
    );
    let f = GoFile::new(&db, FileOrigin::App(sf));

    let names = decl_names(&db, f);
    let events = db.take_events();

    assert_query_ran(&db, item_tree, f, &events);
    assert_query_ran(&db, decl_names, f, &events);
    assert_eq!(names, vec![Arc::<str>::from("Got")]);
}

#[test]
fn item_trees_are_identical_across_cosmetic_and_body_perturbations() {
    // The property behind the firewall, asserted directly on values: the
    // span-free lowering of a file equals the lowering of any whitespace-,
    // comment-, or body-perturbed variant of it.
    let source = "package svc\n\nconst answer = 6 * 7\n\ntype User struct {\n\tName string `json:\"name\"`\n}\n\nfunc (u *User) Greet(prefix string) (string, error) {\n\treturn prefix + u.Name, nil\n}\n";
    let perturbations = [
        source.replace("6 * 7", "6*7"),
        source.replace("package svc", "// a header comment\npackage svc"),
        source.replace(
            "return prefix + u.Name, nil",
            "s := prefix\n\treturn s + u.Name, nil",
        ),
        source.replace(
            "func (u *User) Greet",
            "// Greet greets.\nfunc (u *User) Greet",
        ),
    ];

    let db = TestDatabase::new();
    let (_, files) = TestWorkspace::new()
        .file("a/base.go", source)
        .file("b/p0.go", &perturbations[0])
        .file("c/p1.go", &perturbations[1])
        .file("d/p2.go", &perturbations[2])
        .file("e/p3.go", &perturbations[3])
        .build(&db);

    let tree = |path: &str| {
        let f = GoFile::new(&db, FileOrigin::App(files[path]));
        item_tree(&db, f).clone()
    };

    let base = tree("/app/a/base.go");
    assert!(!base.decls.is_empty());
    for (path, what) in [
        ("/app/b/p0.go", "whitespace"),
        ("/app/c/p1.go", "a comment"),
        ("/app/d/p2.go", "a body statement"),
        ("/app/e/p3.go", "a doc comment"),
    ] {
        assert_eq!(
            base,
            tree(path),
            "perturbing {what} must not change the item tree"
        );
    }
}

#[test]
fn packages_split_into_variants_and_respect_build_constraints() {
    let db = TestDatabase::new();
    let (ws, _) = TestWorkspace::new()
        .file("svc/svc.go", "package svc\n\nfunc A() {}\n")
        .file("svc/svc_test.go", "package svc\n\nfunc TestA() {}\n")
        .file("svc/black_test.go", "package svc_test\n\nfunc TestB() {}\n")
        .file("svc/svc_windows.go", "package svc\n\nfunc W() {}\n")
        .file(
            "svc/tagged.go",
            "//go:build never\n\npackage svc\n\nfunc N() {}\n",
        )
        .file("util/util.go", "package util\n\nfunc U() {}\n")
        .parse_tests(true)
        .build(&db);

    let packages = app_packages(&db, ws);
    let summary: Vec<(String, PkgVariant, usize)> = packages
        .iter()
        .map(|p| {
            (
                p.import_path(&db).to_string(),
                p.variant(&db),
                p.files(&db).len(),
            )
        })
        .collect();

    assert_eq!(
        summary,
        [
            // The target is linux/amd64, so `svc_windows.go` is out, and
            // `//go:build never` excludes `tagged.go`.
            ("example.com/svc".to_string(), PkgVariant::Normal, 1),
            // Test = the package's own files plus its in-package tests.
            ("example.com/svc".to_string(), PkgVariant::Test, 2),
            // The external test package is its own compilation unit.
            ("example.com/svc".to_string(), PkgVariant::ExternalTest, 1),
            ("example.com/util".to_string(), PkgVariant::Normal, 1),
        ]
    );

    let external = &packages[2];
    assert_eq!(&**external.name(&db), "svc_test");
}

#[test]
fn import_lookup_follows_packages_entering_and_leaving_the_build() {
    let mut db = TestDatabase::new();
    let (ws, files) = TestWorkspace::new()
        .modules(&[("example.com", "/app"), ("example.org/a", "/app/a")])
        .file("a/a.go", "package a\n")
        .file("b/b.go", "package b\n")
        .file("b/b_test.go", "package b_test\n")
        .parse_tests(true)
        .build(&db);

    // The nested module sorts before b by directory and after it by import
    // path. Excluding it shifts both variants of b in the package list.
    for included in [true, false, true] {
        let source = if included {
            "package a\n"
        } else {
            "//go:build never\n\npackage a\n"
        };
        edit(&mut db, files["/app/a/a.go"], source.to_string());
        let lookup = |path: &str, variant| package_by_path(&db, ws, Arc::from(path), variant);
        assert_eq!(
            lookup("example.org/a", PkgVariant::Normal).is_some(),
            included
        );
        for variant in [PkgVariant::Normal, PkgVariant::ExternalTest] {
            let b = lookup("example.com/b", variant).unwrap();
            assert_eq!(&**b.import_path(&db), "example.com/b");
            assert_eq!(b.variant(&db), variant);
        }
        assert!(lookup("example.com/b", PkgVariant::Test).is_none());
    }
}

#[test]
fn without_parse_tests_the_test_variants_do_not_exist() {
    let db = TestDatabase::new();
    let (ws, _) = TestWorkspace::new()
        .file("svc/svc.go", "package svc\n\nfunc A() {}\n")
        .file("svc/svc_test.go", "package svc\n\nfunc TestA() {}\n")
        .build(&db);

    let packages = app_packages(&db, ws);
    assert_eq!(packages.len(), 1);
    assert_eq!(packages[0].variant(&db), PkgVariant::Normal);
}

#[test]
fn const_groups_inherit_values_and_count_iota() {
    let db = TestDatabase::new();
    let (_, files) = TestWorkspace::new()
        .file(
            "svc/svc.go",
            "package svc\n\nconst (\n\tA = iota\n\tB\n\tC = 10\n\tD\n)\n",
        )
        .build(&db);

    let f = GoFile::new(&db, FileOrigin::App(files["/app/svc/svc.go"]));
    let tree = item_tree(&db, f);

    let consts: Vec<(&str, u32, bool)> = tree
        .decls
        .iter()
        .filter_map(|(key, syntax)| match &**syntax {
            encore_gotypes::items::DeclSyntax::Const(c) => {
                Some((&*key.name, c.iota, c.expr.is_some()))
            }
            _ => None,
        })
        .collect();

    // Every name has an expression — B and D inherited theirs — and iota is
    // the spec index within the group.
    assert_eq!(
        consts,
        [
            ("A", 0, true),
            ("B", 1, true),
            ("C", 2, true),
            ("D", 3, true)
        ]
    );
    assert_eq!(tree.decls[0].0.kind, DefKind::Const);
}

// ---------------------------------------------------------------------------
// The package-level barriers
// ---------------------------------------------------------------------------

/// Two packages, `svc` importing `util`, everything warmed.
fn two_package_workspace(
    db: &TestDatabase,
) -> (GoWorkspace, std::collections::BTreeMap<String, SourceFile>) {
    let (ws, files) = TestWorkspace::new()
        .file(
            "util/util.go",
            "package util\n\nfunc Helper() int {\n\treturn 1\n}\n",
        )
        .file(
            "svc/a.go",
            "package svc\n\nimport \"example.com/util\"\n\nfunc A() int {\n\treturn util.Helper()\n}\n",
        )
        .file("svc/b.go", "package svc\n\nfunc B() int {\n\treturn 2\n}\n")
        .build(db);

    // Warm every query the assertions touch.
    for p in app_packages(db, ws).clone() {
        let _ = package_scope(db, p);
        for &f in p.files(db) {
            let _ = file_scope(db, ws, p, f);
            let _ = body_names(db, ws, p, f);
        }
    }
    db.take_events();
    (ws, files)
}

/// The Normal-variant package with this import path.
fn pkg_named<'db>(
    db: &'db TestDatabase,
    ws: GoWorkspace,
    path: &str,
) -> encore_gotypes::Package<'db> {
    *app_packages(db, ws)
        .iter()
        .find(|p| &**p.import_path(db) == path)
        .expect("package exists")
}

#[test]
fn a_body_edit_stops_at_the_package_scope() {
    let mut db = TestDatabase::new();
    let (ws, files) = two_package_workspace(&db);
    let sf = files["/app/svc/a.go"];

    edit(
        &mut db,
        sf,
        "package svc\n\nimport \"example.com/util\"\n\nfunc A() int {\n\tx := util.Helper()\n\treturn x\n}\n"
            .to_string(),
    );

    let svc = pkg_named(&db, ws, "example.com/svc");
    let util = pkg_named(&db, ws, "example.com/util");
    for p in [svc, util] {
        let _ = package_scope(&db, p);
        for &f in p.files(&db) {
            let _ = file_scope(&db, ws, p, f);
            let _ = body_names(&db, ws, p, f);
        }
    }
    let events = db.take_events();

    // The barrier re-runs for the edited package…
    assert_query_ran(&db, package_defs, svc, &events);
    // …but the scope came out equal, so scope consumers backdate: only the
    // edited file's classification re-ran — not the sibling's, not the
    // other package's.
    let body_runs = executed_queries(&db, &events)
        .iter()
        .filter(|name| *name == "body_names")
        .count();
    assert_eq!(body_runs, 1, "only a.go's classification re-runs");
    assert_query_not_run(&db, package_scope, util, &events);
    assert_query_not_run(&db, package_defs, util, &events);
}

#[test]
fn adding_a_package_scope_name_re_runs_sibling_files() {
    let mut db = TestDatabase::new();
    let (ws, files) = two_package_workspace(&db);
    let sf = files["/app/svc/a.go"];

    // A new package-scope name can shadow an import in a *sibling* file, so
    // the sibling's classification must re-run. The mirror of the body-edit
    // test: pinning only that direction would let someone "optimize" the
    // barrier into a bug.
    edit(
        &mut db,
        sf,
        "package svc\n\nimport \"example.com/util\"\n\nvar Q = 1\n\nfunc A() int {\n\treturn util.Helper()\n}\n"
            .to_string(),
    );

    let svc = pkg_named(&db, ws, "example.com/svc");
    let util = pkg_named(&db, ws, "example.com/util");
    for p in [svc, util] {
        let _ = package_scope(&db, p);
        for &f in p.files(&db) {
            let _ = body_names(&db, ws, p, f);
        }
    }
    let events = db.take_events();

    assert_query_ran(&db, package_scope, svc, &events);
    // Both of svc's files re-classify — the new name could shadow an import
    // in the sibling — and none of util's do.
    let body_runs = executed_queries(&db, &events)
        .iter()
        .filter(|name| *name == "body_names")
        .count();
    assert_eq!(body_runs, 2, "both svc files re-classify, util's do not");
    // The blast radius is exactly the declaring package.
    assert_query_not_run(&db, package_defs, util, &events);
    assert_query_not_run(&db, package_scope, util, &events);
}

/// The import paths of the app packages `path` imports.
fn imported_paths(db: &TestDatabase, ws: GoWorkspace, path: &str) -> Vec<String> {
    let pkg = pkg_named(db, ws, path);
    package_imports(db, ws, pkg)
        .iter()
        .map(|p| p.import_path(db).to_string())
        .collect()
}

#[test]
fn package_imports_lists_only_app_packages() {
    let db = TestDatabase::new();
    let (ws, _) = TestWorkspace::new()
        .file("util/util.go", "package util\n\nfunc Helper() int { return 1 }\n")
        .file(
            "svc/a.go",
            "package svc\n\nimport (\n\t\"fmt\"\n\t\"example.com/util\"\n)\n\nfunc A() { fmt.Println(util.Helper()) }\n",
        )
        .file("svc/b.go", "package svc\n\nimport u \"example.com/util\"\n\nfunc B() int { return u.Helper() }\n")
        .build(&db);

    // The stdlib import is not an app edge, and two files importing the same
    // package yield one edge.
    assert_eq!(
        imported_paths(&db, ws, "example.com/svc"),
        vec!["example.com/util"]
    );
    assert!(imported_paths(&db, ws, "example.com/util").is_empty());
}

#[test]
fn package_imports_backdates_on_a_body_edit() {
    let mut db = TestDatabase::new();
    let (ws, files) = two_package_workspace(&db);
    let _ = imported_paths(&db, ws, "example.com/svc");
    db.take_events();

    edit(
        &mut db,
        files["/app/svc/a.go"],
        "package svc\n\nimport \"example.com/util\"\n\nfunc A() int {\n\treturn util.Helper() + 1\n}\n"
            .to_string(),
    );
    let _ = imported_paths(&db, ws, "example.com/svc");
    let events = db.take_events();

    // Multi-argument queries are keyed by an interned (ws, pkg) tuple, so
    // count executions rather than matching the package's id.
    assert!(
        !executed_queries(&db, &events).contains(&"package_imports".to_string()),
        "a body edit leaves the imports unchanged"
    );
}

#[test]
fn an_import_edit_re_runs_package_imports_for_its_package_only() {
    let mut db = TestDatabase::new();
    let (ws, files) = two_package_workspace(&db);
    let _ = imported_paths(&db, ws, "example.com/svc");
    let _ = imported_paths(&db, ws, "example.com/util");
    db.take_events();

    // util gains an import of svc (a cycle the Go compiler would reject; the
    // edge is all this layer reports).
    edit(
        &mut db,
        files["/app/util/util.go"],
        "package util\n\nimport \"example.com/svc\"\n\nfunc Helper() int {\n\treturn svc.B()\n}\n"
            .to_string(),
    );
    assert_eq!(
        imported_paths(&db, ws, "example.com/util"),
        vec!["example.com/svc"]
    );
    let _ = imported_paths(&db, ws, "example.com/svc");
    let events = db.take_events();

    let runs = executed_queries(&db, &events)
        .iter()
        .filter(|name| *name == "package_imports")
        .count();
    assert_eq!(runs, 1, "only util's edges re-run");
}
