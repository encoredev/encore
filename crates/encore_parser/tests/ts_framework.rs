//! The TypeScript API Framework (ADR 0010): a service's `api(...)` endpoints
//! as the parser describes them in a real parse, where `@encore.dev/framework` is
//! an installed package the workspace does not resolve — its markers arrive
//! by name.

use encore_parser::ir::ErrorCode;
use encore_parser::{AppProto, FileInput, ParsedApp, apipb, parse_app_with_usage, schemapb};

/// `users`, whose `get` its `api.expose` routes on the gateway `api`.
const SERVICE: &str = r#"{ "name": "users", "lang": "typescript", "type": "encore-api",
    "api": { "expose": [{ "gateway": "api", "path": "/users/{id}" }] } }"#;

const GET: &str = r#"
import { api, Service, Header, Query, MinLen, IsEmail } from "@encore.dev/framework";

interface GetParams {
  id: number;
  /** @sensitive */
  locale?: Header<"Accept-Language">;
  fields?: Query<string[]>;
}

/** A user. */
export interface User {
  id: number;
  name: string & MinLen<1>;
  /** @sensitive */
  email?: string & IsEmail;
}

/** Get returns a user. */
export const get = api(
  { method: "GET", path: "/users/:id" },
  async (p: GetParams): Promise<User> => { throw new Error(); },
);

interface CreateParams { name: string }

export const create = api({}, async (p: CreateParams): Promise<User> => { throw new Error(); });
"#;

const INDEX: &str = r#"
import { Service } from "@encore.dev/framework";

export default new Service("users");
"#;

fn parse(get: &str) -> ParsedApp {
    parse_app_with_usage(vec![
        FileInput::encore_service("/app/users/encore.service.json", SERVICE),
        FileInput::typescript("/app/users/index.ts", INDEX),
        FileInput::typescript("/app/users/get.ts", get),
        FileInput::encore_gateway("/app/gateway/encore.gateway.json", r#"{ "name": "api" }"#),
    ])
}

fn encore_api(proto: &AppProto) -> &apipb::EncoreApi {
    let svc = &proto.data.resources.as_ref().unwrap().services["users"];
    match svc.api_specs[0].spec.as_ref() {
        Some(apipb::api_spec::Spec::Encore(api)) => api,
        other => panic!("not an EncoreApi: {other:#?}"),
    }
}

#[test]
fn endpoints_reach_the_metadata_typed() {
    let parsed = parse(GET);
    assert!(parsed.diagnostics.is_empty(), "{:#?}", parsed.diagnostics);
    let proto = parsed.to_proto();
    let api = encore_api(&proto);
    let names: Vec<&str> = api.endpoints.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["get", "create"]);

    let get = &api.endpoints[0];
    let def = get.def.as_ref().unwrap();
    assert_eq!(def.handler, "get.ts#get");
    assert_eq!(def.doc.as_deref(), Some("Get returns a user."));
    assert!(def.defined_at.is_some(), "defined_at is set");
    let Some(apipb::endpoint::Encoding::TypedHttp(http)) = &get.encoding else {
        panic!("typed: {:#?}", get.encoding)
    };
    assert_eq!(http.request[0].methods, ["GET"]);
    // The unresolved markers are still markers.
    let header = http.request[0].header.as_ref().unwrap();
    assert_eq!(header.fields[0].name, "Accept-Language");
    assert!(header.fields[0].schema.as_ref().unwrap().sensitive);
    let query = http.request[0].query.as_ref().unwrap();
    assert_eq!(query.fields[0].name, "fields");

    // The response refers to `User`'s TypeDef, whose validation markers
    // became rules.
    let body = http.response.as_ref().unwrap().response.as_ref().unwrap();
    let Some(apipb::http_body::Body::Json(schema)) = &body.body else {
        panic!()
    };
    let Some(schemapb::schema::Schema::Ref(r)) = &schema.schema else {
        panic!("a ref: {schema:#?}")
    };
    let type_defs = &proto.repo.type_set.as_ref().unwrap().type_defs;
    let user = type_defs.iter().find(|t| t.id == r.type_id).unwrap();
    assert_eq!(user.name, "User");
    let Some(schemapb::schema::Schema::Struct(fields)) = &user.schema.as_ref().unwrap().schema
    else {
        panic!("expected a struct");
    };
    let sensitive = |name: &str| {
        fields
            .fields
            .iter()
            .find(|field| field.name == name)
            .unwrap()
            .schema
            .as_ref()
            .unwrap()
            .sensitive
    };
    assert!(sensitive("email"));
    assert!(!sensitive("id"));
    let rendered = format!("{user:?}");
    assert!(rendered.contains("MinLen"), "{rendered}");
    assert!(
        rendered.contains("Email") || rendered.contains("email"),
        "{rendered}"
    );
}

