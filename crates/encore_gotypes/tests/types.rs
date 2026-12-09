//! The type and constant layers, pinned — including everything v2 got wrong:
//! embedded fields (dropped), `[N]T` with a constant length (degraded to a
//! slice), and user-defined constants (never resolved).

use encore_gotypes::testing::{TestDatabase, TestWorkspace};
use encore_gotypes::{
    Basic, ConstError, ConstValue, Def, GoWorkspace, Invalid, Package, PkgVariant, Ty, TyKind,
    app_packages, const_value, def_type, method_set, own_fields, package_scope, promoted_fields,
    underlying,
};

fn pkg<'db>(db: &'db TestDatabase, ws: GoWorkspace, path: &str) -> Package<'db> {
    *app_packages(db, ws)
        .iter()
        .find(|p| &**p.import_path(db) == path && p.variant(db) == PkgVariant::Normal)
        .unwrap_or_else(|| panic!("no package {path}"))
}

fn def<'db>(db: &'db TestDatabase, pkg: Package<'db>, name: &str) -> Def<'db> {
    *package_scope(db, pkg)
        .get(name)
        .unwrap_or_else(|| panic!("no def {name}"))
}

/// One-package workspace over `svc/svc.go`.
fn svc(db: &TestDatabase, body: &str) -> (GoWorkspace, ()) {
    let (ws, _) = TestWorkspace::new()
        .file("svc/svc.go", &format!("package svc\n\n{body}\n"))
        .build(db);
    (ws, ())
}

// ---------------------------------------------------------------------------
// Declaration types and underlying
// ---------------------------------------------------------------------------

#[test]
fn a_named_type_carries_identity_and_underlying_expands_it() {
    let db = TestDatabase::new();
    let (ws, _) = svc(&db, "type User struct {\n\tName string `json:\"name\"`\n}");
    let svc = pkg(&db, ws, "example.com/svc");
    let user = def(&db, svc, "User");

    let ty = def_type(&db, user);
    assert!(matches!(ty.kind(&db), TyKind::Named { def, args } if def == user && args.is_empty()));

    let fields = own_fields(&db, ty);
    assert_eq!(fields.len(), 1);
    assert_eq!(&*fields[0].name, "Name");
    assert_eq!(fields[0].tag.as_deref(), Some("json:\"name\""));
    assert!(matches!(
        fields[0].ty.kind(&db),
        TyKind::Basic(Basic::String)
    ));
}

#[test]
fn underlying_follows_definition_chains_to_an_unnamed_type() {
    let db = TestDatabase::new();
    let (ws, _) = svc(&db, "type A B\ntype B C\ntype C int\n\ntype P = A");
    let svc = pkg(&db, ws, "example.com/svc");

    // `type A B; type B C; type C int` — underlying(A) is int, Go's rule.
    let a = def_type(&db, def(&db, svc, "A"));
    assert!(matches!(
        underlying(&db, a).kind(&db),
        TyKind::Basic(Basic::Int)
    ));

    // An alias expands the same way.
    let p = def_type(&db, def(&db, svc, "P"));
    assert!(matches!(
        underlying(&db, p).kind(&db),
        TyKind::Basic(Basic::Int)
    ));
}

#[test]
fn an_alias_cycle_falls_back_to_invalid_not_a_hang() {
    let db = TestDatabase::new();
    let (ws, _) = svc(&db, "type A = B\ntype B = A");
    let svc = pkg(&db, ws, "example.com/svc");

    let a = def_type(&db, def(&db, svc, "A"));
    assert!(matches!(
        underlying(&db, a).kind(&db),
        TyKind::Invalid(Invalid::Cyclic)
    ));
}

#[test]
fn a_recursive_type_needs_no_cycle_handling_at_all() {
    let db = TestDatabase::new();
    let (ws, _) = svc(&db, "type Node struct {\n\tNext *Node\n\tVal  int\n}");
    let svc = pkg(&db, ws, "example.com/svc");
    let node = def(&db, svc, "Node");

    let fields = own_fields(&db, def_type(&db, node));
    assert_eq!(fields.len(), 2);
    // Next is *Node — identity, not an infinite expansion.
    match fields[0].ty.kind(&db) {
        TyKind::Pointer(elem) => {
            assert!(matches!(elem.kind(&db), TyKind::Named { def, .. } if def == node));
        }
        other => panic!("expected a pointer, got {other:?}"),
    }
}

