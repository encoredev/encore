//! What the daemon generates from the parse's surfaces, and what it
//! reports when it cannot.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use encore_parser::ir::ErrorCode;

use super::super::tests::{clean, generated};
use super::*;

/// `path`, an app-relative path written with `/`, as a diagnostic names it
/// on this platform: with its separators.
fn native(path: &str) -> String {
    Path::new(path)
        .components()
        .collect::<std::path::PathBuf>()
        .display()
        .to_string()
}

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
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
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

/// The paths of the files a consumer's clients have, sorted.
fn paths(generated: &Generated, consumer: &str) -> Vec<String> {
    let mut paths: Vec<String> = generated.services[consumer]
        .iter()
        .flat_map(|c| c.files.iter().map(|f| f.path.clone()))
        .collect();
    paths.sort();
    paths
}

/// What generating `root`'s clients reported, rendered as a run shows it.
fn problems(root: &Path) -> (Vec<ErrorCode>, Vec<String>) {
    let (snapshot, generated) = generated(root);
    assert!(generated.is_none(), "nothing failed");
    let codes = snapshot.output.diagnostics.iter().map(|d| d.code).collect();
    let rendered = crate::daemon::parser::render(&snapshot.output, snapshot.files, root, false);
    (codes, rendered.diagnostics)
}

#[test]
fn each_consumer_gets_its_clients_in_its_language() {
    let dir = tempfile::tempdir().unwrap();
    write_fixture(dir.path());
    let (_, generated) = clean(dir.path());

    // web is TypeScript: one client for users' one spec, in a module
    // re-exporting it.
    let web = &generated.services["web"];
    assert_eq!(web.len(), 1);
    assert_eq!(web[0].target, "users");
    assert_eq!(
        paths(&generated, "web"),
        ["users/index.ts", "users/openapi.ts"]
    );
    let ts = &web[0].files[0].contents;
    assert!(
        ts.contains("export class Client") && ts.contains("getUser"),
        "{ts}"
    );

    // worker is Go: same target, generated as Go.
    let worker = &generated.services["worker"];
    assert_eq!(paths(&generated, "worker"), ["usersopenapi.go"]);
    let go = &worker[0].files[0].contents;
    assert!(
        go.contains("package usersopenapi") && go.contains("GetUser"),
        "{go}"
    );
}

#[test]
fn shared_clients_still_compare_the_full_spec() {
    let dir = tempfile::tempdir().unwrap();
    write_fixture(dir.path());
    let (out, _) = clean(dir.path());
    let surface = &out.service_clients[0].clients[0].surface;
    let input = RunTarget {
        lang: ServiceLang::Go,
        go_gen: Some("example/a"),
        surface,
    };
    let clients = HashMap::from([(input, 1)]);
    let lookup = |surface: &ir::ClientSurface, go_gen: &str| {
        clients.contains_key(&RunTarget {
            lang: ServiceLang::Go,
            go_gen: Some(go_gen),
            surface,
        })
    };
    assert!(lookup(&surface.clone(), "example/a"));
    assert!(!lookup(surface, "example/b"));
    let mut changed = surface.clone();
    changed.specs[0].name.push_str("_v2");
    assert!(!lookup(&changed, "example/a"));
}

/// A spec the parser takes but no client can be generated from is a
/// problem of the target's, rendered at its config as the parser's own
/// are, and the parse is then not clean.
#[test]
fn a_client_that_cannot_be_generated_is_reported_at_the_target() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "encore.app.json", r#"{ "id": "test-app" }"#);
    // A valid schema fragment (no Query root): fine as a spec, but no client
    // can be generated from it.
    write(
        root,
        "gql/encore.service.json",
        r#"{ "name": "gql", "lang": "go", "api": {"specs": [{"type": "graphql", "schema": "./schema.graphql"}]} }"#,
    );
    write(root, "gql/schema.graphql", "type Thing {\n  id: ID\n}\n");
    write(
        root,
        "web/encore.service.json",
        r#"{ "name": "web", "lang": "typescript", "clients": ["gql"] }"#,
    );

    let (codes, rendered) = problems(root);
    assert_eq!(codes, [ErrorCode::ClientGenFailed]);
    let msg = &rendered[0];
    assert!(
        msg.contains("typescript") && msg.contains("\"gql\"") && msg.contains("ENC0021"),
        "{msg}"
    );
    assert!(msg.contains(&native("gql/encore.service.json")), "{msg}");
}

