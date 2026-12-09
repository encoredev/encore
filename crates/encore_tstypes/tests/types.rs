//! The type layer's semantics: resolution across files and packages,
//! generics, utility types, and the laziness rules (Named identity,
//! intersection preservation) the API Framework analysis depends on.

use encore_tstypes::testing::{module, workspace};
use encore_tstypes::{
    Basic, Env, Invalid, Lit, Resolution, Ty, TyKind, TypeExpr, concrete, module_exports,
    resolve_type_expr, type_of_def,
};

fn resolve_named<'db>(
    db: &'db dyn salsa::Database,
    ws: encore_tstypes::TsWorkspace,
    m: encore_tstypes::TsModule<'db>,
    name: &str,
) -> Ty<'db> {
    let expr = TypeExpr::Ref {
        name: encore_tstypes::RefName::plain(name),
        args: vec![],
    };
    resolve_type_expr(db, ws, m, &expr, &Env::default())
}

/// Resolve a name and expand it to its concrete structure.
fn concrete_named<'db>(
    db: &'db dyn salsa::Database,
    ws: encore_tstypes::TsWorkspace,
    m: encore_tstypes::TsModule<'db>,
    name: &str,
) -> TyKind<'db> {
    let t = resolve_named(db, ws, m, name);
    concrete(db, ws, t).kind(db)
}

fn field_names<'a, 'db>(kind: &'a TyKind<'db>) -> Vec<&'a str> {
    match kind {
        TyKind::Object(obj) => obj.fields.iter().map(|f| f.name.as_ref()).collect(),
        other => panic!("expected object, got {other:?}"),
    }
}

#[test]
fn keywords_literals_and_containers_resolve() {
    let db = salsa::DatabaseImpl::default();
    let ws = workspace(
        &db,
        &[(
            "a.ts",
            r#"
            export interface User {
                name: string;
                age?: number;
                tags: string[];
                kind: "admin" | "member";
                pair: [string, number];
            }
            "#,
        )],
    );
    let m = module(&db, ws, "a.ts");

    let TyKind::Object(obj) = concrete_named(&db, ws, m, "User") else {
        panic!("expected object");
    };
    assert_eq!(obj.fields.len(), 5);
    assert_eq!(obj.fields[0].typ.kind(&db), TyKind::Basic(Basic::String));
    assert!(obj.fields[1].optional);
    assert_eq!(obj.fields[1].typ.kind(&db), TyKind::Basic(Basic::Number));
    assert!(matches!(obj.fields[2].typ.kind(&db), TyKind::Array(_)));
    let TyKind::Union(kinds) = obj.fields[3].typ.kind(&db) else {
        panic!("expected union");
    };
    assert_eq!(kinds.len(), 2);
    assert!(matches!(obj.fields[4].typ.kind(&db), TyKind::Tuple(t) if t.len() == 2));
}

