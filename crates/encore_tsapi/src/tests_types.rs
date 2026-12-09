//! TypeScript types as an endpoint's schemas describe them: one test per
//! form of type the analysis resolves (through `encore_tstypes`), each
//! declared in the service and reached from an endpoint's response.

use encore_apimodel::*;

use crate::tests::run;

/// The prelude every module starts with: an endpoint returning `T`.
const ENDPOINT: &str =
    "\nexport const get = api({}, async (): Promise<T> => { throw new Error(); });\n";

/// Analyzes the service with `users/types.ts` holding `src` (which declares
/// `T`, the response) and any `extra` modules.
fn analysis(src: &str, extra: &[(&str, &str)]) -> Analysis {
    let main = format!("import {{ api }} from \"@encore.dev/framework\";\n{src}{ENDPOINT}");
    let mut files: Vec<(&str, &str)> = vec![("users/types.ts", main.as_str())];
    files.extend_from_slice(extra);
    run(&files)
}

/// `T`'s members, with no diagnostics.
fn members(src: &str) -> Vec<StructField> {
    members_with(src, &[])
}

fn members_with(src: &str, extra: &[(&str, &str)]) -> Vec<StructField> {
    let a = analysis(src, extra);
    assert!(a.diagnostics.is_empty(), "{src}\n{:#?}", a.diagnostics);
    let t = declared(&a.api, "T");
    match &t.schema.kind {
        SchemaKind::Struct { fields, .. } => fields.clone(),
        other => panic!("T is not an object: {other:#?}"),
    }
}

fn declared<'a>(api: &'a ServiceApi, name: &str) -> &'a TypeDecl {
    api.types
        .iter()
        .find(|t| t.ty.name == name)
        .unwrap_or_else(|| panic!("no declaration of {name}: {:#?}", api.types))
}

/// The schema of `T`'s member `name`.
fn member(fields: &[StructField], name: &str) -> StructField {
    fields
        .iter()
        .find(|f| f.name == name)
        .cloned()
        .unwrap_or_else(|| panic!("no member {name}: {fields:#?}"))
}

/// The schema of the one field `f` of a `T` whose type is `ty`.
fn field(ty: &str) -> StructField {
    member(
        &members(&format!("export interface T {{ f: {ty} }}\n")),
        "f",
    )
}

fn errors(src: &str) -> Vec<String> {
    analysis(src, &[])
        .diagnostics
        .into_iter()
        .map(|d| d.message)
        .collect()
}

fn names(fields: &[StructField]) -> Vec<&str> {
    fields.iter().map(|f| f.name.as_str()).collect()
}

fn string() -> SchemaKind {
    SchemaKind::String(StringFormat::Plain)
}

fn number() -> SchemaKind {
    SchemaKind::Float {
        bits: 64,
        stringified: false,
    }
}

fn str_lit(s: &str) -> Schema {
    Schema::new(SchemaKind::Literal(Literal::Str(s.into())))
}

fn num_lit(n: &str) -> Schema {
    Schema::new(SchemaKind::Literal(Literal::Number(n.into())))
}

/// The members of a union, in order.
fn union(s: &Schema) -> &[Schema] {
    match &s.kind {
        SchemaKind::Union(members) => members,
        other => panic!("not a union: {other:#?}"),
    }
}

fn object_fields(s: &Schema) -> &[StructField] {
    match &s.kind {
        SchemaKind::Struct { fields, .. } => fields,
        other => panic!("not an object: {other:#?}"),
    }
}

// ---- primitives, literals and unions -------------------------------------------

#[test]
fn primitives() {
    for (ty, kind) in [
        ("string", string()),
        ("number", number()),
        ("boolean", SchemaKind::Bool),
        ("Date", SchemaKind::String(StringFormat::DateTime)),
        // Arbitrary precision travels as a decimal string.
        ("bigint", string()),
        ("any", SchemaKind::Any),
        ("unknown", SchemaKind::Any),
        ("object", SchemaKind::Any),
    ] {
        let f = field(ty);
        assert_eq!(f.schema.kind, kind, "{ty}");
        assert!(!f.optional && !f.schema.nullable, "{ty}");
    }
}