#[test]
fn two_entries_spelled_alike_and_two_services_spelled_alike_are_errors() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "encore.app.json", r#"{ "id": "test-app" }"#);
    // `catalog` + `openapi` and `catalogopen` + `api` are both
    // `catalogopenapi`.
    for (name, api) in [
        (
            "catalog",
            r#"{ "type": "openapi", "spec": "openapi.yaml" }"#,
        ),
        (
            "catalogopen",
            r#"{ "type": "openapi", "spec": "openapi.yaml", "name": "api" }"#,
        ),
    ] {
        write(
            root,
            &format!("{name}/encore.service.json"),
            &format!(r#"{{ "name": "{name}", "lang": "go", "api": {{ "specs": [{api}] }} }}"#),
        );
        write(root, &format!("{name}/openapi.yaml"), USERS_OPENAPI);
    }
    write(
        root,
        "worker/encore.service.json",
        r#"{ "name": "worker", "lang": "go", "clients": ["catalog", "catalogopen"] }"#,
    );
    let (codes, rendered) = problems(root);
    assert_eq!(codes, [ErrorCode::ClientGenFailed]);
    assert!(rendered[0].contains("catalogopenapi.go"), "{}", rendered[0]);
    // At the consumer's config, whose list puts them together.
    assert!(
        rendered[0].contains(&native("worker/encore.service.json")),
        "{}",
        rendered[0]
    );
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
    // A Go consumer's gRPC client imports its messages from its module.
    write(root, "worker/go.mod", "module example.com/worker\n");
}

#[test]
fn clients_are_named_after_their_api_entries() {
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
    let (_, generated) = clean(dir.path());

    // A package with a module per entry; the passthrough has none and takes
    // no name from the others.
    assert_eq!(
        paths(&generated, "pysvc"),
        [
            "users/__init__.py",
            "users/grpc.py",
            "users/internal.py",
            "users/openapi.py",
            "users/storefront.py",
        ]
    );
    let init = &generated.services["pysvc"][0]
        .files
        .iter()
        .find(|f| f.path == "users/__init__.py")
        .unwrap()
        .contents;
    assert!(init.contains("def __getattr__(name: str)"), "{init}");
    assert!(
        init.contains("from . import grpc, internal, openapi, storefront"),
        "{init}"
    );

    // In Go, a package per entry, named after the service and the entry.
    assert_eq!(
        paths(&generated, "worker"),
        [
            "usersgrpc.go",
            "usersinternal.go",
            "usersopenapi.go",
            "usersstorefront.go",
        ]
    );
}

#[test]
fn reordering_api_entries_keeps_the_client_names() {
    let entries = [
        r#"{ "type": "openapi", "spec": "openapi.yaml" }"#,
        r#"{ "type": "openapi", "spec": "admin.yaml", "name": "admin" }"#,
        r#"{ "type": "grpc", "protos": "proto/public" }"#,
    ];
    let mut modules = Vec::new();
    for order in [[0, 1, 2], [2, 1, 0]] {
        let dir = tempfile::tempdir().unwrap();
        let api: Vec<&str> = order.iter().map(|&i| entries[i]).collect();
        write_named_fixture(dir.path(), &format!("[{}]", api.join(",")));
        let (_, generated) = clean(dir.path());
        let mut files: Vec<(String, bool)> = generated.services["pysvc"][0]
            .files
            .iter()
            .map(|f| (f.path.clone(), f.contents.contains("get_admin_user")))
            .collect();
        files.sort();
        modules.push(files);
    }
    assert_eq!(modules[0], modules[1]);
    // And each name still holds its own entry's client.
    assert!(modules[0].contains(&("users/admin.py".to_string(), true)));
    assert!(modules[0].contains(&("users/openapi.py".to_string(), false)));
}