#[test]
fn alternative_rules_and_generic_utility_types_reach_the_metadata() {
    let parsed = parse(
        r#"
import { api, IsEmail, IsURL, MaxLen } from "@encore.dev/framework";

/** A user. */
export interface User {
  id: number;
  name: string & MaxLen<64>;
  contact: string & (IsEmail | IsURL);
}

type WithoutId<T> = Omit<T, "id">;

export const get = api(
  { method: "POST", path: "/users/:id" },
  async (p: { id: number; user: WithoutId<User> }): Promise<User> => { throw new Error(); },
);
"#,
    );
    assert!(parsed.diagnostics.is_empty(), "{:#?}", parsed.diagnostics);
    let proto = parsed.to_proto();
    let type_defs = &proto.repo.type_set.as_ref().unwrap().type_defs;
    // `WithoutId<User>` is written out where it is used: no TypeDef of it.
    let names: Vec<&str> = type_defs.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["User"]);

    let Some(schemapb::schema::Schema::Struct(user)) =
        &type_defs[0].schema.as_ref().unwrap().schema
    else {
        panic!("expected a struct");
    };
    let contact = user.fields.iter().find(|f| f.name == "contact").unwrap();
    let validation = contact
        .schema
        .as_ref()
        .unwrap()
        .validation
        .as_ref()
        .unwrap();
    let Some(schemapb::validation_expr::Expr::Or(or)) = &validation.expr else {
        panic!("expected alternatives: {validation:#?}")
    };
    assert_eq!(or.exprs.len(), 2);

    let api = encore_api(&proto);
    let Some(apipb::endpoint::Encoding::TypedHttp(http)) = &api.endpoints[0].encoding else {
        panic!("typed")
    };
    let body = http.request[0].request.as_ref().unwrap();
    let Some(apipb::http_body::Body::Json(schema)) = &body.body else {
        panic!()
    };
    let Some(schemapb::schema::Schema::Struct(fields)) = &schema.schema else {
        panic!("expected a struct: {schema:#?}")
    };
    let Some(schemapb::schema::Schema::Struct(without_id)) =
        &fields.fields[0].schema.as_ref().unwrap().schema
    else {
        panic!("expected a struct");
    };
    let members: Vec<&str> = without_id.fields.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(members, ["name", "contact"]);
}

#[test]
fn routes_carry_the_handler_the_runtime_binds() {
    let parsed = parse(GET);
    let api = parsed
        .metadata
        .service_apis
        .iter()
        .find(|a| a.service == "users")
        .unwrap();
    let declared = encore_parser::routes::declared_routes(api);
    let create = declared.iter().find(|r| r.path == "/users.create").unwrap();
    assert_eq!(create.methods, ["POST"]);
    assert_eq!(create.endpoint.as_ref().unwrap().handler, "get.ts#create");
}

/// A typed endpoint with a Sensitive Value in each place a field travels,
/// and a Sensitive Endpoint.
const PAYMENTS: &str = r#"
import { api, Header, Query, Cookie } from "@encore.dev/framework";

interface Card {
  /** @sensitive */
  number: string;
  brand: string;
}

interface Page<T> {
  items: T[];
  next?: string;
}