#[test]
fn an_array_with_a_constant_length_stays_an_array() {
    // v2 degraded `[N]T` to a slice whenever N was not a literal.
    let db = TestDatabase::new();
    let (ws, _) = svc(
        &db,
        "const size = 2 * 2\n\ntype Buf struct {\n\tData [size]byte\n\tRaw  [8]byte\n\tDyn  []byte\n}",
    );
    let svc = pkg(&db, ws, "example.com/svc");

    let fields = own_fields(&db, def_type(&db, def(&db, svc, "Buf")));
    assert!(
        matches!(fields[0].ty.kind(&db), TyKind::Array { len: Some(4), .. }),
        "a const-expression length evaluates"
    );
    assert!(matches!(
        fields[1].ty.kind(&db),
        TyKind::Array { len: Some(8), .. }
    ));
    assert!(matches!(fields[2].ty.kind(&db), TyKind::Slice(_)));
}

#[test]
fn a_var_without_a_declared_type_is_invalid_not_inferred() {
    let db = TestDatabase::new();
    let (ws, _) = svc(&db, "var A = 1\nvar B int");
    let svc = pkg(&db, ws, "example.com/svc");

    assert!(matches!(
        def_type(&db, def(&db, svc, "A")).kind(&db),
        TyKind::Invalid(Invalid::NoDeclaredType)
    ));
    assert!(matches!(
        def_type(&db, def(&db, svc, "B")).kind(&db),
        TyKind::Basic(Basic::Int)
    ));
}

// ---------------------------------------------------------------------------
// Generics
// ---------------------------------------------------------------------------

#[test]
fn generic_instantiation_substitutes_through_fields() {
    let db = TestDatabase::new();
    let (ws, _) = svc(
        &db,
        "type Pair[K comparable, V any] struct {\n\tKey K\n\tVal V\n}\n\ntype Entry struct {\n\tP Pair[string, int]\n}",
    );
    let svc = pkg(&db, ws, "example.com/svc");

    let entry = own_fields(&db, def_type(&db, def(&db, svc, "Entry")));
    let TyKind::Named { args, .. } = entry[0].ty.kind(&db) else {
        panic!("expected an instantiated Pair");
    };
    assert_eq!(args.len(), 2);

    // Expanding the instantiation substitutes the arguments into the fields.
    let fields = own_fields(&db, entry[0].ty);
    assert!(matches!(
        fields[0].ty.kind(&db),
        TyKind::Basic(Basic::String)
    ));
    assert!(matches!(fields[1].ty.kind(&db), TyKind::Basic(Basic::Int)));
}

// ---------------------------------------------------------------------------
// Embedded promotion
// ---------------------------------------------------------------------------

#[test]
fn embedded_fields_promote_with_shadowing_and_ambiguity_rules() {
    // v2 dropped embedded fields outright; this is the full rule set.
    let db = TestDatabase::new();
    let (ws, _) = svc(
        &db,
        concat!(
            "type Base struct {\n\tID   int\n\tName string\n\tDup  int\n}\n\n",
            "type Other struct {\n\tDup string\n}\n\n",
            "type Outer struct {\n\t*Base\n\tOther\n\tName bool\n}\n",
        ),
    );
    let svc = pkg(&db, ws, "example.com/svc");

    let fields = promoted_fields(&db, def_type(&db, def(&db, svc, "Outer")));
    let names: Vec<(&str, bool)> = fields.iter().map(|f| (&*f.name, f.embedded)).collect();

    // Own fields first (the embedded entries are themselves fields), then
    // promoted ones: ID from Base. Name is shadowed by the outer bool;
    // Dup is ambiguous at depth 1 — offered by both embeds — so neither wins.
    assert_eq!(
        names,
        [
            ("Base", true),
            ("Other", true),
            ("Name", false),
            ("ID", false),
        ]
    );
    // The outer Name won: it is the bool.
    let name = fields.iter().find(|f| &*f.name == "Name").expect("Name");
    assert!(matches!(name.ty.kind(&db), TyKind::Basic(Basic::Bool)));
}

// ---------------------------------------------------------------------------
// Method sets
// ---------------------------------------------------------------------------