/// `users` exposes its one operation on the `api` gateway, when `expose`
/// says to, which a file frontend and a frontend-hosting service consume.
fn write_gateway_fixture(root: &Path, expose: bool) {
    write(root, "encore.app.json", r#"{ "id": "test-app" }"#);
    write(root, "gateway/encore.gateway.json", r#"{ "name": "api" }"#);
    let rules = match expose {
        true => r#"{ "gateway": "api", "path": "/users/{id}" }"#,
        false => "",
    };
    write(
        root,
        "users/encore.service.json",
        &format!(
            r#"{{ "name": "users", "lang": "go", "api": {{
                "specs": [{{ "type": "openapi", "spec": "./openapi.yaml" }}],
                "expose": [{rules}] }} }}"#
        ),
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
fn each_frontend_gets_its_gateways_clients() {
    let dir = tempfile::tempdir().unwrap();
    write_gateway_fixture(dir.path(), true);
    let (_, generated) = clean(dir.path());

    // Both consumers share the one client (generated per gateway).
    let dash = &generated.frontends["dash"];
    let web = &generated.frontends["web"];
    assert_eq!(web.len(), 1);
    assert!(Arc::ptr_eq(&dash[0].files, &web[0].files));
    assert_eq!(web[0].gateway, "api");
    assert_eq!(web[0].files.len(), 1);
    assert_eq!(web[0].files[0].path, "api.ts");
    let ts = &web[0].files[0].contents;
    assert!(ts.contains("export namespace users"), "{ts}");
    assert!(ts.contains("getUser"), "{ts}");
    assert!(ts.contains("@encore.dev/frontend"), "{ts}");

    // With the operation no longer exposed, the client has no file.
    write_gateway_fixture(dir.path(), false);
    let (_, generated) = clean(dir.path());
    assert!(generated.frontends["web"].is_empty());
}

#[test]
fn a_gateway_client_that_cannot_be_generated_is_reported_at_the_service() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "encore.app.json", r#"{ "id": "test-app" }"#);
    write(root, "gateway/encore.gateway.json", r#"{ "name": "api" }"#);
    // An exposed GraphQL schema fragment (no Query root): a valid spec, but
    // no client can be generated from it.
    write(
        root,
        "gql/encore.service.json",
        r#"{ "name": "gql", "lang": "go", "api": {"specs": [{"type": "graphql", "schema": "./schema.graphql"}], "expose": [{"gateway": "api", "path": "/graphql"}]} }"#,
    );
    write(root, "gql/schema.graphql", "type Thing {\n  id: ID\n}\n");
    write(
        root,
        "web/encore.frontend.json",
        r#"{ "name": "web", "lang": "typescript", "gateways": ["api"] }"#,
    );

    let (codes, rendered) = problems(root);
    assert_eq!(codes, [ErrorCode::ClientGenFailed]);
    let msg = &rendered[0];
    assert!(msg.contains("\"api\"") && msg.contains("\"gql\""), "{msg}");
    assert!(msg.contains(&native("gql/encore.service.json")), "{msg}");
}

/// A suite's Gateway Client is the suite's own: with no options it calls the
/// gateway in the test session, for the test making the request. A
/// frontend's of the same gateway is told its base URL, and knows no test.
#[test]
fn a_suite_s_gateway_client_needs_no_options() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_gateway_fixture(root, true);
    write(root, "e2e/encore.systest.json", "{}");
    write(root, "e2e/package.json", r#"{ "name": "e2e" }"#);

    let (_, generated) = clean(root);
    let suite = &generated.suites["e2e"];
    assert_eq!(suite.gateways.len(), 1);
    assert_eq!(suite.gateways[0].files[0].path, "api.ts");
    let suite_ts = &suite.gateways[0].files[0].contents;
    assert!(
        suite_ts.contains("const options = inTestSession(given);")
            && suite_ts.contains("encoreSystemTest.url(\"api\")")
            && suite_ts.contains("encoreSystemTest.headers()"),
        "{suite_ts}"
    );
    let frontend = &generated.frontends["web"][0].files[0].contents;
    assert!(!frontend.contains("@encore.dev/sdk"), "{frontend}");
    assert!(!frontend.contains("inTestSession"), "{frontend}");
    // The same client otherwise.
    assert!(suite_ts.contains("getUser") && frontend.contains("getUser"));
    // And the suite has a client of the service.
    assert_eq!(suite.clients[0].target, "users");
}