interface PayParams {
  /** @sensitive */
  account: string;
  /** @sensitive */
  key: Header<"X-Api-Key">;
  /** @sensitive */
  otp: Query<string>;
  /** @sensitive */
  session: Cookie<"session">;
  cards: Page<Card>;
  /** @sensitive */
  notes: Record<string, string>;
  amount: number;
}

interface Receipt {
  id: string;
  /** @sensitive */
  token: Header<"X-Receipt-Token">;
  card: Card | null;
}

export const pay = api(
  { method: "POST", path: "/accounts/:account/pay" },
  async (p: PayParams): Promise<Receipt> => { throw new Error(); },
);

interface FindParams {
  brand: string;
  /** @sensitive */
  pin: string;
}

export const find = api(
  { method: ["GET", "POST"], path: "/cards" },
  async (p: FindParams): Promise<Page<string>> => { throw new Error(); },
);

export const login = api(
  { sensitive: true },
  async (p: FindParams): Promise<void> => {},
);
"#;

#[test]
fn routes_redact_the_fields_marked_sensitive() {
    use encore_lib::runtimepb::endpoint::Recording;
    use encore_lib::runtimepb::redaction_rules::Rules;
    use encore_lib::runtimepb::{JsonRules, Redaction, RedactionRules, Sensitive};
    use encore_runtimecfg::scrub::{Path, fields};

    let parsed = parse(PAYMENTS);
    // The service's expose rule is for an endpoint this module leaves out.
    let problems = parsed.diagnostics.iter();
    let problems: Vec<_> = problems
        .filter(|d| d.code != ErrorCode::InvalidExposeRule)
        .collect();
    assert!(problems.is_empty(), "{problems:#?}");
    let proto = parsed.to_proto();
    let routes = encore_parser::routes::from_meta(&proto.data, proto.repo.type_set.as_ref());
    assert!(routes.unread.is_empty(), "{:?}", routes.unread);
    let recording = |path: &str| {
        let route = routes.services["users"].iter().find(|r| r.path == path);
        route.unwrap().endpoint.as_ref().unwrap().recording.clone()
    };
    let json = |paths: Vec<Path>| {
        vec![RedactionRules {
            rules: Some(Rules::Json(JsonRules { paths })),
        }]
    };

    // Each field where it travels: a body's by its path, a generic type's
    // through its argument, and a parameter's whole.
    assert_eq!(
        recording("/accounts/{account}/pay"),
        Some(Recording::Redaction(Redaction {
            request: json(vec![
                fields(&["cards", "items", "number"]),
                fields(&["notes"])
            ]),
            response: json(vec![fields(&["card", "number"])]),
            request_headers: vec!["x-api-key".into()],
            response_headers: vec!["x-receipt-token".into()],
            query: vec!["otp".into()],
            path_params: vec!["account".into()],
            cookies: vec!["session".into()],
        }))
    );
    // Both places an unmarked field is read from; the response marks
    // nothing, so it is recorded as sent.
    assert_eq!(
        recording("/cards"),
        Some(Recording::Redaction(Redaction {
            request: json(vec![fields(&["pin"])]),
            query: vec!["pin".into()],
            ..Default::default()
        }))
    );
    assert_eq!(
        recording("/users.login"),
        Some(Recording::Sensitive(Sensitive {}))
    );

    // The parse's inventory says which endpoints have Sensitive Values.
    let marked: Vec<(&str, bool)> = parsed
        .metadata
        .service_apis
        .iter()
        .flat_map(|a| &a.specs)
        .flat_map(|s| &s.endpoints)
        .map(|e| (e.name.as_str(), e.redaction.is_some()))
        .collect();
    assert_eq!(marked, [("pay", true), ("find", true), ("login", false)]);
}

