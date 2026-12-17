//! The clients each consumer has, as a salsa computation: each service with
//! `clients` has the surfaces of the services it lists, surfaced on
//! `SessionOutput.service_clients`, and each frontend those of its
//! gateways. The daemon generates the clients from them (ADR 0019; its
//! tests, `encore_cli::daemon::clients`, cover what is generated).
//!
//! Functional coverage drives a real on-disk `ParseSession` (the apispecs.rs
//! pattern); the incrementality proof drives an event-logged `Database` with
//! in-memory files and asserts which queries (re-)executed — a target-spec
//! edit changes exactly the affected surfaces and nothing else.

use std::fs;
use std::path::Path;

use encore_parser::clients::service_clients;
use encore_parser::db::Database;
use encore_parser::ir::ErrorCode;
use encore_parser::queries;
use encore_parser::testing::{executed_queries, native_path};
use encore_parser::watch::{EmbedContents, service_fingerprints};
use encore_parser::{FileInput, ParseSession, SessionOutput};
use salsa::Setter;

const USERS_OPENAPI: &str = r##"
openapi: 3.0.3
info: { title: Users, version: "1.0" }
paths:
  /users/{id}:
    get:
      operationId: getUser
      responses:
        "200":
          description: ok
          content:
            application/json:
              schema: { $ref: "#/components/schemas/User" }
components:
  schemas:
    User:
      type: object
      required: [id]
      properties:
        id: { type: string }
        name: { type: string }
"##;

fn write(root: &Path, rel: &str, contents: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn write_fixture(root: &Path) {
    write(root, "encore.app.json", r#"{ "id": "test-app" }"#);
    write(
        root,
        "users/encore.service.json",
        r#"{ "name": "users", "lang": "go", "api": {"specs": [{"type": "openapi", "spec": "./openapi.yaml"}]} }"#,
    );
    write(root, "users/openapi.yaml", USERS_OPENAPI);
    write(
        root,
        "web/encore.service.json",
        r#"{ "name": "web", "lang": "typescript", "clients": ["users"] }"#,
    );
    write(
        root,
        "worker/encore.service.json",
        r#"{ "name": "worker", "lang": "go", "clients": ["users"] }"#,
    );
}

fn parse(root: &Path) -> SessionOutput {
    ParseSession::seed(root.to_path_buf()).output()
}

/// The clients entry for the named consumer service.
fn consumer<'a>(out: &'a SessionOutput, service: &str) -> &'a encore_parser::ir::ServiceClients {
    out.service_clients
        .iter()
        .find(|c| c.service == service)
        .unwrap_or_else(|| panic!("no service_clients entry for {service}"))
}

#[test]
fn each_consumer_has_the_surfaces_of_what_it_lists() {
    let dir = tempfile::tempdir().unwrap();
    write_fixture(dir.path());
    let out = parse(dir.path());
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);

    // Only services listing clients get an entry.
    let consumers: Vec<&str> = out
        .service_clients
        .iter()
        .map(|c| c.service.as_str())
        .collect();
    assert_eq!(consumers, ["web", "worker"]);

    // Each in its own language, of the one surface.
    let web = consumer(&out, "web");
    assert_eq!(web.lang, encore_parser::ir::ServiceLang::TypeScript);
    assert!(Path::new(&web.anchor.path).ends_with("web/encore.service.json"));
    assert_eq!(web.clients.len(), 1);
    let client = &web.clients[0];
    assert_eq!(client.surface.service, "users");
    let names: Vec<&str> = client
        .surface
        .specs
        .iter()
        .map(|s| s.name.as_str())
        .collect();
    assert_eq!(names, ["openapi"]);
    // A problem generating it is the target's.
    assert!(Path::new(&client.anchor.path).ends_with("users/encore.service.json"));
    assert!(client.anchor.text.contains("\"name\": \"users\""));

    let worker = consumer(&out, "worker");
    assert_eq!(worker.lang, encore_parser::ir::ServiceLang::Go);
    assert_eq!(worker.clients, web.clients);
}