#[test]
fn literals_and_literal_unions() {
    assert_eq!(field("\"a\"").schema, str_lit("a"));
    assert_eq!(
        union(&field("\"a\" | \"b\"").schema),
        [str_lit("a"), str_lit("b")]
    );
    assert_eq!(
        union(&field("1 | 2.5").schema),
        [num_lit("1"), num_lit("2.5")]
    );
    assert_eq!(
        field("true").schema.kind,
        SchemaKind::Literal(Literal::Bool(true))
    );
}

#[test]
fn null_and_undefined() {
    let f = field("string | null");
    assert_eq!(f.schema.kind, string());
    assert!(f.schema.nullable && !f.optional);
    // `| undefined` is an optional member, as `?:` is.
    let f = field("string | undefined");
    assert_eq!(f.schema.kind, string());
    assert!(f.optional && !f.schema.nullable);
    let fields = members("export interface T { f?: number; g?: number | null }\n");
    assert!(member(&fields, "f").optional);
    let g = member(&fields, "g");
    assert!(g.optional && g.schema.nullable);
}

#[test]
fn unions_of_objects() {
    let f = field("{ kind: \"a\"; a: string } | { kind: \"b\"; b: number }");
    let members = union(&f.schema);
    assert_eq!(names(object_fields(&members[0])), ["kind", "a"]);
    assert_eq!(names(object_fields(&members[1])), ["kind", "b"]);
}

// ---- arrays and objects ---------------------------------------------------------

#[test]
fn arrays_in_every_spelling() {
    for ty in [
        "string[]",
        "Array<string>",
        "readonly string[]",
        "ReadonlyArray<string>",
    ] {
        assert_eq!(
            field(ty).schema.kind,
            SchemaKind::array(Schema::new(string())),
            "{ty}"
        );
    }
    let f = field("{ id: number }[]");
    let SchemaKind::Array { items, .. } = &f.schema.kind else {
        panic!()
    };
    assert_eq!(names(object_fields(items)), ["id"]);
}

#[test]
fn nested_objects() {
    let f = field("{ inner: { deep: string; opt?: boolean } }");
    let inner = &member(object_fields(&f.schema), "inner").schema;
    let deep = object_fields(inner);
    assert_eq!(names(deep), ["deep", "opt"]);
    assert!(member(deep, "opt").optional);
}

#[test]
fn index_signatures_and_records_are_maps() {
    for ty in ["{ [key: string]: number }", "Record<string, number>"] {
        let f = field(ty);
        let SchemaKind::Map { key, value } = &f.schema.kind else {
            panic!("{ty}: {:#?}", f.schema)
        };
        assert_eq!(key.kind, string(), "{ty}");
        assert_eq!(value.kind, number(), "{ty}");
    }
    // A record of literal keys is an object of them.
    let f = field("Record<\"a\" | \"b\", boolean>");
    assert_eq!(names(object_fields(&f.schema)), ["a", "b"]);
}

#[test]
fn named_fields_beside_an_index_signature_take_the_rest() {
    let f = field("{ id: string; [extra: string]: string }");
    let SchemaKind::Struct { fields, additional } = &f.schema.kind else {
        panic!("{:#?}", f.schema)
    };
    assert_eq!(names(fields), ["id"]);
    assert_eq!(additional.as_ref().unwrap().kind, string());
}

// ---- named types, enums and declarations ------------------------------------

#[test]
fn named_types_are_referred_to() {
    let fields = members(
        "export interface User { id: number }\nexport type Id = string;\nexport interface T { user: User; id: Id }\n",
    );
    assert!(
        matches!(&member(&fields, "user").schema.kind, SchemaKind::Ref { ty, .. } if ty.name == "User")
    );
    assert!(
        matches!(&member(&fields, "id").schema.kind, SchemaKind::Ref { ty, .. } if ty.name == "Id")
    );
}

