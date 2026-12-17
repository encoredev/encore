use encore_apimodel::*;
use encore_tstypes::testing::{TestDatabase, workspace};

use crate::{ServiceKey, analyze};

/// A stand-in `@encore.dev/framework`: the markers in a module of their own, as
/// the real package may declare them, re-exported from its entry.
const API_PACKAGE: [(&str, &str); 2] = [
    (
        "node_modules/@encore.dev/framework/mod.ts",
        "export * from \"./markers\";\nexport declare function api(o: any, h: any): any;\nexport declare class Service { constructor(a?: any, b?: any); }\n",
    ),
    (
        "node_modules/@encore.dev/framework/markers.ts",
        r#"
export type Header<T = string, N extends string = ""> = T & { readonly "~encore.header"?: N };
export type Query<T = string, N extends string = ""> = T & { readonly "~encore.query"?: N };
export type Cookie<T = string, N extends string = ""> = T & { readonly "~encore.cookie"?: N };
export type Min<N extends number> = { readonly "~encore.min"?: N };
export type Max<N extends number> = { readonly "~encore.max"?: N };
export type MinLen<N extends number> = { readonly "~encore.min_len"?: N };
export type MaxLen<N extends number> = { readonly "~encore.max_len"?: N };
export type StartsWith<S extends string> = { readonly "~encore.starts_with"?: S };
export type IsEmail = { readonly "~encore.is_email"?: true };
export type IsURL = { readonly "~encore.is_url"?: true };
export type HttpStatus = number & { readonly "~encore.http_status"?: true };
export interface CookieWithOptions<T = string> { value: T; httpOnly?: boolean; maxAge?: number }
"#,
    ),
];

/// Analyzes the service `users`, rooted at `/app/users`, over `files`.
pub(crate) fn run(files: &[(&str, &str)]) -> Analysis {
    let db = TestDatabase::new();
    let mut all: Vec<(&str, &str)> = API_PACKAGE.to_vec();
    all.extend_from_slice(files);
    let ws = workspace(&db, &all);
    let key = ServiceKey::new(&db, "users".to_string(), "/app/users".to_string());
    analyze(&db, ws, key).clone()
}

fn ok(files: &[(&str, &str)]) -> ServiceApi {
    let a = run(files);
    assert!(a.diagnostics.is_empty(), "{:#?}", a.diagnostics);
    a.api
}

fn errors(files: &[(&str, &str)]) -> Vec<String> {
    run(files)
        .diagnostics
        .into_iter()
        .map(|d| d.message)
        .collect()
}

const GET: &str = r#"
import { api, Header, Query, MinLen, IsEmail } from "@encore.dev/framework";

interface GetParams {
  id: number;
  locale?: Header<"Accept-Language">;
  fields?: Query<string[]>;
  limit?: number;
}

/** A user. */
export interface User {
  id: number;
  name: string & MinLen<1>;
  email?: string & IsEmail;
  created: Date;
  greeting: Header<"X-Greeting">;
}

/** Get returns a user. */
export const get = api(
  { expose: true, method: "GET", path: "/users/:id", tags: { access: "read" } },
  async (p: GetParams): Promise<User> => { throw new Error(); },
);
"#;