#[test]
fn an_endpoint_is_exposed_by_its_services_rules() {
    let parsed = parse(GET);
    assert!(parsed.diagnostics.is_empty(), "{:#?}", parsed.diagnostics);
    let endpoints: Vec<(&str, &[String])> = parsed
        .metadata
        .service_apis
        .iter()
        .flat_map(|a| &a.specs)
        .flat_map(|s| &s.endpoints)
        .map(|e| (e.name.as_str(), e.exposed_on.as_slice()))
        .collect();
    assert_eq!(
        endpoints,
        [("get", &["api".to_string()][..]), ("create", &[][..])]
    );
    let routes: Vec<&str> = parsed
        .metadata
        .routes_of("api")
        .map(|r| r.src.as_str())
        .collect();
    assert_eq!(routes, ["/users/{id}"]);
}

#[test]
fn an_entry_requires_a_parsed_framework_spec() {
    let parsed = parse(GET);
    let svc = &parsed.metadata.services[0];
    let mut api = parsed.metadata.service_apis[0].clone();
    assert!(encore_parser::ts_entry::has_generated_entry(svc, &api));
    api.specs[0].content = None;
    assert!(!encore_parser::ts_entry::has_generated_entry(svc, &api));
}

/// Middleware targeting `expose` matches on what the entry says, so it must
/// say what the expose rules route, not what `api()` was given.
#[test]
fn the_entry_marks_the_endpoints_the_expose_rules_route() {
    let parsed = parse(GET);
    assert!(parsed.diagnostics.is_empty(), "{:#?}", parsed.diagnostics);
    let meta = &parsed.metadata;
    let svc = meta.services.iter().find(|s| s.name == "users").unwrap();
    let api = meta
        .service_apis
        .iter()
        .find(|a| a.service == "users")
        .unwrap();
    let entry = encore_parser::ts_entry::generated_entry(
        svc,
        api,
        &meta.domains,
        "/app/node_modules/.encore/users",
    )
    .expect("an entry")
    .expect("generated");
    let line = |name: &str| {
        entry
            .lines()
            .find(|l| l.contains(&format!("\"name\":\"{name}\"")))
            .unwrap_or_else(|| panic!("no {name}: {entry}"))
    };
    assert!(line("get").contains("\"expose\":true"), "{entry}");
    assert!(line("create").contains("\"expose\":false"), "{entry}");
}

#[test]
fn the_entry_includes_inherited_domain_tags() {
    let domain_role = encore_parser::file_role(std::path::Path::new("encore.domain.json")).unwrap();
    let parsed = parse_app_with_usage(vec![
        FileInput::new(
            "/app/billing/encore.domain.json",
            r#"{ "name": "billing", "tags": { "data": "pci", "tier": "domain", "scope": "outer" } }"#,
            domain_role,
        ),
        FileInput::new(
            "/app/billing/payments/encore.domain.json",
            r#"{ "name": "payments", "tags": { "scope": "inner", "owner": "pay" } }"#,
            domain_role,
        ),
        FileInput::encore_service(
            "/app/billing/payments/users/encore.service.json",
            r#"{ "name": "users", "lang": "typescript", "type": "encore-api", "tags": { "tier": "service" } }"#,
        ),
        FileInput::typescript("/app/billing/payments/users/index.ts", INDEX),
        FileInput::typescript(
            "/app/billing/payments/users/get.ts",
            r#"
import { api } from "@encore.dev/framework";
export const get = api(
  { method: "GET", path: "/users/:id", tags: { scope: "endpoint", access: "read" } },
  async (p: { id: number }): Promise<{ id: number }> => ({ id: p.id }),
);
"#,
        ),
    ]);
    assert!(parsed.diagnostics.is_empty(), "{:#?}", parsed.diagnostics);
    let meta = &parsed.metadata;
    let svc = meta.services.iter().find(|s| s.name == "users").unwrap();
    let api = meta
        .service_apis
        .iter()
        .find(|a| a.service == "users")
        .unwrap();
    let entry = encore_parser::ts_entry::generated_entry(
        svc,
        api,
        &meta.domains,
        "/app/node_modules/.encore/users",
    )
    .expect("an entry")
    .expect("generated");
    let line = entry
        .lines()
        .find(|l| l.contains("\"name\":\"get\""))
        .unwrap_or_else(|| panic!("no get: {entry}"));
    // Outermost domain (`data: pci`), nested domain (`owner: pay`), service override
    // (`tier: service`), and endpoint override (`scope: endpoint`, `access: read`).
    assert!(
        line.contains(
            r#""tags":{"access":"read","data":"pci","owner":"pay","scope":"endpoint","tier":"service"}"#
        ),
        "{line}"
    );
}