#[test]
fn a_spec_change_changes_the_surface() {
    let dir = tempfile::tempdir().unwrap();
    write_fixture(dir.path());
    let mut session = ParseSession::seed(dir.path().to_path_buf());
    let before = session.output();

    // Add an operation to the target's spec.
    let spec_path = dir.path().join("users/openapi.yaml");
    let extended = USERS_OPENAPI.replace(
        "components:",
        r#"  /users:
    post:
      operationId: createUser
      responses: { "204": { description: created } }
components:"#,
    );
    fs::write(&spec_path, extended).unwrap();
    session.apply_changes(&[spec_path]);
    let after = session.output();
    assert!(after.diagnostics.is_empty(), "{:?}", after.diagnostics);

    let (b, a) = (consumer(&before, "worker"), consumer(&after, "worker"));
    assert_ne!(b, a, "a spec change must change the surface");
    let json = |c: &encore_parser::ir::ServiceClients| match &c.clients[0].surface.specs[0].content
    {
        encore_parser::ir::SpecContent::OpenApi { json, .. } => json.clone(),
        other => panic!("{other:?}"),
    };
    assert!(json(a).contains("createUser"));
    assert!(!json(b).contains("createUser"));
}

/// A spec the parser takes, but no client can be generated from, is no
/// problem of the parse's: generating is the daemon's, which reports it.
#[test]
fn a_spec_no_client_is_generated_from_is_no_parse_error() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "encore.app.json", r#"{ "id": "test-app" }"#);
    // A valid schema fragment (no Query root): fine as a spec — the parser
    // deliberately allows it — but no client can be generated from it.
    write(
        dir.path(),
        "gql/encore.service.json",
        r#"{ "name": "gql", "lang": "go", "api": {"specs": [{"type": "graphql", "schema": "./schema.graphql"}]} }"#,
    );
    write(
        dir.path(),
        "gql/schema.graphql",
        "type Thing {\n  id: ID\n}\n",
    );
    write(
        dir.path(),
        "web/encore.service.json",
        r#"{ "name": "web", "lang": "typescript", "clients": ["gql"] }"#,
    );

    let out = parse(dir.path());
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    assert_eq!(consumer(&out, "web").clients[0].surface.service, "gql");
}

/// The `users` service of [`write_gateway_fixture`], whose `api.expose` is
/// `expose`.
fn users_service(expose: &str) -> String {
    format!(
        r#"{{ "name": "users", "lang": "go", "api": {{"specs": [{{"type": "openapi", "spec": "./openapi.yaml"}}], "expose": {expose}}} }}"#
    )
}