/// Counts what it is asked for: a client generated (rather than taken from
/// the cache) asks for its consumer's plugins.
#[derive(Default)]
struct Counting(AtomicUsize);

impl PluginsFor for Counting {
    fn plugins(&self, _root: &Path, _lang: ServiceLang) -> Box<dyn Plugins> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::new(encore_clientgen::plugin::NoPlugins)
    }
}

#[test]
fn a_surface_that_did_not_change_is_not_generated_again() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    // A spec of its own, so that no other test's generation is cached for
    // it.
    let spec = USERS_OPENAPI.replace("getUser", "getCachedUser");
    write_fixture(root);
    write(root, "users/openapi.yaml", &spec);
    let out = encore_parser::ParseSession::seed(root.to_path_buf()).output();

    let counting = Counting::default();
    let (first, problems) = super::generate(&out, &counting);
    assert!(problems.diagnostics.is_empty());
    // Once per language: web is TypeScript, worker Go.
    assert_eq!(counting.0.load(Ordering::SeqCst), 2);

    let (again, _) = super::generate(&out, &counting);
    assert_eq!(
        counting.0.load(Ordering::SeqCst),
        2,
        "nothing is generated again"
    );
    assert_eq!(first.services["web"], again.services["web"]);

    // A change of the spec is.
    write(
        root,
        "users/openapi.yaml",
        &spec.replace("getCachedUser", "getCachedUser2"),
    );
    let out = encore_parser::ParseSession::seed(root.to_path_buf()).output();
    let _ = super::generate(&out, &counting);
    assert_eq!(counting.0.load(Ordering::SeqCst), 4);
}