#[test]
fn expose_true_names_no_gateway_and_is_diagnosed() {
    // `expose: true` once meant the default gateway; an app has none.
    let parsed = parse(&GET.replace(
        r#"{ method: "GET", path: "/users/:id" }"#,
        r#"{ expose: true, method: "GET", path: "/users/:id" }"#,
    ));
    let diags = &parsed.diagnostics;
    assert_eq!(diags.len(), 1, "{diags:#?}");
    assert_eq!(diags[0].code, ErrorCode::DefaultGateway);
    assert!(
        diags[0]
            .message
            .contains("endpoint \"get\" of service \"users\" is exposed without naming a gateway")
            && diags[0].message.contains("remove `expose: true`"),
        "{}",
        diags[0].message
    );
}

#[test]
fn problems_are_reported_at_the_endpoint() {
    let parsed = parse(
        "import { api } from \"@encore.dev/framework\";\n\nexport const broken = api({ path: \"/x/:id\" }, async () => {});\n",
    );
    let (diags, warnings): (Vec<_>, Vec<_>) = parsed
        .diagnostics
        .iter()
        .partition(|d| d.severity == encore_parser::ir::Severity::Error);
    assert_eq!(diags.len(), 1, "{diags:#?}");
    assert_eq!(diags[0].code, ErrorCode::InvalidEndpoint);
    assert!(diags[0].message.contains("{id}"), "{diags:#?}");
    // With `get` gone, the service's rule for it reaches nothing: a warning.
    assert_eq!(warnings.len(), 1, "{warnings:#?}");
    assert_eq!(warnings[0].code, ErrorCode::InvalidExposeRule);
    assert!(
        warnings[0].message.contains("which has no matching route"),
        "{}",
        warnings[0].message
    );
}

/// `tests/ts/api-framework`, the fixture `encore check` runs, as the parser
/// reads it: its sources, without `node_modules`.
fn fixture() -> Vec<FileInput> {
    let root =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/ts/api-framework");
    let root = root.canonicalize().unwrap();
    let mut files = Vec::new();
    let mut dirs = vec![root.clone()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                if path.file_name().is_some_and(|n| n != "node_modules") {
                    dirs.push(path);
                }
            } else if let Some(role) = encore_parser::app_file_role(&root, &path) {
                let text = std::fs::read_to_string(&path).unwrap();
                files.push(FileInput::new(path.to_string_lossy(), text, role));
            }
        }
    }
    files
}

#[test]
fn the_fixture_parses_and_gets_entries() {
    let parsed = parse_app_with_usage(fixture());
    assert!(parsed.diagnostics.is_empty(), "{:#?}", parsed.diagnostics);
    let meta = &parsed.metadata;
    for (service, endpoints) in [
        ("users", &["create", "get", "search", "hook", "purge"][..]),
        ("orders", &["place", "list"][..]),
    ] {
        let svc = meta.services.iter().find(|s| s.name == service).unwrap();
        let api = meta
            .service_apis
            .iter()
            .find(|a| a.service == service)
            .unwrap();
        assert!(encore_parser::ts_entry::runs_entry(svc));
        assert!(encore_parser::ts_entry::builds_entry(svc));
        let entry = encore_parser::ts_entry::generated_entry(
            svc,
            api,
            &meta.domains,
            "/x/node_modules/.encore/s",
        )
        .expect("an entry")
        .expect("generated");
        for name in endpoints {
            assert!(
                entry.contains(&format!("\"name\":\"{name}\"")),
                "{name}: {entry}"
            );
        }
        assert_eq!(
            entry.contains("definition.default"),
            service == "users",
            "{entry}"
        );
    }
}