#[test]
fn method_sets_collect_own_and_promoted_methods() {
    let db = TestDatabase::new();
    let (ws, _) = svc(
        &db,
        concat!(
            "type Base struct{}\n\n",
            "func (b Base) Common() {}\n",
            "func (b *Base) Reset() {}\n\n",
            "type Service struct {\n\tBase\n}\n\n",
            "func (s *Service) Get() {}\n",
            "func (s *Service) Common() {}\n",
        ),
    );
    let svc = pkg(&db, ws, "example.com/svc");

    let methods = method_set(&db, def_type(&db, def(&db, svc, "Service")));
    let summary: Vec<(&str, bool, u32)> = methods
        .iter()
        .map(|m| (&*m.name, m.pointer_receiver, m.depth))
        .collect();

    // Own methods at depth 0 (Common shadows Base's); Reset promoted from
    // the embedded Base at depth 1.
    assert_eq!(
        summary,
        [("Common", true, 0), ("Get", true, 0), ("Reset", true, 1),]
    );
    // The shadowing Common is Service's own def, not Base's.
    let common = &methods[0];
    assert_eq!(&*common.def.expect("concrete").key(&db).receiver, "Service");
}

#[test]
fn interface_method_sets_include_embedded_interfaces() {
    let db = TestDatabase::new();
    let (ws, _) = svc(
        &db,
        concat!(
            "type Reader interface {\n\tRead(p []byte) (int, error)\n}\n\n",
            "type Closer interface {\n\tClose() error\n}\n\n",
            "type ReadCloser interface {\n\tReader\n\tCloser\n}\n",
        ),
    );
    let svc = pkg(&db, ws, "example.com/svc");

    let methods = method_set(&db, def_type(&db, def(&db, svc, "ReadCloser")));
    let names: Vec<&str> = methods.iter().map(|m| &*m.name).collect();
    assert_eq!(names, ["Close", "Read"]);
    assert!(methods.iter().all(|m| m.def.is_none()));
}

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

#[test]
fn iota_groups_evaluate_with_inheritance() {
    let db = TestDatabase::new();
    let (ws, _) = svc(&db, "const (\n\tKB = 1 << (10 * (iota + 1))\n\tMB\n\tGB\n)");
    let svc = pkg(&db, ws, "example.com/svc");

    let value = |name: &str| const_value(&db, def(&db, svc, name));
    assert_eq!(value("KB"), ConstValue::Int(1024));
    assert_eq!(value("MB"), ConstValue::Int(1024 * 1024));
    assert_eq!(value("GB"), ConstValue::Int(1024 * 1024 * 1024));
}

#[test]
fn constants_propagate_within_and_across_packages() {
    // v2 could not resolve a user's own constant even in the same package.
    let db = TestDatabase::new();
    let (ws, _) = TestWorkspace::new()
        .dep(
            "example.dev/time",
            "time",
            &[(
                "time.go",
                "package time\n\ntype Duration int64\n\nconst (\n\tNanosecond Duration = 1\n\tMicrosecond = 1000 * Nanosecond\n\tMillisecond = 1000 * Microsecond\n\tSecond = 1000 * Millisecond\n)\n",
            )],
        )
        .file(
            "svc/svc.go",
            "package svc\n\nimport \"example.dev/time\"\n\nconst timeout = 30 * time.Second\nconst grace = time.Duration(5) * time.Second\n",
        )
        .build(&db);
    let svc = pkg(&db, ws, "example.com/svc");

    assert_eq!(
        const_value(&db, def(&db, svc, "timeout")),
        ConstValue::Int(30_000_000_000)
    );
    assert_eq!(
        const_value(&db, def(&db, svc, "grace")),
        ConstValue::Int(5_000_000_000)
    );
}

#[test]
fn const_literals_cover_gos_lexical_variety() {
    let db = TestDatabase::new();
    let (ws, _) = svc(
        &db,
        concat!(
            "const hex = 0xFF_FF\n",
            "const oct = 0o755\n",
            "const legacy = 0755\n",
            "const bin = 0b1010\n",
            "const f = 1.5e2\n",
            "const r = 'A'\n",
            "const s = \"a\" + `b` + \"\\n\"\n",
            "const n = len(\"abcd\")\n",
            "const ok = 1 < 2 && true\n",
        ),
    );
    let svc = pkg(&db, ws, "example.com/svc");

    let value = |name: &str| const_value(&db, def(&db, svc, name));
    assert_eq!(value("hex"), ConstValue::Int(0xFFFF));
    assert_eq!(value("oct"), ConstValue::Int(0o755));
    assert_eq!(value("legacy"), ConstValue::Int(0o755));
    assert_eq!(value("bin"), ConstValue::Int(10));
    assert_eq!(value("f"), ConstValue::float(150.0));
    assert_eq!(value("r"), ConstValue::Int('A' as i128));
    assert_eq!(value("s"), ConstValue::Str("ab\n".into()));
    assert_eq!(value("n"), ConstValue::Int(4));
    assert_eq!(value("ok"), ConstValue::Bool(true));
}