/// `worker`, in Go, consumes `a` and `b`: services of an OpenAPI spec each,
/// named for the test, so that no other test's generation is cached for
/// them.
fn write_sharing_fixture(root: &Path, [a, b]: [&str; 2]) {
    write(root, "encore.app.json", r#"{ "id": "test-app" }"#);
    for svc in [a, b] {
        write(
            root,
            &format!("{svc}/encore.service.json"),
            &format!(
                r#"{{ "name": "{svc}", "lang": "go", "api": {{"specs": [{{"type": "openapi", "spec": "./openapi.yaml"}}]}} }}"#
            ),
        );
        write(root, &format!("{svc}/openapi.yaml"), USERS_OPENAPI);
    }
    write(
        root,
        "worker/encore.service.json",
        &format!(r#"{{ "name": "worker", "lang": "go", "clients": ["{a}", "{b}"] }}"#),
    );
}

/// Gives `target`'s Go client in `root`'s app `shared` as the files it
/// shares with the consumer's other clients, as a generator of per-`.proto`
/// code would (none does yet): through the cache, which the next generation
/// takes the client from.
fn share(root: &Path, target: &str, shared: &[(&str, &str)]) {
    let out = encore_parser::ParseSession::seed(root.to_path_buf()).output();
    let (consumer, target) = out
        .service_clients
        .iter()
        .flat_map(|c| c.clients.iter().map(move |t| (c, t)))
        .find(|(_, t)| t.surface.service == target)
        .expect("a client of the target");
    let go_gen = consumer.go_gen_import_path.as_deref();
    let mut problems = Problems::default();
    let client = target_client(
        target,
        ServiceLang::Go,
        go_gen,
        &encore_clientgen::plugin::NoPlugins,
        &mut problems,
    )
    .expect("a client");
    assert!(problems.diagnostics.is_empty());
    let client = Client {
        shared: shared
            .iter()
            .map(|(path, contents)| GeneratedFile {
                path: path.to_string(),
                contents: contents.to_string(),
            })
            .collect(),
        ..(*client).clone()
    };
    cache().lock().unwrap().clients.insert(
        client_key(ServiceLang::Go, go_gen, &target.surface),
        Some(Arc::new(client)),
    );
}

const MONEY: &str = "protos/shop/common/v1/money.pb.go";

fn sync(root: &Path) -> super::super::SyncReport {
    let (out, generated) = clean(root);
    super::super::sync(&out, &generated)
}

#[test]
fn a_file_two_clients_share_alike_is_written_once() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_sharing_fixture(root, ["ledger", "billing"]);
    share(root, "ledger", &[(MONEY, "package v1 // money\n")]);
    share(root, "billing", &[(MONEY, "package v1 // money\n")]);

    let (_, generated) = clean(root);
    let worker = &generated.services["worker"];
    assert_eq!(worker.len(), 2, "both clients are the consumer's");
    let report = sync(root);
    assert_eq!(report.warnings, Vec::<String>::new());

    // At its path under encore_gen, beside the clients' own files.
    let base = root.join("worker/encore_gen");
    assert_eq!(
        std::fs::read_to_string(base.join(MONEY)).unwrap(),
        "package v1 // money\n"
    );
    assert!(base.join("clients/ledgeropenapi/ledgeropenapi.go").exists());
    assert!(
        base.join("clients/billingopenapi/billingopenapi.go")
            .exists()
    );
    let report = sync(root);
    assert_eq!((report.written, report.removed), (0, 0));
}

#[test]
fn a_file_two_clients_share_unalike_is_a_problem_and_keeps_the_last_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_sharing_fixture(root, ["payroll", "payouts"]);
    share(root, "payroll", &[(MONEY, "package v1 // money\n")]);
    share(root, "payouts", &[(MONEY, "package v1 // money\n")]);
    sync(root);

    share(root, "payouts", &[(MONEY, "package v1 // other money\n")]);
    let (codes, rendered) = problems(root);
    assert_eq!(codes, [ErrorCode::ClientGenFailed]);
    let msg = &rendered[0];
    assert!(
        msg.contains("\"payroll\"") && msg.contains("\"payouts\"") && msg.contains(MONEY),
        "{msg}"
    );
    // At the consumer's config, whose list puts them together.
    assert!(msg.contains(&native("worker/encore.service.json")), "{msg}");
    // The parse is not clean, so nothing is synced: the last good file stays.
    assert_eq!(
        std::fs::read_to_string(root.join("worker/encore_gen").join(MONEY)).unwrap(),
        "package v1 // money\n"
    );
}

#[test]
fn a_shared_file_at_a_client_s_own_path_is_a_problem() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_sharing_fixture(root, ["refunds", "rebates"]);
    share(
        root,
        "rebates",
        &[("clients/refundsopenapi/refundsopenapi.go", "package x\n")],
    );
    let (codes, rendered) = problems(root);
    assert_eq!(codes, [ErrorCode::ClientGenFailed]);
    let msg = &rendered[0];
    assert!(
        msg.contains("\"refunds\"")
            && msg.contains("\"rebates\"")
            && msg.contains("refundsopenapi.go"),
        "{msg}"
    );
}

#[test]
fn a_shared_file_no_client_gives_any_more_is_removed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_sharing_fixture(root, ["tills", "taxes"]);
    share(root, "tills", &[(MONEY, "package v1 // money\n")]);
    share(root, "taxes", &[(MONEY, "package v1 // money\n")]);
    sync(root);
    let base = root.join("worker/encore_gen");
    assert!(base.join(MONEY).exists());

    // While one client gives it, it stays.
    share(root, "tills", &[]);
    let report = sync(root);
    assert_eq!((report.written, report.removed), (0, 0));
    assert!(base.join(MONEY).exists());

    // Then it goes, with the directories it was in.
    share(root, "taxes", &[]);
    let report = sync(root);
    assert_eq!(report.warnings, Vec::<String>::new());
    assert_eq!(report.removed, 1);
    assert!(!base.join("protos").exists());
    assert!(base.join("clients/tillsopenapi/tillsopenapi.go").exists());
}