#[test]
fn enums_are_their_values() {
    let fields = members(
        "export enum Color { Red = \"red\", Green = \"green\" }\nexport enum Level { Low, High = 10, Higher }\nexport const enum Flag { On = \"on\" }\nexport interface T { color: Color; level: Level; flag: Flag; red: Color.Red }\n",
    );
    assert_eq!(
        union(&member(&fields, "color").schema),
        [str_lit("red"), str_lit("green")]
    );
    assert_eq!(
        union(&member(&fields, "level").schema),
        [num_lit("0"), num_lit("10"), num_lit("11")]
    );
    assert_eq!(member(&fields, "flag").schema, str_lit("on"));
    assert_eq!(member(&fields, "red").schema, str_lit("red"));
}

#[test]
fn interfaces_extend_their_bases() {
    let fields = members(
        "export interface Base { id: string; created: Date }\nexport interface Named { name: string }\nexport interface T extends Base, Named { role: \"admin\" }\n",
    );
    let mut got = names(&fields);
    got.sort();
    assert_eq!(got, ["created", "id", "name", "role"]);
}

#[test]
fn a_generic_base_is_instantiated() {
    let fields = members(
        "export interface Box<V> { value: V }\nexport interface T extends Box<number> { label: string }\n",
    );
    assert_eq!(member(&fields, "value").schema.kind, number());
}

#[test]
fn intersections_merge_objects() {
    let fields = members(
        "export interface A { a: string }\nexport type T = A & { b: number } & { c?: boolean };\n",
    );
    let mut got = names(&fields);
    got.sort();
    assert_eq!(got, ["a", "b", "c"]);
    assert!(member(&fields, "c").optional);
}

// ---- type operators --------------------------------------------------------------

const USER: &str =
    "export interface User { id: number; name: string; email?: string; tags: string[] }\n";

#[test]
fn utility_types() {
    let partial = members(&format!("{USER}export type T = Partial<User>;\n"));
    assert!(partial.iter().all(|f| f.optional), "{partial:#?}");

    let required = members(&format!("{USER}export type T = Required<User>;\n"));
    assert!(required.iter().all(|f| !f.optional), "{required:#?}");

    // Readonly changes nothing JSON carries: it is User.
    let readonly = members(&format!(
        "{USER}export interface T {{ r: Readonly<User> }}\n"
    ));
    assert!(
        matches!(&member(&readonly, "r").schema.kind, SchemaKind::Ref { ty, .. } if ty.name == "User")
    );

    let picked = members(&format!(
        "{USER}export type T = Pick<User, \"id\" | \"name\">;\n"
    ));
    assert_eq!(names(&picked), ["id", "name"]);

    let mut omitted = members(&format!("{USER}export type T = Omit<User, \"email\">;\n"));
    omitted.sort_by(|a, b| a.name.cmp(&b.name));
    assert_eq!(names(&omitted), ["id", "name", "tags"]);
}

#[test]
fn key_and_index_operators() {
    let fields = members(&format!(
        "{USER}export interface T {{ key: keyof User; email: User[\"email\"]; tag: User[\"tags\"][number] }}\n"
    ));
    let mut keys: Vec<Schema> = union(&member(&fields, "key").schema).to_vec();
    keys.sort_by_key(|s| format!("{s:?}"));
    assert_eq!(
        keys,
        [
            str_lit("email"),
            str_lit("id"),
            str_lit("name"),
            str_lit("tags")
        ]
    );
    // An optional property's type includes undefined.
    let email = member(&fields, "email");
    assert_eq!(email.schema.kind, string());
    assert_eq!(member(&fields, "tag").schema.kind, string());
}

#[test]
fn mapped_types() {
    let fields = members(&format!(
        "{USER}export type Flags = {{ [K in \"read\" | \"write\"]: boolean }};\nexport type Stringly = {{ [K in keyof User]?: string }};\nexport interface T {{ flags: Flags; stringly: Stringly }}\n"
    ));
    let a = analysis(
        &format!(
            "{USER}export type Flags = {{ [K in \"read\" | \"write\"]: boolean }};\nexport type Stringly = {{ [K in keyof User]?: string }};\nexport interface T {{ flags: Flags; stringly: Stringly }}\n"
        ),
        &[],
    );
    let flags = declared(&a.api, "Flags");
    assert_eq!(names(object_fields(&flags.schema)), ["read", "write"]);
    let stringly = declared(&a.api, "Stringly");
    let s = object_fields(&stringly.schema);
    assert_eq!(s.len(), 4);
    assert!(s.iter().all(|f| f.optional && f.schema.kind == string()));
    assert_eq!(fields.len(), 2);
}