/// A fixture where `users` exposes one operation on the gateway `api` and
/// two frontends consume it: a file-declared one and a frontend-hosting
/// service.
fn write_gateway_fixture(root: &Path) {
    write(root, "encore.app.json", r#"{ "id": "test-app" }"#);
    write(root, "gateway/encore.gateway.json", r#"{ "name": "api" }"#);
    write(
        root,
        "users/encore.service.json",
        &users_service(r#"[{"gateway": "api", "path": "/users/{id}"}]"#),
    );
    write(root, "users/openapi.yaml", USERS_OPENAPI);
    write(
        root,
        "web/encore.frontend.json",
        r#"{ "name": "web", "lang": "typescript", "gateways": ["api"] }"#,
    );
    write(
        root,
        "dash/encore.service.json",
        r#"{ "name": "dash", "lang": "typescript", "frontend": { "gateways": ["api"] } }"#,
    );
}

#[test]
fn each_frontend_has_its_gateways_surfaces() {
    let dir = tempfile::tempdir().unwrap();
    write_gateway_fixture(dir.path());
    let out = parse(dir.path());
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);

    let consumers: Vec<(&str, &str)> = out
        .gateway_clients
        .iter()
        .map(|c| (c.frontend.as_str(), c.root_dir.as_str()))
        .collect();
    let root = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
    assert_eq!(
        consumers,
        [
            ("dash", root("dash").as_str()),
            ("web", root("web").as_str())
        ]
    );

    // Both consumers share one surface (keyed by gateway).
    let dash = &out.gateway_clients[0];
    let web = &out.gateway_clients[1];
    assert_eq!(dash.gateways, web.gateways);
    assert_eq!(web.gateways.len(), 1);
    let gateway = &web.gateways[0];
    assert_eq!(gateway.gateway, "api");
    let services: Vec<&str> = gateway
        .services
        .iter()
        .map(|s| s.surface.service.as_str())
        .collect();
    assert_eq!(services, ["users"]);
}

#[test]
fn an_exposure_change_changes_the_gateway_surface() {
    let dir = tempfile::tempdir().unwrap();
    write_gateway_fixture(dir.path());
    let mut session = ParseSession::seed(dir.path().to_path_buf());
    let before = session.output();

    assert_eq!(before.gateway_clients[0].gateways[0].services.len(), 1);

    // Drop the rule exposing the operation: the service's config changes,
    // and the gateway has nothing of it left.
    let config_path = dir.path().join("users/encore.service.json");
    fs::write(&config_path, users_service("[]")).unwrap();
    session.apply_changes(&[config_path]);
    let after = session.output();
    assert!(after.diagnostics.is_empty(), "{:?}", after.diagnostics);
    assert_ne!(before.gateway_clients, after.gateway_clients);
    assert!(after.gateway_clients[0].gateways[0].services.is_empty());
}

#[test]
fn materialized_client_paths_do_not_trigger_reloads() {
    let dir = tempfile::tempdir().unwrap();
    write_fixture(dir.path());
    let session = ParseSession::seed(dir.path().to_path_buf());
    let filter = session.watch_filter();

    // The daemon's own writes under encore_gen (any language's layout) must
    // not loop a reload, despite the source-like extensions.
    for p in [
        "worker/encore_gen/clients/usersopenapi/usersopenapi.go",
        "worker/encore_gen/.gitignore",
        "web/encore_gen/clients/users/openapi.ts",
        "web/encore_gen/clients/users/index.ts",
        "web/encore_gen/clients/index.ts",
        "worker/src/encore_gen/clients/users/openapi.rs",
        "worker/encore_gen/clients/users/openapi.py",
        "worker/encore_gen/clients/users/__init__.py",
    ] {
        assert!(
            !filter.should_reload(&dir.path().join(p)),
            "{p} must not reload"
        );
    }
    // Real source still does.
    assert!(filter.should_reload(&dir.path().join("worker/main.go")));
}

/// Whether a query of the given name ran at all in `events`.
fn ran(db: &Database, events: &[salsa::Event], name: &str) -> bool {
    executed_queries(db, events).iter().any(|q| q == name)
}

#[test]
fn incremental_surfaces_are_shared_and_scoped() {
    let mut db = Database::with_event_log();
    let files = vec![
        FileInput::app_manifest(native_path("encore.app.json"), r#"{ "id": "test-app" }"#),
        FileInput::encore_service(
            native_path("users/encore.service.json"),
            r#"{ "name": "users", "lang": "go", "api": {"specs": [{"type": "openapi", "spec": "./openapi.yaml"}]} }"#,
        ),
        FileInput::openapi_spec(native_path("users/openapi.yaml"), USERS_OPENAPI),
        FileInput::encore_service(
            native_path("web/encore.service.json"),
            r#"{ "name": "web", "lang": "typescript", "clients": ["users"] }"#,
        ),
        FileInput::encore_service(
            native_path("worker/encore.service.json"),
            r#"{ "name": "worker", "lang": "go", "clients": ["users"] }"#,
        ),
        FileInput::go(native_path("worker/main.go"), "package worker\n"),
    ];
    let ws = encore_parser::build_workspace(&mut db, files);
    let spec_file = ws
        .files(&db)
        .iter()
        .find(|f| *f.path(&db) == native_path("users/openapi.yaml"))
        .copied()
        .unwrap();
    let go_file = ws
        .files(&db)
        .iter()
        .find(|f| *f.path(&db) == native_path("worker/main.go"))
        .copied()
        .unwrap();

    // Prime: the surface is computed once, whatever its consumers' languages.
    let embeds = EmbedContents::new(&db, Vec::new());
    let before = service_clients(&db, ws);
    let initial = service_fingerprints(&db, ws, embeds);
    let events = db.take_events();
    assert_eq!(
        executed_queries(&db, &events)
            .iter()
            .filter(|q| *q == "client_surface")
            .count(),
        1
    );

    // An edit to an unrelated source file changes nothing.
    go_file
        .set_text(&mut db)
        .to("package worker // edited\n".to_string());
    let after = service_clients(&db, ws);
    assert_ne!(initial, service_fingerprints(&db, ws, embeds));
    let events = db.take_events();
    assert!(ran(&db, &events, "service_fingerprints"));
    assert!(!ran(&db, &events, "client_fingerprints"));
    assert!(
        !ran(&db, &events, "service_clients"),
        "unrelated edit must not recompute the clients: {:?}",
        executed_queries(&db, &events)
    );
    assert_eq!(before, after);

    // An edit to the target's spec changes them.
    go_file.set_text(&mut db).to("package worker\n".to_string());
    assert_eq!(initial, service_fingerprints(&db, ws, embeds));
    let _ = db.take_events();
    spec_file
        .set_text(&mut db)
        .to(USERS_OPENAPI.replace("getUser", "fetchUser"));
    let after = service_clients(&db, ws);
    let changed = service_fingerprints(&db, ws, embeds);
    let events = db.take_events();
    assert!(ran(&db, &events, "client_fingerprints"));
    for (old, new) in initial.entries.iter().zip(&changed.entries) {
        assert_eq!(
            old.hash != new.hash,
            old.service != "users",
            "{}",
            old.service
        );
    }
    assert!(ran(&db, &events, "client_surface"));
    assert_ne!(before, after);

    // A cosmetic spec edit (YAML comment; canonical JSON unchanged) reaches
    // the surface but backdates there.
    let _ = db.take_events();
    spec_file.set_text(&mut db).to(format!(
        "# cosmetic comment\n{}",
        USERS_OPENAPI.replace("getUser", "fetchUser")
    ));
    assert_eq!(changed, service_fingerprints(&db, ws, embeds));
    let events = db.take_events();
    assert!(!ran(&db, &events, "client_fingerprints"));
    assert!(
        !ran(&db, &events, "service_clients"),
        "cosmetic spec edit must backdate at the surface: {:?}",
        executed_queries(&db, &events)
    );
    let _ = queries::diagnostics(&db, ws);
}

/// An endpoint's exposure is resolved, in the service-level query, from
/// the app's expose rules: a gateway's edit that leaves its routes alone
/// re-resolves nothing; a rule of its own, naming the service, does.
#[test]
fn only_a_change_of_the_rules_reresolves_exposure() {
    let mut db = Database::with_event_log();
    let files = vec![
        FileInput::app_manifest(native_path("encore.app.json"), r#"{ "id": "test-app" }"#),
        FileInput::encore_service(
            native_path("users/encore.service.json"),
            users_service(r#"[{"gateway": "public", "path": "/users/{id}"}]"#),
        ),
        FileInput::openapi_spec(native_path("users/openapi.yaml"), USERS_OPENAPI),
        FileInput::encore_gateway(
            native_path("gateways/public/encore.gateway.json"),
            r#"{ "name": "public" }"#,
        ),
        FileInput::encore_gateway(
            native_path("gateways/admin/encore.gateway.json"),
            r#"{ "name": "admin" }"#,
        ),
    ];
    let ws = encore_parser::build_workspace(&mut db, files);
    let admin = ws
        .files(&db)
        .iter()
        .find(|f| *f.path(&db) == native_path("gateways/admin/encore.gateway.json"))
        .copied()
        .unwrap();
    let exposed_on = |db: &Database| -> Vec<String> {
        queries::app_metadata(db, ws).service_apis[0].specs[0].endpoints[0]
            .exposed_on
            .clone()
    };
    assert_eq!(exposed_on(&db), ["public"]);
    let _ = db.take_events();

    // Another gateway's CORS edit leaves the routes alone: nothing
    // re-resolves.
    admin
        .set_text(&mut db)
        .to(r#"{ "name": "admin", "cors": { "allow_headers": ["x-tenant"] } }"#.to_string());
    assert_eq!(exposed_on(&db), ["public"]);
    let events = db.take_events();
    assert!(
        !ran(&db, &events, "service_api"),
        "{:?}",
        executed_queries(&db, &events)
    );

    // A rule of the gateway's own, naming the service, does.
    admin.set_text(&mut db).to(
        r#"{ "name": "admin", "expose": [{ "service": "users", "path": "/users/{id}" }] }"#
            .to_string(),
    );
    assert_eq!(exposed_on(&db), ["admin", "public"]);
    let events = db.take_events();
    assert!(ran(&db, &events, "service_api"));
}

#[test]
fn go_in_a_directory_go_ignores_is_neither_parsed_nor_watched() {
    let dir = tempfile::tempdir().unwrap();
    write_fixture(dir.path());
    // Not Go a parse could take: it would be reported if it were parsed.
    write(dir.path(), "worker/testdata/broken.go", "package (\n");
    write(
        dir.path(),
        "testdata/mod/go.mod",
        "module example.com/fixture\n",
    );
    let session = ParseSession::seed(dir.path().to_path_buf());

    let files: Vec<String> = session.files_by_id().into_iter().map(|f| f.path).collect();
    assert!(!files.iter().any(|f| f.contains("testdata")), "{files:?}");
    let filter = session.watch_filter();
    assert!(!filter.should_reload(&dir.path().join("worker/testdata/broken.go")));
    assert!(!filter.should_reload(&dir.path().join("testdata/mod/go.mod")));
    assert!(!filter.should_reload(&dir.path().join("worker/_old/old.go")));
    assert!(filter.should_reload(&dir.path().join("worker/main.go")));
}

const USERS_GRAPHQL: &str = "type Query {\n  user(id: ID!): String\n}\n";

/// An app whose `users` declares `api.specs`, as JSON, with an OpenAPI spec, a
/// GraphQL schema and a proto dir to point entries at, and a Python and a Go
/// service depending on it.
fn write_named_fixture(root: &Path, api: &str) {
    write(root, "encore.app.json", r#"{ "id": "test-app" }"#);
    write(
        root,
        "users/encore.service.json",
        &format!(r#"{{ "name": "users", "lang": "go", "api": {{ "specs": {api} }} }}"#),
    );
    write(root, "users/openapi.yaml", USERS_OPENAPI);
    write(
        root,
        "users/admin.yaml",
        &USERS_OPENAPI
            .replace("/users/{id}", "/admin/users/{id}")
            .replace("getUser", "getAdminUser"),
    );
    write(root, "users/schema.graphql", USERS_GRAPHQL);
    for dir in ["public", "internal"] {
        write(
            root,
            &format!("users/proto/{dir}/{dir}.proto"),
            &format!(
                "syntax = \"proto3\";\npackage {dir}.v1;\nmessage Req {{}}\n\
                 service {}Service {{ rpc Do(Req) returns (Req); }}\n",
                if dir == "public" {
                    "Public"
                } else {
                    "Internal"
                },
            ),
        );
    }
    write(
        root,
        "pysvc/encore.service.json",
        r#"{ "name": "pysvc", "lang": "python", "clients": ["users"] }"#,
    );
    write(
        root,
        "worker/encore.service.json",
        r#"{ "name": "worker", "lang": "go", "clients": ["users"] }"#,
    );
}

#[test]
fn surfaces_name_their_specs_after_their_api_entries() {
    let dir = tempfile::tempdir().unwrap();
    write_named_fixture(
        dir.path(),
        r#"[
            { "type": "http", "prefix": "/raw" },
            { "type": "openapi", "spec": "openapi.yaml" },
            { "type": "graphql", "schema": "schema.graphql", "name": "storefront" },
            { "type": "grpc", "protos": "proto/public" },
            { "type": "grpc", "protos": "proto/internal", "name": "internal" }
        ]"#,
    );
    let out = parse(dir.path());
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);

    // A spec per entry, in config order; the passthrough has none.
    let specs: Vec<(u32, &str)> = consumer(&out, "pysvc").clients[0]
        .surface
        .specs
        .iter()
        .map(|s| (s.spec_index, s.name.as_str()))
        .collect();
    assert_eq!(
        specs,
        [
            (1, "openapi"),
            (2, "storefront"),
            (3, "grpc"),
            (4, "internal")
        ]
    );
}

#[test]
fn two_unnamed_api_entries_of_one_type_are_an_error() {
    let dir = tempfile::tempdir().unwrap();
    write_named_fixture(
        dir.path(),
        r#"[
            { "type": "grpc", "protos": "proto/public" },
            { "type": "openapi", "spec": "openapi.yaml" },
            { "type": "grpc", "protos": "proto/internal" }
        ]"#,
    );
    let out = parse(dir.path());
    let dups: Vec<&str> = out
        .diagnostics
        .iter()
        .filter(|d| d.code == ErrorCode::DuplicateApiName)
        .map(|d| d.message.as_str())
        .collect();
    assert_eq!(dups.len(), 1, "{:?}", out.diagnostics);
    let msg = dups[0];
    assert!(
        msg.contains("\"api\".\"specs\"[0] and \"api\".\"specs\"[2]")
            && msg.contains("\"grpc\"")
            && msg.contains("named after its type")
            && msg.contains("set a distinct \"name\" on one of them"),
        "{msg}"
    );

    // Naming one fixes it.
    write_named_fixture(
        dir.path(),
        r#"[
            { "type": "grpc", "protos": "proto/public" },
            { "type": "openapi", "spec": "openapi.yaml" },
            { "type": "grpc", "protos": "proto/internal", "name": "internal" }
        ]"#,
    );
    let out = parse(dir.path());
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
}

#[test]
fn two_graphql_entries_of_one_name_are_reported_once() {
    let dir = tempfile::tempdir().unwrap();
    write_named_fixture(
        dir.path(),
        r#"[
            { "type": "graphql", "schema": "schema.graphql" },
            { "type": "graphql", "schema": "schema.graphql", "path": "/other" }
        ]"#,
    );
    let out = parse(dir.path());
    let codes: Vec<ErrorCode> = out.diagnostics.iter().map(|d| d.code).collect();
    // Not a duplicate endpoint too: the entry's name is its endpoint's.
    assert_eq!(
        codes,
        [ErrorCode::DuplicateApiName],
        "{:?}",
        out.diagnostics
    );
}

#[test]
fn an_api_entry_name_must_be_an_identifier() {
    let dir = tempfile::tempdir().unwrap();
    write_named_fixture(
        dir.path(),
        r#"[{ "type": "openapi", "spec": "openapi.yaml", "name": "my-api" }]"#,
    );
    let out = parse(dir.path());
    assert!(
        out.diagnostics.iter().any(|d| d
            .message
            .contains("\"api\".\"specs\"[0].name must be a valid identifier")),
        "{:?}",
        out.diagnostics
    );
}

#[test]
fn client_graphql_globs_dirs_and_by_api_attach_per_consumer() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "encore.app.json", r#"{ "id": "test-app" }"#);
    write(
        root,
        "users/encore.service.json",
        r#"{
            "name": "users",
            "lang": "go",
            "api": {
                "specs": [
                    { "type": "graphql", "schema": "schema.graphql", "name": "storefront" },
                    { "type": "graphql", "schema": "schema.graphql", "path": "/admin", "name": "admin" }
                ]
            }
        }"#,
    );
    write(root, "users/schema.graphql", USERS_GRAPHQL);

    // Consumer 1 uses a glob inside a ByApi object map.
    write(
        root,
        "orders/encore.service.json",
        r#"{
            "name": "orders",
            "lang": "typescript",
            "clients": [
                {
                    "service": "users",
                    "graphql": {
                        "storefront": "./queries/**/*.graphql"
                    }
                }
            ]
        }"#,
    );
    write(
        root,
        "orders/queries/a/get_user.graphql",
        "query GetUser($id: ID!) { user(id: $id) }\n",
    );
    write(
        root,
        "orders/queries/b/other.graphql",
        "query Other($id: ID!) { user(id: $id) }\n",
    );
    // Non-matching file should not be picked up.
    write(root, "orders/queries/notes.txt", "ignored\n");

    // Consumer 2 uses plain string client (execute-only, 0 documents).
    write(
        root,
        "billing/encore.service.json",
        r#"{ "name": "billing", "lang": "go", "clients": ["users"] }"#,
    );

    let out = parse(root);
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);

    let orders_specs = &consumer(&out, "orders").clients[0].surface.specs;
    let storefront = orders_specs
        .iter()
        .find(|s| s.name == "storefront")
        .unwrap();
    let admin = orders_specs.iter().find(|s| s.name == "admin").unwrap();
    let paths: Vec<&str> = storefront
        .graphql_documents
        .iter()
        .map(|d| d.path.as_str())
        .collect();
    assert_eq!(
        paths,
        ["queries/a/get_user.graphql", "queries/b/other.graphql"]
    );
    assert!(admin.graphql_documents.is_empty());

    // Billing has no query documents attached.
    let billing_specs = &consumer(&out, "billing").clients[0].surface.specs;
    assert!(billing_specs.iter().all(|s| s.graphql_documents.is_empty()));
}