/// The client of a service's framework endpoints is named `api`, which an
/// entry of its `api` cannot also be.
#[test]
fn framework_endpoints_are_a_client_named_api() {
    let app = |name: &str| {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "encore.app.json", r#"{ "id": "test-app" }"#);
        write(
            root,
            "users/encore.service.json",
            &format!(
                r#"{{ "name": "users", "lang": "typescript", "type": "encore-api", "api": {{
                    "specs": [{{"type": "openapi", "name": "{name}", "spec": "./openapi.yaml"}}] }} }}"#
            ),
        );
        write(root, "users/openapi.yaml", USERS_OPENAPI);
        write(
            root,
            "users/index.ts",
            r#"
import { api, Service } from "@encore.dev/framework";
export default new Service("users");
export const ping = api({ method: "GET", path: "/ping" }, async (): Promise<void> => {});
"#,
        );
        write(
            root,
            "web/encore.service.json",
            r#"{ "name": "web", "lang": "typescript", "clients": ["users"] }"#,
        );
        dir
    };
    let dir = app("other");
    let (_, generated) = clean(dir.path());
    assert_eq!(
        paths(&generated, "web"),
        ["users/api.ts", "users/index.ts", "users/other.ts"]
    );

    let dir = app("api");
    let (codes, rendered) = problems(dir.path());
    assert_eq!(codes, [ErrorCode::ClientGenFailed], "{rendered:#?}");
    assert!(
        rendered[0].contains("its API Framework endpoints")
            && rendered[0].contains("both write to users/api.ts"),
        "{rendered:#?}"
    );
}

#[test]
fn graphql_consumers_get_their_own_operations_and_execute() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "encore.app.json", r#"{ "id": "test-app" }"#);
    write(
        root,
        "catalog/encore.service.json",
        r#"{ "name": "catalog", "lang": "typescript", "api": { "specs": [{ "type": "graphql", "schema": "./schema.graphql", "path": "/graphql" }] } }"#,
    );
    write(
        root,
        "catalog/schema.graphql",
        r#"
type Query {
    item(id: ID!): Item
    items: [Item!]!
}
type Item {
    id: ID!
    name: String!
}
"#,
    );

    // Consumer 1: glob query file with GetItem.
    write(
        root,
        "web/encore.service.json",
        r#"{ "name": "web", "lang": "typescript", "clients": [{ "service": "catalog", "graphql": "./queries/**/*.graphql" }] }"#,
    );
    write(
        root,
        "web/queries/items/get.graphql",
        "query GetItem($id: ID!) { item(id: $id) { id name } }\n",
    );

    // Consumer 2: single query file with ListItems (same language as web to test Run memoization).
    write(
        root,
        "admin/encore.service.json",
        r#"{ "name": "admin", "lang": "typescript", "clients": [{ "service": "catalog", "graphql": "./ops.graphql" }] }"#,
    );
    write(
        root,
        "admin/ops.graphql",
        "query ListItems { items { id } }\n",
    );

    // Consumer 3: plain string client gets execute-only GraphQL client.
    write(
        root,
        "worker/encore.service.json",
        r#"{ "name": "worker", "lang": "typescript", "clients": ["catalog"] }"#,
    );

    let (_, generated) = clean(root);
    let file_of = |svc: &str| {
        generated.services[svc]
            .iter()
            .flat_map(|c| &c.files)
            .find(|f| f.path == "catalog/graphql.ts")
            .expect("catalog/graphql.ts")
            .contents
            .clone()
    };

    let web = file_of("web");
    assert!(web.contains("export function getItem("), "{web}");
    assert!(web.contains("export function execute<"), "{web}");
    assert!(!web.contains("listItems"), "{web}");

    let admin = file_of("admin");
    assert!(admin.contains("export function listItems("), "{admin}");
    assert!(admin.contains("export function execute<"), "{admin}");
    assert!(!admin.contains("getItem"), "{admin}");

    let worker = file_of("worker");
    assert!(worker.contains("export function execute<"), "{worker}");
    assert!(!worker.contains("getItem"), "{worker}");
    assert!(!worker.contains("listItems"), "{worker}");
}