#[test]
fn conditional_types_are_decided_by_their_arguments() {
    let fields = members(
        "export type Wrap<V> = V extends string ? { text: V } : { value: V };\nexport type Mixed = \"a\" | 1;\nexport interface T { s: Wrap<string>; n: Wrap<number>; d: Wrap<\"x\" | 2>; m: Wrap<Mixed> }\n",
    );
    // Each use is written out as its argument decides.
    let s = object_fields(&member(&fields, "s").schema).to_vec();
    assert_eq!(names(&s), ["text"]);
    assert_eq!(s[0].schema.kind, string());
    let n = object_fields(&member(&fields, "n").schema).to_vec();
    assert_eq!(names(&n), ["value"]);
    assert_eq!(n[0].schema.kind, number());
    // A union argument distributes, also through an alias.
    for name in ["d", "m"] {
        let d = member(&fields, name);
        let arms = union(&d.schema);
        assert_eq!(arms.len(), 2, "{name}: {arms:#?}");
        assert_eq!(names(object_fields(&arms[0])), ["text"], "{name}");
        assert_eq!(names(object_fields(&arms[1])), ["value"], "{name}");
    }
}

#[test]
fn conditional_types_over_objects_arrays_and_null() {
    let fields = members(
        "export type IsList<V> = V extends unknown[] ? \"list\" : \"one\";\nexport type HasId<V> = V extends { id: string } ? true : false;\nexport type NotNull<V> = V extends null | undefined ? never : V;\nexport interface T { a: IsList<string[]>; b: IsList<number>; c: HasId<{ id: string; x: number }>; d: HasId<{ x: number }>; e: NotNull<string | null> }\n",
    );
    assert_eq!(member(&fields, "a").schema, str_lit("list"));
    assert_eq!(member(&fields, "b").schema, str_lit("one"));
    assert_eq!(
        member(&fields, "c").schema.kind,
        SchemaKind::Literal(Literal::Bool(true))
    );
    assert_eq!(
        member(&fields, "d").schema.kind,
        SchemaKind::Literal(Literal::Bool(false))
    );
    let e = member(&fields, "e");
    assert_eq!(e.schema.kind, string());
}

#[test]
fn conditional_types_infer() {
    let fields = members(
        "export type Elem<V> = V extends (infer E)[] ? E : never;\nexport type Data<V> = V extends { data: infer D } ? D : never;\nexport interface T { a: Elem<string[]>; b: Data<{ data: { id: number } }> }\n",
    );
    assert_eq!(member(&fields, "a").schema.kind, string());
    assert_eq!(names(object_fields(&member(&fields, "b").schema)), ["id"]);
}

#[test]
fn typeof_a_value() {
    let fields = members(
        "const defaults = { retries: 3, name: \"x\", tags: [\"a\", \"b\"], on: true };\nconst mode = \"fast\";\nlet loose = \"fast\";\nconst frozen = { level: 2, kinds: [\"a\", \"b\"] } as const;\nconst typed: { n: number } = { n: 1 };\nconst alias = defaults;\nexport interface T { d: typeof defaults; mode: typeof mode; loose: typeof loose; frozen: typeof frozen; typed: typeof typed; alias: typeof alias }\n",
    );
    // An object literal's members widen.
    let d = object_fields(&member(&fields, "d").schema).to_vec();
    assert_eq!(names(&d), ["retries", "name", "tags", "on"]);
    assert_eq!(d[0].schema.kind, number());
    assert_eq!(d[1].schema.kind, string());
    assert_eq!(d[2].schema.kind, SchemaKind::array(Schema::new(string())));
    assert_eq!(d[3].schema.kind, SchemaKind::Bool);
    // A const's own literal keeps its type; a let's widens.
    assert_eq!(member(&fields, "mode").schema, str_lit("fast"));
    assert_eq!(member(&fields, "loose").schema.kind, string());
    // `as const` keeps every literal.
    let frozen = object_fields(&member(&fields, "frozen").schema).to_vec();
    assert_eq!(frozen[0].schema, num_lit("2"));
    // The annotation wins over the initializer; a binding of another is its type.
    assert_eq!(
        names(object_fields(&member(&fields, "typed").schema)),
        ["n"]
    );
    assert_eq!(
        names(object_fields(&member(&fields, "alias").schema)),
        ["retries", "name", "tags", "on"]
    );
}