#[test]
fn graphql_query_paths_are_shared_across_patterns_and_text_edits() {
    let mut db = Database::with_event_log();
    let files = vec![
        FileInput::app_manifest(native_path("encore.app.json"), r#"{ "id": "test-app" }"#),
        FileInput::encore_service(
            native_path("users/encore.service.json"),
            r#"{ "name": "users", "lang": "go", "api": {"specs": [{"type": "graphql", "schema": "schema.graphql"}]} }"#,
        ),
        FileInput::graphql_schema(native_path("users/schema.graphql"), USERS_GRAPHQL),
        FileInput::encore_service(
            native_path("web/encore.service.json"),
            r#"{ "name": "web", "lang": "typescript", "clients": [{
                "service": "users", "graphql": ["./queries/", "queries/*.gql", "queries/b.gql", "custom.txt"]
            }] }"#,
        ),
        FileInput::graphql_query(native_path("web/queries/b.gql"), "B"),
        FileInput::graphql_query(native_path("web/queries/nested/a.graphql"), "A"),
        FileInput::graphql_query(native_path("web/custom.txt"), "custom"),
        FileInput::graphql_query(native_path("web/queries-old/c.graphql"), "other"),
        FileInput::graphql_query(native_path("web/queries/notes.txt"), "notes"),
    ];
    let ws = encore_parser::build_workspace(&mut db, files);
    let docs = |db: &Database| {
        service_clients(db, ws)[0].clients[0].surface.specs[0]
            .graphql_documents
            .clone()
    };
    let before = docs(&db);
    assert_eq!(
        before.iter().map(|d| d.path.as_str()).collect::<Vec<_>>(),
        ["custom.txt", "queries/b.gql", "queries/nested/a.graphql"]
    );
    let missing = |db: &Database| {
        queries::diagnostics(db, ws)
            .into_iter()
            .filter(|d| d.message.contains("matched no .graphql files"))
            .map(|d| d.message)
            .collect::<Vec<_>>()
    };
    assert!(missing(&db).is_empty());
    let events = db.take_events();
    assert_eq!(
        executed_queries(&db, &events)
            .iter()
            .filter(|q| *q == "query_files")
            .count(),
        1
    );

    // Non-matching files contribute paths only. A matching edit refreshes
    // the document without having to rediscover its path.
    let other = queries::file_index(&db, ws)[&native_path("web/queries-old/c.graphql")];
    other.set_text(&mut db).to("changed".into());
    assert_eq!(docs(&db), before);
    assert!(!ran(&db, &db.take_events(), "service_clients"));
    let query = queries::file_index(&db, ws)[&native_path("web/queries/b.gql")];
    query.set_text(&mut db).to("edited".into());
    assert_eq!(docs(&db)[1].source, "edited");
    assert!(!ran(&db, &db.take_events(), "query_files"));

    query
        .set_path(&mut db)
        .to(native_path("web/queries/d.graphql"));
    assert_eq!(docs(&db)[1].path, "queries/d.graphql");
    assert!(ran(&db, &db.take_events(), "query_files"));
    let errors = missing(&db);
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert!(errors.iter().any(|m| m.contains("queries/*.gql")));
    assert!(errors.iter().any(|m| m.contains("queries/b.gql")));
}