#[test]
fn names_resolve_across_files_and_reexports() {
    let db = salsa::DatabaseImpl::default();
    let ws = workspace(
        &db,
        &[
            (
                "svc/api.ts",
                r#"import { User } from "../models/user";
                export interface Req { user: User }"#,
            ),
            ("models/user.ts", r#"export { User } from "./internal";"#),
            (
                "models/internal.ts",
                r#"export interface User { id: string }"#,
            ),
        ],
    );
    let m = module(&db, ws, "svc/api.ts");

    let TyKind::Object(obj) = concrete_named(&db, ws, m, "Req") else {
        panic!("expected object");
    };
    // `user` is Named — identity preserved through the re-export chain,
    // pointing at the *declaring* module.
    let TyKind::Named { def, .. } = obj.fields[0].typ.kind(&db) else {
        panic!("expected named type, got {:?}", obj.fields[0].typ.kind(&db));
    };
    assert_eq!(&*def.module(&db).path(&db), "/app/models/internal.ts");

    // And expanding it reaches the declaration's shape.
    let expanded = concrete(&db, ws, obj.fields[0].typ).kind(&db);
    assert_eq!(field_names(&expanded), ["id"]);
}

#[test]
fn dependency_modules_resolve_through_node_modules() {
    let db = salsa::DatabaseImpl::default();
    let ws = workspace(
        &db,
        &[
            (
                "a.ts",
                r#"import { Wrapped } from "somelib";
                   export type Box = Wrapped;"#,
            ),
            (
                "node_modules/somelib/index.d.ts",
                r#"export interface Wrapped { value: string }"#,
            ),
        ],
    );
    let m = module(&db, ws, "a.ts");

    let expanded = concrete_named(&db, ws, m, "Box");
    assert_eq!(field_names(&expanded), ["value"]);
}

#[test]
fn generics_substitute_through_named_types() {
    let db = salsa::DatabaseImpl::default();
    let ws = workspace(
        &db,
        &[(
            "a.ts",
            r#"
            export interface Wrapper<T> { value: T; items: T[] }
            export type Concrete = Wrapper<string>;
            "#,
        )],
    );
    let m = module(&db, ws, "a.ts");

    let TyKind::Object(obj) = concrete_named(&db, ws, m, "Concrete") else {
        panic!("expected object");
    };
    assert_eq!(obj.fields[0].typ.kind(&db), TyKind::Basic(Basic::String));
    let TyKind::Array(elem) = obj.fields[1].typ.kind(&db) else {
        panic!("expected array");
    };
    assert_eq!(elem.kind(&db), TyKind::Basic(Basic::String));
}

#[test]
fn left_out_type_arguments_take_their_defaults() {
    let db = salsa::DatabaseImpl::default();
    let ws = workspace(
        &db,
        &[(
            "a.ts",
            r#"
            export interface Pair<A, B = string, C = A> { a: A; b: B; c: C }
            export type One = Pair<boolean>;
            export type Two = Pair<boolean, number>;
            "#,
        )],
    );
    let m = module(&db, ws, "a.ts");

    // The defaults fill in what a reference leaves out, a default naming an
    // earlier parameter bound to its argument.
    let TyKind::Object(obj) = concrete_named(&db, ws, m, "One") else {
        panic!("expected object");
    };
    let kinds: Vec<TyKind> = obj.fields.iter().map(|f| f.typ.kind(&db)).collect();
    assert_eq!(
        kinds,
        [
            TyKind::Basic(Basic::Boolean),
            TyKind::Basic(Basic::String),
            TyKind::Basic(Basic::Boolean),
        ]
    );
    let TyKind::Object(obj) = concrete_named(&db, ws, m, "Two") else {
        panic!("expected object");
    };
    assert_eq!(obj.fields[1].typ.kind(&db), TyKind::Basic(Basic::Number));
    assert_eq!(obj.fields[2].typ.kind(&db), TyKind::Basic(Basic::Boolean));
}

#[test]
fn recursive_types_terminate() {
    let db = salsa::DatabaseImpl::default();
    let ws = workspace(
        &db,
        &[(
            "a.ts",
            r#"export interface Node { value: string; next?: Node }"#,
        )],
    );
    let m = module(&db, ws, "a.ts");

    // Expansion is lazy: the recursive reference stays Named.
    let TyKind::Object(obj) = concrete_named(&db, ws, m, "Node") else {
        panic!("expected object");
    };
    assert!(matches!(obj.fields[1].typ.kind(&db), TyKind::Named { .. }));
}

#[test]
fn alias_cycles_are_invalid_not_hangs() {
    let db = salsa::DatabaseImpl::default();
    let ws = workspace(&db, &[("a.ts", "export type A = B; export type B = A;")]);
    let m = module(&db, ws, "a.ts");

    let t = resolve_named(&db, ws, m, "A");
    let result = concrete(&db, ws, t).kind(&db);
    assert_eq!(result, TyKind::Invalid(Invalid::Cyclic));
}

#[test]
fn interface_extends_merges_base_fields() {
    let db = salsa::DatabaseImpl::default();
    let ws = workspace(
        &db,
        &[(
            "a.ts",
            r#"
            interface Base { id: string; kind: string }
            export interface Sub extends Base { kind: "special"; extra: number }
            "#,
        )],
    );
    let m = module(&db, ws, "a.ts");

    let kind = concrete_named(&db, ws, m, "Sub");
    // Base first, own members override.
    assert_eq!(field_names(&kind), ["id", "kind", "extra"]);
    let TyKind::Object(obj) = kind else {
        unreachable!()
    };
    assert_eq!(
        obj.fields[1].typ.kind(&db),
        TyKind::Literal(Lit::Str("special".into()))
    );
}

#[test]
fn enums_become_literal_unions() {
    let db = salsa::DatabaseImpl::default();
    let ws = workspace(
        &db,
        &[(
            "a.ts",
            r#"export enum Color { Red = "red", Blue = "blue" }
               export enum Auto { A, B, C }"#,
        )],
    );
    let m = module(&db, ws, "a.ts");

    let color = resolve_named(&db, ws, m, "Color");
    let TyKind::Union(parts) = concrete(&db, ws, color).kind(&db) else {
        panic!("expected union");
    };
    assert_eq!(parts[0].kind(&db), TyKind::Literal(Lit::Str("red".into())));

    let auto = resolve_named(&db, ws, m, "Auto");
    let TyKind::Union(parts) = concrete(&db, ws, auto).kind(&db) else {
        panic!("expected union");
    };
    assert_eq!(parts[2].kind(&db), TyKind::Literal(Lit::Num(2.0)));
}

#[test]
fn utility_types_evaluate() {
    let db = salsa::DatabaseImpl::default();
    let ws = workspace(
        &db,
        &[(
            "a.ts",
            r#"
            interface User { id: string; name: string; age: number }
            export type Ident = Pick<User, "id" | "name">;
            export type NoId = Omit<User, "id">;
            export type Part = Partial<User>;
            export type Rec = Record<string, number>;
            export type RecLit = Record<"a" | "b", number>;
            export type Keys = keyof User;
            export type AgeOf = User["age"];
            "#,
        )],
    );
    let m = module(&db, ws, "a.ts");

    assert_eq!(
        field_names(&concrete_named(&db, ws, m, "Ident")),
        ["id", "name"]
    );
    assert_eq!(
        field_names(&concrete_named(&db, ws, m, "NoId")),
        ["name", "age"]
    );

    let TyKind::Object(part) = concrete_named(&db, ws, m, "Part") else {
        panic!("expected object");
    };
    assert!(part.fields.iter().all(|f| f.optional));

    let TyKind::Object(rec) = concrete_named(&db, ws, m, "Rec") else {
        panic!("expected object");
    };
    assert!(rec.fields.is_empty());
    assert!(rec.index.is_some());

    assert_eq!(
        field_names(&concrete_named(&db, ws, m, "RecLit")),
        ["a", "b"]
    );

    let TyKind::Union(keys) = concrete_named(&db, ws, m, "Keys") else {
        panic!("expected union");
    };
    assert_eq!(keys.len(), 3);

    assert_eq!(
        concrete_named(&db, ws, m, "AgeOf"),
        TyKind::Basic(Basic::Number)
    );
}

#[test]
fn mapped_types_evaluate_over_literal_keys() {
    let db = salsa::DatabaseImpl::default();
    let ws = workspace(
        &db,
        &[(
            "a.ts",
            r#"
            interface User { id: string; age: number }
            export type Copies = { [K in keyof User]: User[K] };
            "#,
        )],
    );
    let m = module(&db, ws, "a.ts");

    let TyKind::Object(obj) = concrete_named(&db, ws, m, "Copies") else {
        panic!("expected object");
    };
    assert_eq!(obj.fields.len(), 2);
    assert_eq!(obj.fields[0].typ.kind(&db), TyKind::Basic(Basic::String));
    assert_eq!(obj.fields[1].typ.kind(&db), TyKind::Basic(Basic::Number));
}

/// The marker rule: an intersection component that is a Named type keeps its
/// identity through `concrete`, so a consumer can recognize (say) a
/// validation marker by its def's module path without expanding it.
#[test]
fn intersections_preserve_named_components() {
    let db = salsa::DatabaseImpl::default();
    let ws = workspace(
        &db,
        &[
            (
                "a.ts",
                r#"import { MinLen } from "markers";
                   export type Name = string & MinLen<3>;"#,
            ),
            (
                "node_modules/markers/index.d.ts",
                r#"export interface MinLen<N> { __minLen?: N }"#,
            ),
        ],
    );
    let m = module(&db, ws, "a.ts");

    // The alias itself stays Named (lazy); one `underlying` step exposes
    // the intersection without expanding its components.
    let alias = resolve_named(&db, ws, m, "Name");
    assert!(matches!(alias.kind(&db), TyKind::Named { .. }));
    let t = encore_tstypes::underlying(&db, ws, alias);
    let TyKind::Intersection(parts) = t.kind(&db) else {
        panic!("expected intersection, got {:?}", t.kind(&db));
    };
    assert_eq!(parts[0].kind(&db), TyKind::Basic(Basic::String));
    let TyKind::Named { def, args } = parts[1].kind(&db) else {
        panic!("expected the marker to stay Named");
    };
    assert_eq!(&**def.name(&db), "MinLen");
    assert!(def.module(&db).path(&db).contains("node_modules/markers"));
    assert_eq!(args[0].kind(&db), TyKind::Literal(Lit::Num(3.0)));
}

#[test]
fn unresolved_globals_are_marked_not_errors() {
    let db = salsa::DatabaseImpl::default();
    let ws = workspace(
        &db,
        &[(
            "a.ts",
            r#"export interface Evt { at: Date; buf: Uint8Array }"#,
        )],
    );
    let m = module(&db, ws, "a.ts");

    let TyKind::Object(obj) = concrete_named(&db, ws, m, "Evt") else {
        panic!("expected object");
    };
    assert_eq!(obj.fields[0].typ.kind(&db), TyKind::Basic(Basic::Date));
    assert!(matches!(
        obj.fields[1].typ.kind(&db),
        TyKind::Unresolved { name, .. } if &*name == "Uint8Array"
    ));
}

#[test]
fn a_type_wins_over_a_value_of_the_same_name() {
    // TypeScript keeps values and types in separate namespaces, and a module
    // may export both under one name — `encore.dev/api`'s `HttpStatus` is a
    // const beside a type alias. A type reference means the type, whichever
    // was declared first.
    let db = salsa::DatabaseImpl::default();
    let ws = workspace(
        &db,
        &[(
            "a.ts",
            r#"export const Status = { OK: 200 };
               export type Status = number;
               export interface Resp { status: Status }"#,
        )],
    );
    let m = module(&db, ws, "a.ts");

    assert_eq!(
        concrete_named(&db, ws, m, "Status"),
        TyKind::Basic(Basic::Number)
    );

    let TyKind::Object(obj) = concrete_named(&db, ws, m, "Resp") else {
        panic!("expected object");
    };
    assert_eq!(
        concrete(&db, ws, obj.fields[0].typ).kind(&db),
        TyKind::Basic(Basic::Number)
    );
}

#[test]
fn namespace_imports_resolve_qualified_names() {
    let db = salsa::DatabaseImpl::default();
    let ws = workspace(
        &db,
        &[
            (
                "a.ts",
                r#"import * as models from "./models";
                   export type Req = { user: models.User };"#,
            ),
            ("models.ts", r#"export interface User { id: string }"#),
        ],
    );
    let m = module(&db, ws, "a.ts");

    let TyKind::Object(obj) = concrete_named(&db, ws, m, "Req") else {
        panic!("expected object");
    };
    let expanded = concrete(&db, ws, obj.fields[0].typ).kind(&db);
    assert_eq!(field_names(&expanded), ["id"]);
}

#[test]
fn export_maps_follow_stars() {
    let db = salsa::DatabaseImpl::default();
    let ws = workspace(
        &db,
        &[
            (
                "barrel.ts",
                r#"export * from "./one"; export * from "./two";"#,
            ),
            ("one.ts", "export interface A { a: string }"),
            ("two.ts", "export interface B { b: string }"),
        ],
    );
    let barrel = module(&db, ws, "barrel.ts");
    let exports = module_exports(&db, ws, barrel);
    assert!(exports.names.contains_key("A"));
    assert!(exports.names.contains_key("B"));
}

#[test]
fn type_of_def_is_reachable_via_resolution() {
    let db = salsa::DatabaseImpl::default();
    let ws = workspace(&db, &[("a.ts", "export interface User { id: string }")]);
    let m = module(&db, ws, "a.ts");

    let Resolution::Def(def) =
        encore_tstypes::resolve_type_name(&db, ws, m, encore_tstypes::RefName::plain("User"))
    else {
        panic!("expected def");
    };
    let t = type_of_def(&db, ws, def);
    assert!(matches!(t.kind(&db), TyKind::Object(_)));
}

#[test]
fn doc_comments_ride_declarations_and_fields() {
    // Docs are output — they travel into the metadata beside the schema — so the
    // item tree keeps them, in both spellings a TypeScript author uses.
    let db = salsa::DatabaseImpl::default();
    let ws = workspace(
        &db,
        &[(
            "a.ts",
            r#"
/**
 * A user of the system.
 *
 * Two lines, and the JSDoc stars are not part of the text.
 */
export interface User {
  /** The user's id. */
  id: string;
  // A line comment counts too.
  name: string;
  email: string;
}
"#,
        )],
    );
    let m = module(&db, ws, "a.ts");

    let items = encore_tstypes::module_items(&db, m);
    let decl = items.decls.iter().find(|d| &*d.name == "User").unwrap();
    assert_eq!(
        decl.doc.as_deref(),
        Some("A user of the system.\n\nTwo lines, and the JSDoc stars are not part of the text.")
    );

    // Field docs come back through the resolved type, which is where the schema
    // builder reads them.
    let TyKind::Object(obj) = concrete_named(&db, ws, m, "User") else {
        panic!("expected object");
    };
    let docs: Vec<Option<&str>> = obj.fields.iter().map(|f| f.doc.as_deref()).collect();
    assert_eq!(
        docs,
        [
            Some("The user's id."),
            Some("A line comment counts too."),
            None
        ]
    );
}

#[test]
fn default_exports_resolve_through_default_imports() {
    let db = encore_tstypes::testing::TestDatabase::new();
    let ws = workspace(
        &db,
        &[
            ("db.ts", "const db = 1;\nexport default db;\n"),
            ("topic.ts", "export default new Map();\n"),
            (
                "main.ts",
                "import db from \"./db\";\nimport topic from \"./topic\";\nexport { db, topic };\n",
            ),
        ],
    );
    let main = module(&db, ws, "main.ts");
    let exports = module_exports(&db, ws, main);
    // `db` re-exports db.ts's local `db`; `topic` is topic.ts's unnamed default.
    let db_def = exports.names.get("db").expect("db resolves");
    assert_eq!(&**db_def.name(&db), "db");
    assert_eq!(db_def.module(&db), module(&db, ws, "db.ts"));
    let topic_def = exports.names.get("topic").expect("topic resolves");
    assert_eq!(&**topic_def.name(&db), "default");
    assert_eq!(topic_def.module(&db), module(&db, ws, "topic.ts"));
}

#[test]
fn conditional_types_decide_once_their_parameters_are_bound() {
    let db = salsa::DatabaseImpl::default();
    let ws = workspace(
        &db,
        &[(
            "a.ts",
            r#"
            export type Wrap<V> = V extends string ? { text: V } : { value: V };
            export type NotNull<V> = V extends null | undefined ? never : V;
            export type S = Wrap<string>;
            export type D = Wrap<"x" | 2>;
            export type N = NotNull<string | null>;
            export type Open = Wrap<number>["value"];
            "#,
        )],
    );
    let m = module(&db, ws, "a.ts");
    assert_eq!(field_names(&concrete_named(&db, ws, m, "S")), ["text"]);
    // A union argument distributes over a bare parameter.
    let TyKind::Union(arms) = concrete_named(&db, ws, m, "D") else {
        panic!("expected a union");
    };
    assert_eq!(arms.len(), 2);
    // `never` drops out of the union it distributes to.
    assert_eq!(
        concrete_named(&db, ws, m, "N"),
        TyKind::Basic(Basic::String)
    );
    assert_eq!(
        concrete_named(&db, ws, m, "Open"),
        TyKind::Basic(Basic::Number)
    );
    // The declaration itself stays open: it depends on V.
    let wrap = resolve_named(&db, ws, m, "Wrap");
    assert!(matches!(
        type_of_def(
            &db,
            ws,
            match wrap.kind(&db) {
                TyKind::Named { def, .. } => def,
                _ => panic!(),
            }
        )
        .kind(&db),
        TyKind::Conditional { .. }
    ));
}

#[test]
fn typeof_reads_annotations_and_literal_initializers() {
    let db = salsa::DatabaseImpl::default();
    let ws = workspace(
        &db,
        &[(
            "a.ts",
            r#"
            const defaults = { retries: 3, tags: ["a"] };
            const mode = "fast";
            let loose = "fast";
            const typed: { n: number } = { n: 1 };
            const made = make();
            export type D = typeof defaults;
            export type M = typeof mode;
            export type L = typeof loose;
            export type T = typeof typed;
            export type X = typeof made;
            "#,
        )],
    );
    let m = module(&db, ws, "a.ts");
    let TyKind::Object(d) = concrete_named(&db, ws, m, "D") else {
        panic!("expected object");
    };
    assert_eq!(d.fields[0].typ.kind(&db), TyKind::Basic(Basic::Number));
    assert_eq!(
        concrete_named(&db, ws, m, "M"),
        TyKind::Literal(Lit::Str("fast".into()))
    );
    assert_eq!(
        concrete_named(&db, ws, m, "L"),
        TyKind::Basic(Basic::String)
    );
    assert_eq!(field_names(&concrete_named(&db, ws, m, "T")), ["n"]);
    // A call's result would take inference.
    assert!(matches!(
        concrete_named(&db, ws, m, "X"),
        TyKind::Invalid(_)
    ));
}

#[test]
fn enum_members_and_element_types_resolve() {
    let db = salsa::DatabaseImpl::default();
    let ws = workspace(
        &db,
        &[(
            "a.ts",
            r#"
            export enum Color { Red = "red", Green = "green" }
            export type R = Color.Red;
            export type E = string[][number];
            export type U = [string, number][number];
            export type First = [string, number][0];
            "#,
        )],
    );
    let m = module(&db, ws, "a.ts");
    assert_eq!(
        concrete_named(&db, ws, m, "R"),
        TyKind::Literal(Lit::Str("red".into()))
    );
    assert_eq!(
        concrete_named(&db, ws, m, "E"),
        TyKind::Basic(Basic::String)
    );
    assert!(matches!(concrete_named(&db, ws, m, "U"), TyKind::Union(ref u) if u.len() == 2));
    assert_eq!(
        concrete_named(&db, ws, m, "First"),
        TyKind::Basic(Basic::String)
    );
}

// ---- types whose evaluation waits for a type parameter ---------------------

/// `t` as TypeScript would write it, expanded: what the tests below compare.
fn show<'db>(db: &'db dyn salsa::Database, ws: encore_tstypes::TsWorkspace, t: Ty<'db>) -> String {
    let t = concrete(db, ws, t);
    let list = |parts: &[Ty<'db>], sep: &str| {
        parts
            .iter()
            .map(|p| show(db, ws, *p))
            .collect::<Vec<_>>()
            .join(sep)
    };
    match t.kind(db) {
        TyKind::Basic(b) => format!("{b:?}").to_lowercase(),
        TyKind::Literal(Lit::Str(s)) => format!("{s:?}"),
        TyKind::Literal(Lit::Num(n)) => format!("{n}"),
        TyKind::Literal(Lit::Bool(b)) => format!("{b}"),
        TyKind::Array(e) => format!("({})[]", show(db, ws, e)),
        TyKind::Tuple(els) => format!(
            "[{}]",
            els.iter()
                .map(|e| show(db, ws, e.typ) + if e.optional { "?" } else { "" })
                .collect::<Vec<_>>()
                .join(", ")
        ),
        TyKind::Object(obj) => {
            let mut members: Vec<String> = obj
                .fields
                .iter()
                .map(|f| {
                    format!(
                        "{}{}: {}",
                        f.name,
                        if f.optional { "?" } else { "" },
                        show(db, ws, f.typ)
                    )
                })
                .collect();
            if let Some((k, v)) = obj.index {
                members.push(format!("[{}]: {}", show(db, ws, k), show(db, ws, v)));
            }
            format!("{{ {} }}", members.join("; "))
        }
        TyKind::Union(parts) => list(&parts, " | "),
        TyKind::Intersection(parts) => list(&parts, " & "),
        TyKind::Param { name, .. } => name.to_string(),
        TyKind::Invalid(Invalid::Unsupported(why)) => format!("<invalid: {why}>"),
        other => format!("<{other:?}>"),
    }
}

/// What each of `names`, declared in `src`, expands to.
fn shown(src: &str, names: &[&str]) -> Vec<String> {
    shown_in(&[("a.ts", src)], names)
}

fn shown_in(files: &[(&str, &str)], names: &[&str]) -> Vec<String> {
    let db = salsa::DatabaseImpl::default();
    let ws = workspace(&db, files);
    let m = module(&db, ws, files[0].0);
    names
        .iter()
        .map(|n| show(&db, ws, resolve_named(&db, ws, m, n)))
        .collect()
}

const USER: &str = "interface User { id: string; name?: string; age: number }\n";

#[test]
fn utility_types_over_a_type_parameter_wait_for_it() {
    let src = format!(
        r#"{USER}
        type WithoutId<T> = Omit<T, "id">;
        type Draft<T> = Partial<T> & {{ id: string }};
        type Only<T, K extends keyof T> = Pick<T, K>;
        type Complete<T> = Required<T>;
        type Dict<K extends string, V> = Record<K, V>;
        type Present<T> = NonNullable<T>;
        type Without<T, U> = Exclude<T, U>;
        interface Page<T extends User> {{ items: Pick<T, "id">[]; first: Omit<T, "age"> }}
        export type A = WithoutId<User>;
        export type B = Draft<User>;
        export type C = Only<User, "id" | "age">;
        export type D = Complete<User>;
        export type E = Dict<"x" | "y", number>;
        export type F = Present<string | null | undefined>;
        export type G = Without<"a" | "b" | 1, string>;
        export type H = Page<User>;
        "#
    );
    assert_eq!(
        shown(&src, &["A", "B", "C", "D", "E", "F", "G", "H"]),
        [
            "{ name?: string; age: number }",
            "{ id: string; name?: string; age?: number }",
            "{ id: string; age: number }",
            "{ id: string; name: string; age: number }",
            "{ x: number; y: number }",
            "string",
            "1",
            "{ items: ({ id: string })[]; first: { id: string; name?: string } }",
        ]
    );
}

#[test]
fn a_generic_declaration_with_an_open_operator_is_deferred() {
    let db = salsa::DatabaseImpl::default();
    let ws = workspace(
        &db,
        &[(
            "a.ts",
            r#"
            export type WithoutId<T> = Omit<T, "id">;
            export type Held<T> = Partial<{ value: T }>;
            "#,
        )],
    );
    let m = module(&db, ws, "a.ts");
    let body = |name: &str| {
        let TyKind::Named { def, .. } = resolve_named(&db, ws, m, name).kind(&db) else {
            panic!("expected a named type");
        };
        type_of_def(&db, ws, def).kind(&db)
    };
    // It has no members until `T` is bound.
    assert!(matches!(body("WithoutId"), TyKind::Deferred { .. }));
    // What only holds `T` has its shape already: `{ value?: T }`.
    let TyKind::Object(obj) = body("Held") else {
        panic!("expected an object");
    };
    assert!(obj.fields[0].optional);
    assert!(matches!(obj.fields[0].typ.kind(&db), TyKind::Param { .. }));
}

#[test]
fn keyof_and_indexed_access_over_a_type_parameter() {
    let src = format!(
        r#"{USER}
        type Keys<T> = keyof T;
        type Values<T> = T[keyof T];
        type Prop<T, K extends keyof T> = T[K];
        type Elem<T extends unknown[]> = T[number];
        const Role = {{ Admin: "admin", User: "user" }} as const;
        type ObjectValues<T> = T[keyof T];
        export type A = Keys<User>;
        export type B = Values<User>;
        export type C = Prop<User, "age">;
        export type D = Prop<User, "name">;
        export type E = Elem<string[]>;
        export type F = ObjectValues<typeof Role>;
        "#
    );
    assert_eq!(
        shown(&src, &["A", "B", "C", "D", "E", "F"]),
        [
            r#""id" | "name" | "age""#,
            "string | undefined | number",
            "number",
            "string | undefined",
            "string",
            r#""admin" | "user""#,
        ]
    );
}

#[test]
fn keyof_reads_unions_index_signatures_and_any() {
    let src = r#"
        export type A = keyof ({ a: 1; b: 2 } | { b: 3; c: 4 });
        export type B = keyof Record<string, number>;
        export type C = keyof { a: 1; [k: string]: unknown };
        export type D = keyof {};
        export type E = keyof unknown;
        export type F = keyof ({ a: 1 } & { b: 2 });
        "#;
    assert_eq!(
        shown(src, &["A", "B", "C", "D", "E", "F"]),
        [
            r#""b""#,
            "string",
            r#""a" | string"#,
            "never",
            "never",
            r#""a" | "b""#
        ]
    );
}

#[test]
fn mapped_types_over_a_type_parameter() {
    let src = format!(
        r#"{USER}
        type Nullable<T> = {{ [K in keyof T]: T[K] | null }};
        type Optional<T> = {{ [K in keyof T]?: T[K] }};
        type Concrete<T> = {{ [K in keyof T]-?: T[K] }};
        type Flags<K extends string> = {{ [P in K]: boolean }};
        type Getters<T> = {{ [K in keyof T as K extends "id" ? never : K]: T[K] }};
        type Renamed<T> = {{ [K in keyof T as K extends "id" ? "key" : K]: T[K] }};
        type Strings<T> = {{ [K in keyof T as T[K] extends string ? K : never]: T[K] }};
        export type A = Nullable<User>;
        export type B = Optional<User>;
        export type C = Concrete<User>;
        export type D = Flags<"a" | "b">;
        export type E = Getters<User>;
        export type F = Renamed<User>;
        export type G = Strings<User>;
        export type H = {{ [K in 1 | 2]: K }};
        export type I = {{ [K in string]: number }};
        "#
    );
    assert_eq!(
        shown(&src, &["A", "B", "C", "D", "E", "F", "G", "H", "I"]),
        [
            // A member keeps whether the one it maps is optional.
            "{ id: string | null; name?: string | null; age: number | null }",
            "{ id?: string; name?: string; age?: number }",
            "{ id: string; name: string; age: number }",
            "{ a: boolean; b: boolean }",
            "{ name?: string; age: number }",
            "{ key: string; name?: string; age: number }",
            "{ id: string }",
            "{ 1: 1; 2: 2 }",
            "{ [string]: number }",
        ]
    );
}

#[test]
fn a_homomorphic_mapped_type_ends_at_what_has_no_members() {
    let src = r#"
        type DeepPartial<T> = { [K in keyof T]?: DeepPartial<T[K]> };
        interface Address { city: string; zip: string | null }
        interface User { name: string; tags: string[]; address: Address; at: Date }
        export type A = DeepPartial<User>;
        export type B = DeepPartial<string | null>;
        export type C = DeepPartial<[string, number]>;
        "#;
    assert_eq!(
        shown(src, &["A", "B", "C"]),
        [
            "{ name?: string; tags?: (string)[]; \
             address?: { city?: string; zip?: string | null }; at?: date }",
            "string | null",
            "[string?, number?]",
        ]
    );
}

#[test]
fn utility_types_distribute_and_compare_by_assignability() {
    let src = r#"
        export type A = Partial<{ a: 1 } | { b: 2 }>;
        export type B = Exclude<"a" | 1 | true, string | number>;
        export type C = Extract<"a" | "b" | 1, string>;
        export type D = Required<{ a?: string; b?: number | undefined }>;
        export type E = Partial<string>;
        export type F = Pick<{ a: 1; [k: string]: unknown }, "a">;
        export type G = Record<1 | 2, string>;
        export type H = Awaited<Promise<string>>;
        "#;
    assert_eq!(
        shown(src, &["A", "B", "C", "D", "E", "F", "G", "H"]),
        [
            "{ a?: 1 } | { b?: 2 }",
            "true",
            r#""a" | "b""#,
            "{ a: string; b: number }",
            "string",
            "{ a: 1 }",
            "{ 1: string; 2: string }",
            "string",
        ]
    );
}

#[test]
fn conditional_types_infer() {
    let src = r#"
        interface Box<T> { value: T }
        type Elem<T> = T extends (infer U)[] ? U : never;
        type Unbox<T> = T extends Box<infer U> ? U : T;
        type Data<T> = T extends { data: infer D } ? D : never;
        type Unpromise<T> = T extends Promise<infer U> ? U : T;
        type Values<T> = T extends Record<string, infer V> ? V : never;
        type Pair<T> = T extends [infer A, infer B] ? { first: A; second: B } : never;
        type Both<T> = T extends { a: infer U; b: infer U } ? U : never;
        export type A = Elem<string[]>;
        export type B = Elem<number>;
        export type C = Unbox<Box<number>>;
        export type D = Unbox<string>;
        export type E = Data<{ data: { id: string } }>;
        export type F = Unpromise<Promise<boolean>>;
        export type G = Values<{ a: 1; b: "x" }>;
        export type H = Pair<[string, number]>;
        export type I = Both<{ a: string; b: number }>;
        export type J = Elem<string[] | number[]>;
        export type K = Unbox<{ value: Date }>;
        "#;
    assert_eq!(
        shown(
            src,
            &["A", "B", "C", "D", "E", "F", "G", "H", "I", "J", "K"]
        ),
        [
            "string",
            "never",
            "number",
            "string",
            "{ id: string }",
            "boolean",
            r#"1 | "x""#,
            "{ first: string; second: number }",
            "string | number",
            // Distributed: each member infers for itself.
            "string | number",
            // Matched by structure, through the generic's definition.
            "date",
        ]
    );
}

#[test]
fn a_conditional_type_distributes_wherever_its_parameter_is_bound() {
    // Within a type that waited for `T`, the parameter is bound by the time
    // the condition is read: it distributes all the same.
    let src = r#"
        type Wrapped<T> = Partial<{ v: T extends string ? "s" : "n" }>;
        type Arrays<T> = T extends unknown ? T[] : never;
        export type A = Wrapped<"x" | 3>;
        export type B = Arrays<string | number>;
        "#;
    assert_eq!(
        shown(src, &["A", "B"]),
        [r#"{ v?: "s" | "n" }"#, "(string)[] | (number)[]"]
    );
}

#[test]
fn typeof_reads_enums_and_members() {
    let src = r#"
        enum Color { Red = "red", Green = "green" }
        const config = { limits: { max: 10 as number, name: "x" }, tags: ["a"] };
        const LEVELS = { low: 1, high: 2 } as const;
        export type A = keyof typeof Color;
        export type B = (typeof Color)[keyof typeof Color];
        export type C = typeof config.limits;
        export type D = typeof config.limits.max;
        export type E = typeof Color.Red;
        export type F = (typeof LEVELS)[keyof typeof LEVELS];
        "#;
    assert_eq!(
        shown(src, &["A", "B", "C", "D", "E", "F"]),
        [
            r#""Red" | "Green""#,
            r#""red" | "green""#,
            "{ max: number; name: string }",
            "number",
            r#""red""#,
            "1 | 2",
        ]
    );
}

#[test]
fn namespaces_resolve_qualified_names() {
    let files = [
        (
            "a.ts",
            r#"
            import { Shop, models } from "./b";
            import * as b from "./b";
            namespace Local { export interface Item { n: number } export type Items = Item[] }
            export type A = Shop.Order;
            export type B = Shop.Inner.Line;
            export type C = models.Product;
            export type D = b.Shop.Order;
            export type E = Local.Items;
            export type F = b.models.Product;
            "#,
        ),
        (
            "b.ts",
            r#"
            export namespace Shop {
              export interface Order { id: string; lines: Inner.Line[]; status: Status }
              export type Status = "open" | "paid";
              export namespace Inner { export interface Line { sku: string } }
            }
            export * as models from "./c";
            "#,
        ),
        ("c.ts", "export interface Product { sku: string }\n"),
    ];
    assert_eq!(
        shown_in(&files, &["A", "B", "C", "D", "E", "F"]),
        [
            r#"{ id: string; lines: ({ sku: string })[]; status: "open" | "paid" }"#,
            "{ sku: string }",
            "{ sku: string }",
            r#"{ id: string; lines: ({ sku: string })[]; status: "open" | "paid" }"#,
            "({ n: number })[]",
            "{ sku: string }",
        ]
    );
}

#[test]
fn a_default_exported_interface_resolves() {
    let files = [
        ("a.ts", "import User from \"./b\";\nexport type A = User;\n"),
        ("b.ts", "export default interface User { id: string }\n"),
    ];
    assert_eq!(shown_in(&files, &["A"]), ["{ id: string }"]);
}

#[test]
fn an_interface_merges_its_declarations() {
    let src = r#"
        interface Base { at: Date }
        interface User { id: string }
        interface User extends Base { name: string }
        export type A = User;
        "#;
    assert_eq!(
        shown(src, &["A"]),
        ["{ id: string; at: date; name: string }"]
    );
}

#[test]
fn an_unresolved_name_says_whether_it_was_imported() {
    let db = salsa::DatabaseImpl::default();
    let ws = workspace(
        &db,
        &[(
            "a.ts",
            r#"
            import { Thing } from "some-package";
            export type A = Thing;
            export type B = Blob;
            "#,
        )],
    );
    let m = module(&db, ws, "a.ts");
    let imported = |name: &str| match concrete_named(&db, ws, m, name) {
        TyKind::Unresolved { imported, .. } => imported,
        other => panic!("expected an unresolved name, got {other:?}"),
    };
    assert!(imported("A"));
    assert!(!imported("B"));
}

#[test]
fn a_type_may_refer_to_itself_through_an_operator() {
    // A member's type is not looked into until asked for, so the operator
    // finds the type it is a member of already declared.
    let db = salsa::DatabaseImpl::default();
    let ws = workspace(
        &db,
        &[(
            "a.ts",
            r#"
            export interface Node { name: string; children: Partial<Node>[]; up?: Omit<Node, "children"> }
            export interface User { id: string; posts: Omit<Post, "author">[] }
            export interface Post { title: string; author: Pick<User, "id"> }
            "#,
        )],
    );
    let m = module(&db, ws, "a.ts");
    let TyKind::Object(node) = concrete_named(&db, ws, m, "Node") else {
        panic!("expected an object");
    };
    assert!(matches!(
        node.fields[1].typ.kind(&db),
        TyKind::Array(e) if matches!(e.kind(&db), TyKind::Deferred { .. })
    ));
    let TyKind::Array(child) = node.fields[1].typ.kind(&db) else {
        panic!("expected an array");
    };
    let TyKind::Object(child) = concrete(&db, ws, child).kind(&db) else {
        panic!("expected an object");
    };
    assert!(child.fields.iter().all(|f| f.optional));
    assert_eq!(
        field_names(&concrete(&db, ws, node.fields[2].typ).kind(&db)),
        ["name", "up"]
    );

    let TyKind::Object(user) = concrete_named(&db, ws, m, "User") else {
        panic!("expected an object");
    };
    let TyKind::Array(post) = user.fields[1].typ.kind(&db) else {
        panic!("expected an array");
    };
    assert_eq!(field_names(&concrete(&db, ws, post).kind(&db)), ["title"]);
}

#[test]
fn an_operator_that_is_its_own_operand_is_left_unapplied() {
    let db = salsa::DatabaseImpl::default();
    let ws = workspace(&db, &[("a.ts", "export interface A { x: A[\"x\"] }\n")]);
    let m = module(&db, ws, "a.ts");
    let TyKind::Object(a) = concrete_named(&db, ws, m, "A") else {
        panic!("expected an object");
    };
    assert!(matches!(
        concrete(&db, ws, a.fields[0].typ).kind(&db),
        TyKind::Deferred { .. }
    ));
}