#[test]
fn typeof_what_would_take_inference_is_refused() {
    let errs = errors(
        "function make() { return { a: 1 }; }\nconst made = make();\nexport interface T { f: typeof made }\n",
    );
    assert!(
        errs.iter()
            .any(|e| e.contains("neither written down nor a literal")),
        "{errs:#?}"
    );
}

// ---- across modules ----------------------------------------------------------------

#[test]
fn types_resolve_across_modules() {
    let models = (
        "users/models.ts",
        "export interface User { id: number }\nexport type Role = \"admin\" | \"member\";\n",
    );
    let barrel = ("users/barrel.ts", "export * from \"./models\";\n");
    for import in [
        "import { User, Role } from \"./models\";\nexport interface T { user: User; role: Role }\n",
        "import type { User, Role } from \"./models\";\nexport interface T { user: User; role: Role }\n",
        "import { User, Role } from \"./barrel\";\nexport interface T { user: User; role: Role }\n",
        "import * as m from \"./models\";\nexport interface T { user: m.User; role: m.Role }\n",
        "import { User as Person, Role } from \"./models\";\nexport interface T { user: Person; role: Role }\n",
    ] {
        let fields = members_with(import, &[models, barrel]);
        assert!(
            matches!(&member(&fields, "user").schema.kind, SchemaKind::Ref { ty, .. } if ty.name == "User"),
            "{import}: {fields:#?}"
        );
        assert!(
            matches!(&member(&fields, "role").schema.kind, SchemaKind::Ref { ty, .. } if ty.name == "Role"),
            "{import}"
        );
    }
}

#[test]
fn tuples_are_arrays_of_their_elements() {
    let f = field("[string, number]");
    let SchemaKind::Array { items, len } = &f.schema.kind else {
        panic!("{:#?}", f.schema)
    };
    assert_eq!(*len, Some(2));
    assert_eq!(union(items), [Schema::new(string()), Schema::new(number())]);
    // An optional or rest element leaves the length open.
    let f = field("[string, number?]");
    assert!(matches!(f.schema.kind, SchemaKind::Array { len: None, .. }));
    let f = field("[string, ...boolean[]]");
    let SchemaKind::Array { items, len: None } = &f.schema.kind else {
        panic!("{:#?}", f.schema)
    };
    assert_eq!(
        union(items),
        [Schema::new(string()), Schema::new(SchemaKind::Bool)]
    );
}

// ---- what JSON cannot hold -----------------------------------------------------------

#[test]
fn what_json_cannot_hold_is_refused() {
    for (ty, wanted) in [
        ("() => void", "a function cannot be encoded as JSON"),
        ("symbol", "cannot be encoded as JSON"),
        ("never", "cannot be encoded as JSON"),
    ] {
        let errs = errors(&format!("export interface T {{ f: {ty} }}\n"));
        assert!(
            errs.iter().any(|e| e.contains(wanted)),
            "{ty}: wanted {wanted:?}, got {errs:#?}"
        );
    }
}

// ---- generic types their arguments decide ------------------------------------------------

const PERSON: &str = "export interface User { id: string; name?: string; age: number }\n";