#[test]
fn client_graphql_validation_catches_empty_glob_unknown_api_and_ambiguity() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "encore.app.json", r#"{ "id": "test-app" }"#);
    write(
        root,
        "users/encore.service.json",
        r#"{
            "name": "users",
            "lang": "go",
            "api": {
                "specs": [
                    { "type": "graphql", "schema": "schema.graphql", "name": "storefront" },
                    { "type": "graphql", "schema": "schema.graphql", "path": "/admin", "name": "admin" }
                ]
            }
        }"#,
    );
    write(root, "users/schema.graphql", USERS_GRAPHQL);

    // Ambiguous shorthand when target service has 2 GraphQL APIs.
    write(
        root,
        "ambig/encore.service.json",
        r#"{
            "name": "ambig",
            "lang": "go",
            "clients": [{ "service": "users", "graphql": "./queries/*.graphql" }]
        }"#,
    );
    // Unknown API name + glob matching 0 files.
    write(
        root,
        "broken/encore.service.json",
        r#"{
            "name": "broken",
            "lang": "go",
            "clients": [{
                "service": "users",
                "graphql": {
                    "storefront": "./missing/**/*.graphql",
                    "nope": "./also-missing.graphql"
                }
            }]
        }"#,
    );

    let out = parse(root);
    let msgs: Vec<&str> = out.diagnostics.iter().map(|d| d.message.as_str()).collect();
    assert!(
        msgs.iter()
            .any(|m| m.contains("declares multiple GraphQL APIs")),
        "{msgs:?}"
    );
    assert!(
        msgs.iter()
            .any(|m| m.contains("has no GraphQL API named \"nope\"")),
        "{msgs:?}"
    );
    assert!(
        msgs.iter().any(|m| m
            .contains("GraphQL query glob \"./missing/**/*.graphql\" matched no .graphql files")),
        "{msgs:?}"
    );
}