#[test]
fn describes_a_typed_endpoint() {
    let api = ok(&[("users/get.ts", GET)]);
    let ep = &api.endpoints[0];
    assert_eq!(ep.name, "get");
    assert_eq!(ep.handler.qualified(), "get.ts#get");
    assert_eq!(ep.doc.as_deref(), Some("Get returns a user."));
    assert_eq!(ep.expose, Expose::Default);
    assert_eq!(
        ep.tags,
        std::collections::BTreeMap::from([("access".into(), "read".into())])
    );
    assert_eq!(ep.path.template(), "/users/{id}");
    assert_eq!(ep.methods, ["GET"]);

    let [req] = ep.request.as_slice() else {
        panic!("{:#?}", ep.request)
    };
    assert_eq!(req.path[0].name, "id");
    assert_eq!(req.header[0].name, "Accept-Language");
    assert_eq!(req.header[0].field, "locale");
    // Untagged GET fields are query parameters, named as written.
    let query: Vec<&str> = req.query.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(query, ["fields", "limit"]);
    assert!(matches!(req.query[0].schema.kind, SchemaKind::Array { .. }));

    let resp = ep.response.as_ref().unwrap();
    assert_eq!(resp.header[0].name, "X-Greeting");
    let Some(Schema {
        kind: SchemaKind::Struct {
            fields: members, ..
        },
        ..
    }) = &resp.body
    else {
        panic!("the body leaves out the header: {:#?}", resp.body)
    };
    let names: Vec<&str> = members.iter().map(|m| m.name.as_str()).collect();
    assert_eq!(names, ["id", "name", "email", "created"]);
    assert_eq!(members[1].schema.rules, [Rule::MinLen(1)]);
    assert_eq!(members[2].schema.rules, [Rule::IsEmail]);
    assert!(members[2].optional);
    assert_eq!(
        members[3].schema.kind,
        SchemaKind::String(StringFormat::DateTime)
    );

    let Program::TypeScript(program) = &api.program else {
        panic!()
    };
    assert_eq!(program.modules, ["/app/users/get.ts"]);
    assert_eq!(program.definition, None);
}

#[test]
fn a_named_body_refers_to_its_type_and_defaults_follow_go() {
    let api = ok(&[(
        "users/create.ts",
        r#"
import { api } from "@encore.dev/framework";

interface CreateParams { name: string; role: "admin" | "member" }

export const create = api({}, async (p: CreateParams): Promise<void> => {});
export const ping = api({}, async () => {});
"#,
    )]);
    let create = &api.endpoints[0];
    assert_eq!(create.methods, ["POST"]);
    assert_eq!(create.path.template(), "/users.create");
    let body = create.request[0].body.as_ref().unwrap();
    assert!(matches!(&body.kind, SchemaKind::Ref { ty, .. } if ty.name == "CreateParams"));
    assert!(create.response.as_ref().unwrap().body.is_none());
    let decl = &api.types[0];
    let SchemaKind::Struct { fields, .. } = &decl.schema.kind else {
        panic!()
    };
    assert!(matches!(&fields[1].schema.kind, SchemaKind::Union(m) if m.len() == 2));

    assert_eq!(api.endpoints[1].methods, ["GET", "POST"]);
}

#[test]
fn get_and_post_get_one_encoding_each() {
    let api = ok(&[(
        "users/search.ts",
        "import { api } from \"@encore.dev/framework\";\ninterface Q { q: string }\nexport const search = api({ method: [\"GET\", \"POST\"] }, async (p: Q) => {});\n",
    )]);
    let enc = &api.endpoints[0].request;
    assert_eq!(enc.len(), 2);
    assert_eq!(enc[0].methods, ["GET"]);
    assert_eq!(enc[0].query[0].name, "q");
    assert_eq!(enc[1].methods, ["POST"]);
    assert!(enc[1].query.is_empty() && enc[1].body.is_some());
}

#[test]
fn the_definition_and_raw_endpoints() {
    let api = ok(&[
        (
            "users/index.ts",
            "import { Service } from \"@encore.dev/framework\";\nexport default new Service({ middlewares: [] });\n",
        ),
        (
            "users/hook.ts",
            "import { api } from \"@encore.dev/framework\";\nexport const hook = api.raw({ path: \"/hook\" }, async (req, resp) => {});\n",
        ),
    ]);
    let Program::TypeScript(program) = &api.program else {
        panic!()
    };
    assert_eq!(program.definition.as_deref(), Some("/app/users/index.ts"));
    let hook = &api.endpoints[0];
    assert!(hook.raw && hook.request.is_empty() && hook.response.is_none());
    assert_eq!(hook.methods.len(), crate::ALL_METHODS.len());
}