#[test]
fn utility_types_over_a_type_parameter() {
    let fields = members(&format!(
        "{PERSON}export type WithoutId<V> = Omit<V, \"id\">;\nexport type Draft<V> = Partial<V> & {{ id: string }};\nexport type Only<V, K extends keyof V> = Pick<V, K>;\nexport interface T {{ a: WithoutId<User>; b: Draft<User>; c: Only<User, \"id\">; d: WithoutId<User>[] }}\n"
    ));
    let a = member(&fields, "a");
    assert_eq!(names(object_fields(&a.schema)), ["name", "age"]);
    // A member stays as optional as it was.
    assert!(object_fields(&a.schema)[0].optional);
    let b = member(&fields, "b");
    assert_eq!(names(object_fields(&b.schema)), ["id", "name", "age"]);
    assert!(!object_fields(&b.schema)[0].optional);
    assert!(object_fields(&b.schema)[2].optional);
    assert_eq!(names(object_fields(&member(&fields, "c").schema)), ["id"]);
    let SchemaKind::Array { items, .. } = &member(&fields, "d").schema.kind else {
        panic!("not an array")
    };
    assert_eq!(names(object_fields(items)), ["name", "age"]);
}

#[test]
fn mapped_types_over_a_type_parameter() {
    let fields = members(&format!(
        "{PERSON}export type Nullable<V> = {{ [K in keyof V]: V[K] | null }};\nexport type ObjectValues<V> = V[keyof V];\nconst Role = {{ Admin: \"admin\", Member: \"member\" }} as const;\nexport type DeepPartial<V> = {{ [K in keyof V]?: DeepPartial<V[K]> }};\nexport interface Team {{ lead: User; tags: string[] }}\nexport interface T {{ a: Nullable<User>; role: ObjectValues<typeof Role>; deep: DeepPartial<Team> }}\n"
    ));
    let a = object_fields(&member(&fields, "a").schema).to_vec();
    assert_eq!(names(&a), ["id", "name", "age"]);
    assert!(a[0].schema.nullable && a[0].schema.kind == string());
    assert!(a[1].optional && a[1].schema.nullable);
    assert_eq!(
        union(&member(&fields, "role").schema),
        [str_lit("admin"), str_lit("member")]
    );
    // A recursive mapped type ends where a member has no members of its own.
    let deep = object_fields(&member(&fields, "deep").schema).to_vec();
    assert_eq!(names(&deep), ["lead", "tags"]);
    assert!(deep.iter().all(|f| f.optional));
    let lead = object_fields(&deep[0].schema).to_vec();
    assert_eq!(names(&lead), ["id", "name", "age"]);
    assert_eq!(lead[0].schema.kind, string());
    assert_eq!(
        deep[1].schema.kind,
        SchemaKind::array(Schema::new(string()))
    );
}

#[test]
fn a_generic_type_its_arguments_decide_is_written_out_per_use() {
    // `Page<V>` passes its parameter to `WithoutId`, which waits for it:
    // neither has one schema, so neither is declared.
    let a = analysis(
        &format!(
            "{PERSON}export type WithoutId<V> = Omit<V, \"id\">;\nexport interface Page<V> {{ items: WithoutId<V>[]; total: number }}\nexport interface Held<V> {{ value: V }}\nexport interface T {{ page: Page<User>; held: Held<User> }}\n"
        ),
        &[],
    );
    assert!(a.diagnostics.is_empty(), "{:#?}", a.diagnostics);
    let declared_names: Vec<&str> = a.api.types.iter().map(|t| t.ty.name.as_str()).collect();
    assert!(!declared_names.contains(&"Page"), "{declared_names:?}");
    assert!(!declared_names.contains(&"WithoutId"), "{declared_names:?}");
    // What only holds its parameter is declared once, with it.
    assert_eq!(declared(&a.api, "Held").type_params, ["V"]);
    let t = object_fields(&declared(&a.api, "T").schema).to_vec();
    let page = object_fields(&member(&t, "page").schema).to_vec();
    assert_eq!(names(&page), ["items", "total"]);
    let SchemaKind::Array { items, .. } = &page[0].schema.kind else {
        panic!("not an array")
    };
    assert_eq!(names(object_fields(items)), ["name", "age"]);
}