#[cfg(unix)]
#[test]
fn graphql_query_paths_do_not_follow_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let app = dir.path().join("app");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&app).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    write(&outside, "secret.graphql", "query Secret { ok }");

    write(&app, "encore.app.json", r#"{ "id": "symlink-test" }"#);
    write(
        &app,
        "api/encore.service.json",
        r#"{ "name": "api", "lang": "go", "api": { "specs": [{ "type": "graphql", "schema": "schema.graphql", "path": "/graphql" }] } }"#,
    );
    write(&app, "api/schema.graphql", "type Query { ok: Boolean! }");
    write(
        &app,
        "consumer/encore.service.json",
        r#"{
            "name": "consumer",
            "lang": "go",
            "clients": [{
                "service": "api",
                "graphql": ["queries/link.graphql", "queries/*.graphql", "linked_dir/secret.graphql"]
            }]
        }"#,
    );
    std::fs::create_dir_all(app.join("consumer/queries")).unwrap();
    std::os::unix::fs::symlink(
        outside.join("secret.graphql"),
        app.join("consumer/queries/link.graphql"),
    )
    .unwrap();
    std::os::unix::fs::symlink(&outside, app.join("consumer/linked_dir")).unwrap();

    let out = parse(&app);
    let spec = &consumer(&out, "consumer").clients[0].surface.specs[0];
    assert!(
        spec.graphql_documents.is_empty(),
        "symlinked GraphQL query files must not be ingested: {:?}",
        spec.graphql_documents
    );
}