#[test]
fn reports_what_is_wrong() {
    let cases: &[(&str, &str)] = &[
        ("const x = api({}, async () => {});", "must be exported"),
        (
            "export const x = api({ auth: true }, async () => {});",
            "legacy framework",
        ),
        (
            "export const x = api({ path: \"/x/:id\" }, async () => {});",
            "needs a request type",
        ),
        (
            "interface P { name: string }\nexport const x = api({ path: \"/x/:id\" }, async (p: P) => {});",
            "has no request field",
        ),
        ("export const x = api({}, async (p) => {});", "needs a type"),
        (
            "interface P { m: Header<{ a: string }, \"X-M\"> }\nexport const x = api({}, async (p: P) => {});",
            "must be a string, number, boolean or Date",
        ),
        (
            "export const x = api.stream({}, async () => {});",
            "`api.stream` is not supported",
        ),
        (
            "export const x = api({ method: \"FETCH\" }, async () => {});",
            "unknown HTTP method",
        ),
    ];
    for (body, want) in cases {
        let src = format!("import {{ api, Header }} from \"@encore.dev/framework\";\n{body}\n");
        let errs = errors(&[("users/x.ts", &src)]);
        assert!(
            errs.iter().any(|e| e.contains(want)),
            "{body}\n wanted {want:?}, got {errs:#?}"
        );
    }
}

#[test]
fn a_definition_naming_another_service_is_reported() {
    let errs = errors(&[(
        "users/index.ts",
        "import { Service } from \"@encore.dev/framework\";\nexport default new Service(\"orders\");\n",
    )]);
    assert!(errs[0].contains("name it \"users\""), "{errs:#?}");
}

#[test]
fn duplicate_names_across_modules_are_reported() {
    let src = "import { api } from \"@encore.dev/framework\";\nexport const get = api({ path: \"/a\" }, async () => {});\n";
    let src2 = "import { api } from \"@encore.dev/framework\";\nexport const get = api({ path: \"/b\" }, async () => {});\n";
    let a = run(&[("users/a.ts", src), ("users/b.ts", src2)]);
    assert_eq!(a.api.endpoints.len(), 1);
    assert!(
        a.diagnostics[0]
            .message
            .contains("already has an endpoint named")
    );
}

#[test]
fn the_entry_imports_everything_and_describes_each_endpoint() {
    let api = ok(&[
        (
            "users/index.ts",
            "import { Service } from \"@encore.dev/framework\";\nexport default new Service();\n",
        ),
        ("users/get.ts", GET),
    ]);
    let entry = crate::codegen::entry(
        "users",
        "/app/users",
        &api,
        "/app/node_modules/.encore/users",
        &["get"].into(),
        &std::collections::BTreeMap::from([("tier".into(), "core".into())]),
    )
    .unwrap();
    assert!(entry.contains("import { serve } from \"@encore.dev/framework/internal\";\n"));
    assert!(entry.contains("import * as definition from \"../../../users/index.ts\";\n"));
    assert!(entry.contains("import * as m0 from \"../../../users/get.ts\";\n"));
    assert!(entry.contains("  definition: definition.default,\n"));
    assert!(entry.contains("    { value: m0[\"get\"], \""), "{entry}");
    assert!(entry.contains("\"expose\":true"), "{entry}");
    assert!(entry.contains("\"name\":\"get\""), "{entry}");
    assert!(
        entry.contains("\"tags\":{\"access\":\"read\",\"tier\":\"core\"}"),
        "{entry}"
    );

    let descriptor = crate::codegen::descriptor(
        &api.endpoints[0],
        true,
        &Default::default(),
        &crate::codegen::Schemas::new(&api.types),
    );
    let req = &descriptor["request"][0];
    assert_eq!(req["params"][0]["location"], "path");
    assert_eq!(req["params"][0]["schema"]["type"], "number");
    assert_eq!(req["params"][1]["name"], "Accept-Language");
    assert_eq!(req["schema"]["properties"]["fields"]["type"], "array");
    assert_eq!(req["schema"]["required"], serde_json::json!(["id"]));
    assert_eq!(descriptor["response"]["headers"][0]["name"], "X-Greeting");
    assert_eq!(descriptor["path"], "/users/{id}");
}