#[test]
fn a_generic_type_its_arguments_decide_must_end() {
    let errs = errors(
        "export type Loop<V> = { next: Loop<Partial<V>> };\nexport interface T { f: Loop<{ a: 1 }> }\n",
    );
    assert!(errs.iter().any(|e| e.contains("holds itself")), "{errs:#?}");
}

#[test]
fn enum_objects_and_member_paths() {
    let fields = members(
        "export enum Color { Red = \"red\", Green = \"green\" }\nconst limits = { upload: { max: 10 as number } };\nexport interface T { key: keyof typeof Color; value: (typeof Color)[keyof typeof Color]; max: typeof limits.upload.max }\n",
    );
    assert_eq!(
        union(&member(&fields, "key").schema),
        [str_lit("Red"), str_lit("Green")]
    );
    assert_eq!(
        union(&member(&fields, "value").schema),
        [str_lit("red"), str_lit("green")]
    );
    assert_eq!(member(&fields, "max").schema.kind, number());
}

#[test]
fn an_optional_member_read_by_index_stays_optional() {
    let fields = members(&format!(
        "{PERSON}export interface T {{ name: User[\"name\"]; age: User[\"age\"] }}\n"
    ));
    assert!(member(&fields, "name").optional);
    assert!(!member(&fields, "age").optional);
}

// ---- names ----------------------------------------------------------------------------------

#[test]
fn namespaces_and_default_exports_resolve() {
    let shop = (
        "users/shop.ts",
        "export namespace Shop { export interface Order { id: string; lines: Line[] } export interface Line { sku: string } }\nexport * as models from \"./models\";\nexport default interface Receipt { total: number }\n",
    );
    let models = (
        "users/models.ts",
        "export interface Product { sku: string }\n",
    );
    let fields = members_with(
        "import Receipt, { Shop, models } from \"./shop\";\nexport interface T { order: Shop.Order; product: models.Product; receipt: Receipt }\n",
        &[shop, models],
    );
    for (name, ty) in [
        ("order", "Shop.Order"),
        ("product", "Product"),
        ("receipt", "Receipt"),
    ] {
        assert!(
            matches!(&member(&fields, name).schema.kind, SchemaKind::Ref { ty: t, .. } if t.name == ty),
            "{name}: {:#?}",
            member(&fields, name).schema
        );
    }
}

#[test]
fn a_name_nothing_declares_is_reported() {
    for ty in ["Usr", "Map<string, number>", "Uint8Array", "missing.Thing"] {
        let errs = errors(&format!("export interface T {{ f: {ty} }}\n"));
        assert!(
            errs.iter().any(|e| e.contains("unknown type")),
            "{ty}: {errs:#?}"
        );
    }
    // A type of an installed package is not seen, and is any value.
    let fields = members(
        "import type { Thing } from \"some-package\";\nimport * as pkg from \"other-package\";\nexport interface T { a: Thing; b: pkg.Other }\n",
    );
    assert_eq!(member(&fields, "a").schema.kind, SchemaKind::Any);
    assert_eq!(member(&fields, "b").schema.kind, SchemaKind::Any);
}

// ---- types that refer to themselves through an operator ------------------------------

#[test]
fn types_refer_to_one_another_through_operators() {
    let fields = members(
        "export interface Post { title: string; author: Pick<Author, \"id\"> }\nexport interface Author { id: string; posts: Omit<Post, \"author\">[] }\nexport interface T { author: Author; post: Post }\n",
    );
    assert_eq!(names(&fields), ["author", "post"]);

    // A name gives a schema something to refer to where the type repeats.
    let a = analysis(
        "export type Child = Partial<T>;\nexport interface T { name: string; children: Child[] }\n",
        &[],
    );
    assert!(a.diagnostics.is_empty(), "{:#?}", a.diagnostics);
    let child = object_fields(&declared(&a.api, "Child").schema).to_vec();
    assert_eq!(names(&child), ["name", "children"]);
    assert!(child.iter().all(|f| f.optional));

    // Without one it would be written out without end.
    let errs = errors("export interface T { name: string; children: Partial<T>[] }\n");
    assert!(errs.iter().any(|e| e.contains("holds itself")), "{errs:#?}");
}