#[test]
fn const_failure_modes_are_values_not_panics() {
    let db = TestDatabase::new();
    let (ws, _) = svc(
        &db,
        concat!(
            "const zero = 1 / 0\n",
            "const a = b\n",
            "const b = a\n",
            "const missing = undefined\n",
        ),
    );
    let svc = pkg(&db, ws, "example.com/svc");

    let value = |name: &str| const_value(&db, def(&db, svc, name));
    assert_eq!(
        value("zero"),
        ConstValue::Unresolved(ConstError::Arithmetic)
    );
    assert_eq!(value("a"), ConstValue::Unresolved(ConstError::Cyclic));
    assert_eq!(
        value("missing"),
        ConstValue::Unresolved(ConstError::Unresolved)
    );
}

// ---------------------------------------------------------------------------
// Cross-package types
// ---------------------------------------------------------------------------

#[test]
fn a_field_type_from_a_dependency_resolves() {
    // The bug this whole project fixes: a payload type from another module
    // must resolve rather than silently describing no payload.
    let db = TestDatabase::new();
    let (ws, _) = TestWorkspace::new()
        .dep(
            "example.dev/uuid",
            "uuid",
            &[("uuid.go", "package uuid\n\ntype UUID [16]byte\n")],
        )
        .file(
            "svc/svc.go",
            "package svc\n\nimport \"example.dev/uuid\"\n\ntype Params struct {\n\tID uuid.UUID\n}\n",
        )
        .build(&db);
    let svc = pkg(&db, ws, "example.com/svc");

    let fields = own_fields(&db, def_type(&db, def(&db, svc, "Params")));
    let TyKind::Named { def: uuid_def, .. } = fields[0].ty.kind(&db) else {
        panic!("expected the dependency's named type");
    };
    assert_eq!(
        &**uuid_def.package(&db).import_path(&db),
        "example.dev/uuid"
    );
    // And it expands: [16]byte.
    assert!(matches!(
        underlying(&db, fields[0].ty).kind(&db),
        TyKind::Array { len: Some(16), .. }
    ));
}

// ---------------------------------------------------------------------------
// Incrementality: the reason the type layer reads only `syntax`
// ---------------------------------------------------------------------------

#[salsa::tracked]
fn probe_field_count<'db>(db: &'db dyn salsa::Database, ty: Ty<'db>) -> usize {
    own_fields(db, ty).len()
}

#[test]
fn a_body_edit_re_runs_no_type_query() {
    use encore_gotypes::testing::executed_queries;
    use encore_gotypes::{FileOrigin, GoFile};
    use salsa::Setter;
    use std::sync::Arc;

    let base = "package svc\n\ntype User struct {\n\tName string\n}\n\nfunc Get() string {\n\treturn \"a\"\n}\n";
    let mut db = TestDatabase::new();
    let (ws, files) = TestWorkspace::new().file("svc/svc.go", base).build(&db);
    let svc = pkg(&db, ws, "example.com/svc");
    let user = def(&db, svc, "User");
    let _ = probe_field_count(&db, def_type(&db, user));
    db.take_events();

    files["/app/svc/svc.go"]
        .set_text(&mut db)
        .to(Arc::from(base.replace("return \"a\"", "return \"b\"")));

    // Re-derive everything a consumer would.
    let _ = GoFile::new(&db, FileOrigin::App(files["/app/svc/svc.go"]));
    let svc = pkg(&db, ws, "example.com/svc");
    let user = def(&db, svc, "User");
    let _ = probe_field_count(&db, def_type(&db, user));
    let events = db.take_events();

    let ran = executed_queries(&db, &events);
    for query in ["def_type", "underlying", "own_fields", "probe_field_count"] {
        assert!(
            !ran.iter().any(|name| name == query),
            "a body edit must not re-run `{query}`, but it ran:\n{ran:?}"
        );
    }
}