// ---- generic and recursive types ----------------------------------------------

/// The declaration of the type named `name`.
fn decl<'a>(api: &'a ServiceApi, name: &str) -> &'a TypeDecl {
    api.types
        .iter()
        .find(|t| t.ty.name == name)
        .unwrap_or_else(|| panic!("no declaration of {name}: {:#?}", api.types))
}

/// The members of a struct schema.
fn members_of(s: &Schema) -> &[StructField] {
    match &s.kind {
        SchemaKind::Struct { fields, .. } => fields,
        other => panic!("not a struct: {other:#?}"),
    }
}

fn member<'a>(fields: &'a [StructField], name: &str) -> &'a StructField {
    fields
        .iter()
        .find(|f| f.name == name)
        .unwrap_or_else(|| panic!("no member {name}: {fields:#?}"))
}

fn is_ref(s: &Schema, name: &str) -> bool {
    matches!(&s.kind, SchemaKind::Ref { ty, .. } if ty.name == name)
}

const GENERICS: &str = r#"
import { api } from "@encore.dev/framework";

export interface User { id: number }

/** A page of items, and the next one. */
export interface Page<T> {
  items: T[];
  next?: Page<T>;
}

export type Pair<A, B = string> = { first: A; second: B };

export interface Tree {
  value: number;
  children: Tree[];
  parent: Tree | null;
}

export interface Ping { pong?: Pong }
export interface Pong { ping?: Ping }

export interface Lists {
  users: Page<User>;
  nested: Page<Page<number>>;
  pair: Pair<boolean>;
  tree: Tree;
  ping: Ping;
  byName: Record<string, Tree>;
}

export const lists = api({}, async (p: Lists): Promise<Lists> => p);
"#;

#[test]
fn generic_types_are_declared_once_with_their_parameters() {
    let api = ok(&[("users/lists.ts", GENERICS)]);
    let page = decl(&api, "Page");
    assert_eq!(page.type_params, ["T"]);
    let fields = members_of(&page.schema);
    // items: T[] is an array of the parameter, next: Page<T> refers back
    // with the parameter as its argument.
    assert_eq!(
        member(fields, "items").schema.kind,
        SchemaKind::array(Schema::new(SchemaKind::TypeParam(0)))
    );
    let SchemaKind::Ref { ty, args } = &member(fields, "next").schema.kind else {
        panic!("{fields:#?}")
    };
    assert_eq!(ty.name, "Page");
    assert_eq!(args[0].kind, SchemaKind::TypeParam(0));

    // Each use passes its arguments.
    let lists = members_of(&decl(&api, "Lists").schema);
    let SchemaKind::Ref { args, .. } = &member(lists, "users").schema.kind else {
        panic!()
    };
    assert!(is_ref(&args[0], "User"));
    let SchemaKind::Ref { args, .. } = &member(lists, "nested").schema.kind else {
        panic!()
    };
    let SchemaKind::Ref { ty, args: inner } = &args[0].kind else {
        panic!("{args:#?}")
    };
    assert_eq!(ty.name, "Page");
    assert!(matches!(inner[0].kind, SchemaKind::Float { .. }));
}

#[test]
fn a_generic_alias_takes_its_defaults() {
    let api = ok(&[("users/lists.ts", GENERICS)]);
    let pair = decl(&api, "Pair");
    assert_eq!(pair.type_params, ["A", "B"]);
    let lists = members_of(&decl(&api, "Lists").schema);
    let SchemaKind::Ref { args, .. } = &member(lists, "pair").schema.kind else {
        panic!("{lists:#?}")
    };
    // Pair<boolean> is Pair<boolean, string>.
    assert_eq!(args.len(), 2, "{args:#?}");
    assert_eq!(args[0].kind, SchemaKind::Bool);
    assert_eq!(args[1].kind, SchemaKind::String(StringFormat::Plain));
}

#[test]
fn recursive_types_refer_to_themselves() {
    let api = ok(&[("users/lists.ts", GENERICS)]);
    let tree = members_of(&decl(&api, "Tree").schema);
    let SchemaKind::Array { items, .. } = &member(tree, "children").schema.kind else {
        panic!()
    };
    assert!(is_ref(items, "Tree"));
    let parent = &member(tree, "parent").schema;
    assert!(is_ref(parent, "Tree") && parent.nullable, "{parent:#?}");
    // Mutually recursive, each declared once.
    assert!(is_ref(
        &member(members_of(&decl(&api, "Ping").schema), "pong").schema,
        "Pong"
    ));
    assert!(is_ref(
        &member(members_of(&decl(&api, "Pong").schema), "ping").schema,
        "Ping"
    ));
    assert_eq!(api.types.iter().filter(|t| t.ty.name == "Tree").count(), 1);
}

#[test]
fn the_entry_describes_generic_and_recursive_types_finitely() {
    let api = ok(&[("users/lists.ts", GENERICS)]);
    let ep = &api.endpoints[0];
    let schemas = crate::codegen::Schemas::new(&api.types);
    let descriptor = crate::codegen::descriptor(ep, false, &Default::default(), &schemas);
    let text = descriptor.to_string();
    // It was written at all: recursion through Tree is a $ref into $defs,
    // and Page<T>'s recursion is cut off after a bounded depth.
    assert!(text.contains("\"$ref\""), "{text}");
    assert!(text.len() < 2_000_000, "{} bytes", text.len());
}

#[test]
fn edits_rewalk_only_one_file_and_still_follow_imported_types() {
    use encore_tstypes::testing::executed_queries;
    use salsa::Setter;

    let mut db = TestDatabase::new();
    let endpoint = r#"
import { api } from "@encore.dev/framework";
import { User } from "./model";
export const get = api({ path: "/users" }, async (): Promise<User> => { throw new Error(); });
"#;
    let model = "export interface User { name: string }";
    let ws = workspace(
        &db,
        &[("users/get.ts", endpoint), ("users/model.ts", model)],
    );
    let read = |db: &TestDatabase| {
        let key = ServiceKey::new(db, "users".to_string(), "/app/users".to_string());
        analyze(db, ws, key).clone()
    };
    let get = ws.files(&db)[0];
    let types = ws.files(&db)[1];
    let before = read(&db);
    assert!(before.diagnostics.is_empty(), "{:?}", before.diagnostics);
    assert_eq!(before.api.endpoints.len(), 1);
    db.take_events();

    get.set_text(&mut db)
        .to(endpoint.replace("Error()", "Error('missing')").into());
    assert_eq!(read(&db), before);
    let ran = executed_queries(&db, &db.take_events());
    assert_eq!(
        ran.iter().filter(|q| *q == "declarations").count(),
        1,
        "{ran:?}"
    );
    assert!(!ran.iter().any(|q| q == "analyze"), "{ran:?}");

    // The model declares no endpoints, but its fields still shape the response.
    types
        .set_text(&mut db)
        .to(model.replace("name", "email").into());
    let after = read(&db);
    assert!(after.diagnostics.is_empty(), "{:?}", after.diagnostics);
    assert_ne!(before.api.types, after.api.types);

    // A changed endpoint must report its current location, including on errors.
    let moved = format!("\n{endpoint}");
    get.set_text(&mut db).to(moved.clone().into());
    assert_eq!(read(&db).locations[0].start, before.locations[0].start + 1);
    get.set_text(&mut db)
        .to(moved.replace("export const", "const").into());
    let broken = read(&db);
    assert!(
        broken
            .diagnostics
            .iter()
            .any(|d| d.message.contains("must be exported"))
    );
    get.set_text(&mut db).to(endpoint.into());
    assert_eq!(read(&db), after);
}

#[test]
fn an_escaped_framework_import_still_declares_endpoints() {
    let source = GET.replace("@encore.dev/framework", r"@encore.dev\u002fframework");
    assert_eq!(ok(&[("users/get.ts", &source)]).endpoints[0].name, "get");
}
