//! End-to-end tests for declared API specs (`encore.service.json`'s `api`) and
//! service dependencies: two-pass discovery, spec parsing, endpoint
//! extraction, validation, and meta-proto conversion, over a real on-disk app
//! tree (spec existence checks read the filesystem).

use std::fs;
use std::path::Path;

use std::collections::BTreeMap;

use encore_parser::ir::{EndpointEncoding, ErrorCode, ExtractedEndpoint, PathSegment};
use encore_parser::session::ParseSession;
use encore_parser::{AppMetadata, AppProto, apipb, app_metadata_to_proto, metapb};

/// Writes `contents` at `root/rel`, creating parent dirs.
fn write(root: &Path, rel: &str, contents: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

/// Declares the gateway `api`, which the fixtures' expose rules name: an app
/// has no gateway it doesn't declare, and no default one.
fn write_api_gateway(root: &Path) {
    write(root, "gateway/encore.gateway.json", r#"{ "name": "api" }"#);
}

const USERS_OPENAPI: &str = r#"
openapi: 3.0.3
info: { title: Users API, version: "1.0.0" }
paths:
  /users/{id}:
    get:
      operationId: getUser
      summary: Fetch a user.
      tags: [users]
      responses: { "200": { description: ok } }
  /users:
    post:
      operationId: createUser
      responses: { "201": { description: created } }
"#;

const USERS_GRAPHQL: &str = "type Query {\n  user(id: ID!): String\n}\n";

const BILLING_PROTO: &str = r#"
syntax = "proto3";
package billing.v1;

import "money/money.proto";

service BillingService {
  // Charges an amount.
  rpc Charge(ChargeRequest) returns (ChargeResponse);
}

message ChargeRequest { money.Money amount = 1; }
message ChargeResponse { string id = 1; }
"#;

const MONEY_PROTO: &str = r#"
syntax = "proto3";
package money;
message Money { int64 units = 1; string currency = 2; }
"#;

/// Builds the full fixture app: `users` exposes OpenAPI + GraphQL, `billing`
/// exposes gRPC (importing from an app-level include root) and depends on
/// `users`.
fn write_fixture(root: &Path) {
    write(
        root,
        "encore.app.json",
        r#"{ "id": "test-app", "api": { "protos": ["proto"] } }"#,
    );
    write_api_gateway(root);
    write(root, "proto/money/money.proto", MONEY_PROTO);
    write(
        root,
        "users/encore.service.json",
        r#"{ "name": "users", "lang": "go", "api": {"specs": [{"type": "openapi", "spec": "./openapi.yaml"}, {"type": "graphql", "schema": "schema.graphql"}]} }"#,
    );
    write(root, "users/openapi.yaml", USERS_OPENAPI);
    write(root, "users/schema.graphql", USERS_GRAPHQL);
    write(
        root,
        "billing/encore.service.json",
        r#"{ "name": "billing", "lang": "typescript",
             "api": {"specs": [{"type": "grpc", "protos": "proto"}]},
             "clients": ["users"] }"#,
    );
    write(
        root,
        "billing/proto/billing/v1/billing.proto",
        BILLING_PROTO,
    );
}

fn parse(root: &Path) -> (AppProto, AppMetadata, Vec<encore_parser::ir::Diagnostic>) {
    let out = ParseSession::seed(root.to_path_buf()).output();
    (
        app_metadata_to_proto(
            &out.metadata,
            &out.usage_records,
            &out.service_refs,
            &out.env_vars,
            &out.definitions,
        ),
        out.metadata,
        out.diagnostics,
    )
}

/// A service's extracted endpoints (across all its specs), keyed by name.
fn endpoints<'a>(md: &'a AppMetadata, service: &str) -> BTreeMap<&'a str, &'a ExtractedEndpoint> {
    md.service_apis
        .iter()
        .filter(|a| a.service == service)
        .flat_map(|a| &a.specs)
        .flat_map(|s| &s.endpoints)
        .map(|e| (e.name.as_str(), e))
        .collect()
}

#[test]
fn full_app_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    write_fixture(dir.path());
    let (proto, md, diagnostics) = parse(dir.path());
    assert!(
        diagnostics.is_empty(),
        "unexpected diagnostics: {diagnostics:#?}"
    );

    let r = proto.data.resources.expect("resources");

    // --- users: OpenAPI + GraphQL ---
    let users = &r.services["users"];
    assert_eq!(users.api_specs.len(), 2);
    let apipb::api_spec::Spec::Openapi(openapi) =
        users.api_specs[0].spec.as_ref().expect("openapi spec")
    else {
        panic!("api_specs[0] should be openapi");
    };
    let apipb::api_spec::Spec::Graphql(graphql) =
        users.api_specs[1].spec.as_ref().expect("graphql spec")
    else {
        panic!("api_specs[1] should be graphql");
    };
    // GraphQL declaration config: defaulted path and name.
    assert_eq!(graphql.path, "/graphql");
    assert_eq!(graphql.name, "graphql");

    // users endpoints: two OpenAPI operations + the GraphQL mount. They are
    // extracted into the metadata, but meta v2 has no place for them (yet).
    let users_eps = endpoints(&md, "users");
    assert_eq!(users_eps.len(), 3);
    let get_user = users_eps["getUser"];
    assert_eq!(get_user.spec_index, 0);
    assert_eq!(get_user.doc.as_deref(), Some("Fetch a user."));
    assert_eq!(get_user.tags, vec!["users"]);
    match &get_user.encoding {
        EndpointEncoding::RawHttp { methods, path } => {
            assert_eq!(methods, &vec!["GET"]);
            assert_eq!(
                path.segments,
                vec![
                    PathSegment::Literal("users".into()),
                    PathSegment::Param("id".into())
                ]
            );
        }
        other => panic!("getUser should be raw_http, got {other:?}"),
    }
    let gql_ep = users_eps["graphql"];
    assert_eq!(gql_ep.spec_index, 1);
    assert!(matches!(gql_ep.encoding, EndpointEncoding::GraphQl { .. }));

    // --- billing: gRPC + dependency ---
    let billing = &r.services["billing"];
    let usage = billing
        .def
        .as_ref()
        .unwrap()
        .resource_usage
        .as_ref()
        .unwrap();
    assert_eq!(
        usage
            .services
            .iter()
            .map(|u| u.service.as_str())
            .collect::<Vec<_>>(),
        vec!["users"]
    );
    use metapb::service_usage::operation::Type;
    assert!(matches!(
        usage.services[0].records[0].operations[0].r#type,
        Some(Type::ServiceClient(_))
    ));
    let apipb::api_spec::Spec::Grpc(grpc) = billing.api_specs[0].spec.as_ref().expect("grpc spec")
    else {
        panic!("billing api_specs[0] should be grpc");
    };
    // Exposure resolved: only the gRPC service defined in billing's own dir.
    assert_eq!(grpc.services, vec!["billing.v1.BillingService"]);
    let charge = endpoints(&md, "billing")["billing.v1.BillingService.Charge"];
    assert_eq!(charge.doc.as_deref(), Some("Charges an amount."));
    match &charge.encoding {
        EndpointEncoding::Grpc {
            path,
            request_type,
            response_type,
            stream_in,
            stream_out,
        } => {
            assert_eq!(path, "/billing.v1.BillingService/Charge");
            assert_eq!(request_type, "billing.v1.ChargeRequest");
            assert_eq!(response_type, "billing.v1.ChargeResponse");
            assert!(!stream_in && !stream_out);
        }
        other => panic!("Charge should be grpc, got {other:?}"),
    }

    // --- TypeSet: lossless content, one entry per spec ---
    let repo = &proto.repo;
    let ts = repo.type_set.as_ref().expect("type set");

    let stored_openapi = &ts.openapi[openapi.index as usize];
    // Canonical JSON: sorted keys, YAML normalized away.
    assert!(stored_openapi.spec.starts_with(r#"{"info":"#));
    assert!(stored_openapi.spec.contains(r#""openapi":"3.0.3""#));

    let stored_graphql = &ts.graphql[graphql.index as usize];
    // SDL is stored verbatim.
    assert_eq!(stored_graphql.schema, USERS_GRAPHQL);

    let stored_protos = &ts.protos[grpc.index as usize];
    let fds = stored_protos
        .files
        .as_ref()
        .expect("descriptor set")
        .decode()
        .expect("decodes");
    let names: Vec<&str> = fds
        .file
        .iter()
        .map(|f| f.name.as_deref().unwrap())
        .collect();
    // The compiled set includes the entry's file and the include-root import.
    assert!(names.contains(&"billing/v1/billing.proto"), "{names:?}");
    assert!(names.contains(&"money/money.proto"), "{names:?}");

    // Spec files resolve through the repo's path index.
    let index = repo.source_index.as_ref().expect("source index");
    let resolved =
        encore_parser::source_index::resolve(index, stored_openapi.file.as_ref().unwrap())
            .expect("openapi file path");
    assert!(resolved.ends_with("users/openapi.yaml"), "{resolved:?}");
}

/// Collects the error codes of an app's diagnostics.
fn codes(root: &Path) -> Vec<(ErrorCode, String)> {
    let out = ParseSession::seed(root.to_path_buf()).output();
    out.diagnostics
        .into_iter()
        .map(|d| (d.code, d.message))
        .collect()
}

/// The `shop` service of the exposure tests: an OpenAPI document, a GraphQL
/// entry and a gRPC service, routed by the expose rules `expose`.
fn write_shop(root: &Path, expose: &str) {
    write(
        root,
        "shop/encore.service.json",
        &format!(
            r#"{{ "name": "shop", "lang": "typescript", "api": {{"specs": [{{"type": "openapi", "spec": "./openapi.yaml"}}, {{"type": "graphql", "schema": "schema.graphql"}}, {{"type": "grpc", "protos": "proto"}}], "expose": {expose}}} }}"#
        ),
    );
    write(
        root,
        "shop/openapi.yaml",
        r#"
openapi: 3.0.3
paths:
  /products:
    get: { operationId: listProducts, responses: {} }
    post:
      operationId: createProduct
      responses: {}
  /internal/reindex:
    post:
      operationId: reindex
      responses: {}
"#,
    );
    write(
        root,
        "shop/schema.graphql",
        "type Query { product(id: ID!): String }\n",
    );
    write(
        root,
        "shop/proto/shop/v1/shop.proto",
        r#"
syntax = "proto3";
package shop.v1;

message Empty {}

service ProductService {
  rpc List(Empty) returns (Empty);
  rpc Reset(Empty) returns (Empty);
}
"#,
    );
}

/// `api.expose` rules expose what they route: a `path` rule
/// per OpenAPI path (every method of it), the GraphQL entry's path, and a
/// `grpc` rule naming the method.
#[test]
fn expose_rules_expose_what_they_route() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "encore.app.json", r#"{ "id": "test-app" }"#);
    write_api_gateway(root);
    write_shop(
        root,
        r#"[{"gateway": "api", "path": "/products"}, {"gateway": "api", "path": "/graphql"}, {"gateway": "api", "grpc": ["shop.v1.ProductService.List"]}]"#,
    );

    let (proto, md, diagnostics) = parse(root);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let shop = endpoints(&md, "shop");
    let exposed = |name: &str| -> Vec<String> { shop[name].exposed_on.clone() };
    assert_eq!(exposed("listProducts"), vec!["api"]);
    // A path rule routes every method: `POST /products` is exposed with
    // `GET`, where a mark once told them apart.
    assert_eq!(exposed("createProduct"), vec!["api"]);
    assert!(exposed("reindex").is_empty());
    assert_eq!(exposed("graphql"), vec!["api"]);
    assert_eq!(exposed("shop.v1.ProductService.List"), vec!["api"]);
    assert!(exposed("shop.v1.ProductService.Reset").is_empty());

    // The proto records exposure as the gateway's routes, by path; every
    // method of each is routed.
    let r = proto.data.resources.expect("resources");
    let routes: Vec<(&str, &str, &str)> = r.gateways["api"]
        .routes
        .iter()
        .map(|r| {
            assert!(r.methods.is_empty(), "{r:?}");
            (r.path.as_str(), r.service.as_str(), r.service_path.as_str())
        })
        .collect();
    assert_eq!(
        routes,
        [
            ("/graphql", "shop", ""),
            ("/products", "shop", ""),
            ("/shop.v1.ProductService/List", "shop", ""),
        ]
    );
}

/// A rule naming a gateway the app doesn't declare is `ENC0022`, once per
/// rule, saying which gateways there are; nothing is routed.
#[test]
fn an_expose_rule_naming_an_unknown_gateway_is_diagnosed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "encore.app.json", r#"{ "id": "test-app" }"#);
    write_api_gateway(root);
    write(
        root,
        "shop/encore.service.json",
        r#"{ "name": "shop", "lang": "typescript", "api": {"specs": [{"type": "openapi", "spec": "./openapi.yaml"}], "expose": [{"gateway": "admin", "path": "/a"}, {"gateway": "admin", "path": "/b"}]} }"#,
    );
    write(
        root,
        "shop/openapi.yaml",
        r#"
openapi: 3.0.3
paths:
  /a:
    get: { operationId: getA, responses: {} }
  /b:
    get: { operationId: getB, responses: {} }
"#,
    );
    let (_, md, diagnostics) = parse(root);
    let unknown: Vec<&str> = diagnostics
        .iter()
        .filter(|d| d.code == ErrorCode::UnknownGateway)
        .map(|d| d.message.as_str())
        .collect();
    assert_eq!(unknown.len(), 2, "{diagnostics:#?}");
    assert_eq!(diagnostics.len(), 2, "{diagnostics:#?}");
    for message in &unknown {
        assert!(message.contains("unknown gateway \"admin\""), "{message}");
        assert!(message.contains("\"api\""), "lists the gateways: {message}");
    }
    assert!(md.gateway_routes.is_empty(), "{:?}", md.gateway_routes);
    assert!(
        endpoints(&md, "shop")
            .values()
            .all(|e| e.exposed_on.is_empty())
    );
}

/// An app whose `shop` service exposes one endpoint of every kind on
/// `gateway`, with `gateways` declaring the app's gateways and a frontend
/// consuming `consumed`.
fn write_exposure_fixture(root: &Path, gateway: &str, gateways: &[(&str, &str)], consumed: &str) {
    write(root, "encore.app.json", r#"{ "id": "test-app" }"#);
    write(
        root,
        "shop/encore.service.json",
        &format!(
            r#"{{ "name": "shop", "lang": "typescript", "api": {{"specs": [{{"type": "openapi", "spec": "./openapi.yaml"}}, {{"type": "graphql", "schema": "schema.graphql"}}, {{"type": "grpc", "protos": "proto"}}, {{"type": "http", "prefix": "/files"}}], "expose": [{{"gateway": "{gateway}", "path": "/products"}}, {{"gateway": "{gateway}", "path": "/graphql"}}, {{"gateway": "{gateway}", "grpc": ["shop.v1.ProductService"]}}, {{"gateway": "{gateway}", "path": "/files"}}, {{"gateway": "{gateway}", "path": "/files/{{*rest}}"}}]}} }}"#
        ),
    );
    write(
        root,
        "shop/openapi.yaml",
        r#"
openapi: 3.0.3
paths:
  /products:
    get: { operationId: listProducts, responses: {} }
  /internal:
    post: { operationId: internal, responses: {} }
"#,
    );
    write(
        root,
        "shop/schema.graphql",
        "type Query { product(id: ID!): String }\n",
    );
    write(
        root,
        "shop/proto/shop/v1/shop.proto",
        r#"
syntax = "proto3";
package shop.v1;

message Empty {}

service ProductService {
  rpc List(Empty) returns (Empty);
}
"#,
    );
    for (path, config) in gateways {
        write(root, path, config);
    }
    write(
        root,
        "web/encore.frontend.json",
        &format!(r#"{{ "name": "web", "lang": "typescript", "gateways": ["{consumed}"] }}"#),
    );
}

/// Expose rules put endpoints on the gateway they name, a stock one beside
/// another or one a service hosts: they land in its routes, its meta.v2
/// routes and its client, and on no other gateway. There is no default
/// gateway: `sole_gateway()` is the app's only one, when it has one.
#[test]
fn expose_rules_put_endpoints_on_the_gateway_they_name() {
    /// The gateway exposed on, the app's gateway files, and its sole gateway.
    type Case<'a> = (&'a str, &'a [(&'a str, &'a str)], Option<&'a str>);
    let cases: [Case; 2] = [
        // A stock gateway, beside another.
        (
            "public",
            &[
                (
                    "gateways/public/encore.gateway.json",
                    r#"{ "name": "public" }"#,
                ),
                (
                    "gateways/admin/encore.gateway.json",
                    r#"{ "name": "admin" }"#,
                ),
            ],
            None,
        ),
        // The app's one gateway, which a service hosts.
        (
            "edge",
            &[(
                "edge/encore.service.json",
                r#"{ "name": "edge", "lang": "typescript", "gateway": {} }"#,
            )],
            Some("edge"),
        ),
    ];
    for (gateway, gateways, sole) in cases {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write_exposure_fixture(root, gateway, gateways, gateway);
        let out = ParseSession::seed(root.to_path_buf()).output();
        assert!(
            out.diagnostics.is_empty(),
            "{gateway}: {:#?}",
            out.diagnostics
        );
        assert_eq!(out.metadata.sole_gateway(), sole, "{gateway}");

        let shop = endpoints(&out.metadata, "shop");
        for name in [
            "listProducts",
            "graphql",
            "shop.v1.ProductService.List",
            "files",
        ] {
            assert_eq!(shop[name].exposed_on, vec![gateway], "{gateway}: {name}");
        }
        assert!(shop["internal"].exposed_on.is_empty());

        // The routes the metadata resolves for the gateway, and records in
        // meta.v2, by path.
        let want = [
            "/files",
            "/files/{*rest}",
            "/graphql",
            "/products",
            "/shop.v1.ProductService/List",
        ];
        let routes: Vec<&str> = out
            .metadata
            .routes_of(gateway)
            .map(|r| r.src.as_str())
            .collect();
        assert_eq!(routes, want, "{gateway}: routes");
        assert!(
            out.metadata
                .routes_of(gateway)
                .all(|r| r.service == "shop" && r.src == r.dst)
        );
        let proto = app_metadata_to_proto(
            &out.metadata,
            &out.usage_records,
            &out.service_refs,
            &out.env_vars,
            &out.definitions,
        );
        let r = proto.data.resources.expect("resources");
        let paths: Vec<&str> = r.gateways[gateway]
            .routes
            .iter()
            .map(|r| r.path.as_str())
            .collect();
        assert_eq!(paths, want, "{gateway}: metadata routes");
        #[allow(deprecated)]
        let default = r.gateways[gateway].default;
        assert!(!default, "meta.v2 `default` is never set");
        // Not "all gateways": the other one gets nothing.
        if let Some(admin) = r.gateways.get("admin") {
            assert!(admin.routes.is_empty(), "{gateway}: {admin:?}");
        }
        assert_eq!(out.metadata.routes_of("admin").count(), 0);

        // The gateway's client is generated from what it exposes.
        let web = out
            .gateway_clients
            .iter()
            .find(|c| c.frontend == "web")
            .expect("web's gateway clients");
        let client = &web.gateways[0];
        assert_eq!(client.gateway, gateway);
        let services: Vec<&str> = client
            .services
            .iter()
            .map(|s| s.surface.service.as_str())
            .collect();
        assert_eq!(services, ["shop"], "{gateway}: {client:?}");
    }
}

/// A rule names its gateway: with no default gateway, one that names none
/// is refused, saying so.
#[test]
fn an_expose_rule_must_name_its_gateway() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "encore.app.json", r#"{ "id": "test-app" }"#);
    write_api_gateway(root);
    write(
        root,
        "shop/encore.service.json",
        r#"{ "name": "shop", "lang": "typescript", "api": {"specs": [{"type": "http", "prefix": "/files"}], "expose": [{"path": "/files"}]} }"#,
    );
    let (proto, md, diagnostics) = parse(root);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    let message = &diagnostics[0].message;
    assert!(
        message.contains("\"api\".\"expose\"[0]: an expose rule must name its \"gateway\": there is no default gateway"),
        "{message}"
    );
    assert!(md.gateway_routes.is_empty());
    let r = proto.data.resources.expect("resources");
    assert!(r.gateways.values().all(|g| g.routes.is_empty()));
}

/// A gateway is no longer the app's default: `default` is refused on a
/// stock gateway and on a service's `gateway` section, and the app's only
/// gateway is its sole one, unmarked.
#[test]
fn a_gateway_s_default_flag_is_refused() {
    for (path, config) in [
        (
            "gateway/encore.gateway.json",
            r#"{ "name": "api", "default": true }"#,
        ),
        (
            "edge/encore.service.json",
            r#"{ "name": "api", "lang": "typescript", "gateway": { "default": true } }"#,
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "encore.app.json", r#"{ "id": "test-app" }"#);
        write(root, path, config);
        let (_, _, diagnostics) = parse(root);
        assert_eq!(diagnostics.len(), 1, "{path}: {diagnostics:#?}");
        assert!(
            diagnostics[0]
                .message
                .contains("\"default\" on a gateway is no longer supported"),
            "{path}: {}",
            diagnostics[0].message
        );
    }
}

/// An app that declares no gateway has none: Encore adds no default of its
/// own, so a rule naming one is `ENC0022`, saying the app declares none.
#[test]
fn an_expose_rule_in_an_app_without_gateways_is_diagnosed() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_exposure_fixture(root, "api", &[], "api");
    let (proto, md, diagnostics) = parse(root);
    let diags: Vec<(ErrorCode, &str)> = diagnostics
        .iter()
        .map(|d| (d.code, d.message.as_str()))
        .collect();
    // One per rule, and one for the frontend naming "api".
    assert_eq!(diags.len(), 6, "{diags:#?}");
    assert!(
        diags
            .iter()
            .all(|(code, m)| *code == ErrorCode::UnknownGateway
                && m.contains("declares no gateways")),
        "{diags:#?}"
    );

    let shop = endpoints(&md, "shop");
    assert!(shop["listProducts"].exposed_on.is_empty());
    assert_eq!(md.sole_gateway(), None);
    let r = proto.data.resources.expect("resources");
    assert!(r.gateways.is_empty(), "{:?}", r.gateways);
}

/// A spec entry no longer says where it is exposed: its `expose` is refused,
/// pointing at `api.expose`.
#[test]
fn a_spec_entry_s_expose_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "encore.app.json", r#"{ "id": "test-app" }"#);
    write_api_gateway(root);
    write(
        root,
        "shop/encore.service.json",
        r#"{ "name": "shop", "lang": "typescript", "api": {"specs": [{"type": "graphql", "schema": "schema.graphql", "expose": ["api"]}]} }"#,
    );
    write(root, "shop/schema.graphql", "type Query { a: String }\n");
    let diags = codes(root);
    assert_eq!(diags.len(), 1, "{diags:#?}");
    assert!(
        diags[0]
            .1
            .contains("\"api\".\"specs\"[0]: \"expose\" is no longer supported on spec entries"),
        "{diags:?}"
    );
}

#[test]
fn missing_spec_files_are_diagnosed() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "users/encore.service.json",
        r#"{ "name": "users", "lang": "go", "api": {"specs": [{"type": "openapi", "spec": "missing.yaml"}, {"type": "graphql", "schema": "missing.graphql"}, {"type": "grpc", "protos": "no-such-dir"}]} }"#,
    );
    let diags = codes(dir.path());
    assert_eq!(diags.len(), 3, "{diags:#?}");
    assert!(
        diags
            .iter()
            .all(|(c, _)| *c == ErrorCode::MissingApiSpecFile)
    );
    assert!(diags[0].1.contains("\"api\".\"specs\"[0].spec"));
    assert!(diags[2].1.contains("protos directory"));

    // An existing protos dir without any .proto files is also an error.
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "users/encore.service.json",
        r#"{ "name": "users", "lang": "go", "api": {"specs": [{"type": "grpc", "protos": "proto"}]} }"#,
    );
    fs::create_dir_all(dir.path().join("users/proto")).unwrap();
    let diags = codes(dir.path());
    assert_eq!(diags.len(), 1, "{diags:#?}");
    assert!(diags[0].1.contains("no .proto files"));
}

#[test]
fn spec_content_problems_are_diagnosed() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "users/encore.service.json",
        r#"{ "name": "users", "lang": "go", "api": {"specs": [{"type": "openapi", "spec": "openapi.yaml"}, {"type": "graphql", "schema": "schema.graphql"}]} }"#,
    );
    // Missing operationId; executable GraphQL document.
    write(
        dir.path(),
        "users/openapi.yaml",
        "openapi: 3.0.0\npaths:\n  /a:\n    get: { responses: {} }\n",
    );
    write(
        dir.path(),
        "users/schema.graphql",
        "query Q { me { id } }\n",
    );

    let diags = codes(dir.path());
    assert_eq!(diags.len(), 2, "{diags:#?}");
    assert!(diags.iter().all(|(c, _)| *c == ErrorCode::InvalidApiSpec));
    assert!(diags[0].1.contains("missing operationId"));
    assert!(diags[1].1.contains("executable operation definition"));
}

#[test]
fn duplicate_endpoint_names_are_diagnosed() {
    let dir = tempfile::tempdir().unwrap();
    // The OpenAPI operationId collides with the GraphQL entry's default name.
    write(
        dir.path(),
        "users/encore.service.json",
        r#"{ "name": "users", "lang": "go", "api": {"specs": [{"type": "openapi", "spec": "openapi.yaml"}, {"type": "graphql", "schema": "schema.graphql"}]} }"#,
    );
    write(
        dir.path(),
        "users/openapi.yaml",
        "openapi: 3.0.0\npaths:\n  /gql:\n    post: { operationId: graphql, responses: {} }\n",
    );
    write(
        dir.path(),
        "users/schema.graphql",
        "type Query { ok: Boolean }\n",
    );

    let diags = codes(dir.path());
    assert_eq!(diags.len(), 1, "{diags:#?}");
    assert_eq!(diags[0].0, ErrorCode::DuplicateEndpoint);
    assert!(diags[0].1.contains("\"graphql\""));
    assert!(
        diags[0]
            .1
            .contains("\"api\".\"specs\"[0] and \"api\".\"specs\"[1]")
    );
}

#[test]
fn route_conflicts_are_diagnosed_across_specs() {
    let dir = tempfile::tempdir().unwrap();
    // An OpenAPI operation on POST /graphql conflicts with the GraphQL mount;
    // /users/{id} vs /users/{name} conflict within the OpenAPI spec itself.
    write(
        dir.path(),
        "users/encore.service.json",
        r#"{ "name": "users", "lang": "go", "api": {"specs": [{"type": "openapi", "spec": "openapi.yaml"}, {"type": "graphql", "schema": "schema.graphql"}]} }"#,
    );
    write(
        dir.path(),
        "users/openapi.yaml",
        r#"
openapi: 3.0.0
paths:
  /graphql:
    post: { operationId: postGraphql, responses: {} }
  /users/{id}:
    get: { operationId: byId, responses: {} }
  /users/{name}:
    get: { operationId: byName, responses: {} }
"#,
    );
    write(
        dir.path(),
        "users/schema.graphql",
        "type Query { ok: Boolean }\n",
    );

    let diags = codes(dir.path());
    let conflicts: Vec<&String> = diags
        .iter()
        .filter(|(c, _)| *c == ErrorCode::ConflictingRoutes)
        .map(|(_, m)| m)
        .collect();
    assert_eq!(conflicts.len(), 2, "{diags:#?}");
    assert!(
        conflicts
            .iter()
            .any(|m| m.contains("byId") && m.contains("byName"))
    );
    assert!(
        conflicts
            .iter()
            .any(|m| m.contains("postGraphql") && m.contains("graphql"))
    );
}

#[test]
fn routes_under_the_gateways_own_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "users/encore.service.json",
        r#"{ "name": "users", "lang": "go", "api": {"specs": [{"type": "openapi", "spec": "openapi.yaml"}, {"type": "http", "prefix": "/__encore", "name": "internal"}]} }"#,
    );
    // `/__encoreish` is only alike.
    write(
        dir.path(),
        "users/openapi.yaml",
        r#"
openapi: 3.0.0
paths:
  /__encore/pubsub/push/{rid}:
    post: { operationId: push, responses: {} }
  /__encoreish:
    get: { operationId: alike, responses: {} }
"#,
    );

    let diags = codes(dir.path());
    let reserved: Vec<&String> = diags
        .iter()
        .filter(|(c, _)| *c == ErrorCode::ReservedRoute)
        .map(|(_, m)| m)
        .collect();
    assert_eq!(reserved.len(), 2, "{diags:#?}");
    assert!(reserved.iter().any(|m| m.contains("\"push\"")));
    assert!(reserved.iter().any(|m| m.contains("\"internal\"")));
}

/// Writes two services that both declare `GET /shared/{id}`, each exposed
/// by the given `api.expose` rules, and returns the gateway-route-conflict
/// messages.
fn gateway_route_conflicts(a_expose: &str, b_expose: &str) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "encore.app.json", r#"{ "id": "test-app" }"#);
    write_api_gateway(root);
    write(root, "admin/encore.gateway.json", r#"{ "name": "admin" }"#);
    for (svc, expose) in [("alpha", a_expose), ("beta", b_expose)] {
        write(
            root,
            &format!("{svc}/encore.service.json"),
            &format!(
                r#"{{ "name": "{svc}", "lang": "go", "api": {{"specs": [{{"type": "openapi", "spec": "openapi.yaml"}}], "expose": {expose}}} }}"#
            ),
        );
        write(
            root,
            &format!("{svc}/openapi.yaml"),
            &format!(
                r#"
openapi: 3.0.0
paths:
  /shared/{{id}}:
    get:
      operationId: {svc}Get
      responses: {{}}
"#
            ),
        );
    }
    codes(root)
        .into_iter()
        .filter(|(c, _)| *c == ErrorCode::ConflictingGatewayRoutes)
        .map(|(_, m)| m)
        .collect()
}

const SHARED_ON_API: &str = r#"[{"gateway": "api", "path": "/shared/{id}"}]"#;

#[test]
fn two_services_serving_one_route_on_a_gateway_are_diagnosed() {
    // A path on a gateway goes to one place, so one route can belong to
    // exactly one service.
    let conflicts = gateway_route_conflicts(SHARED_ON_API, SHARED_ON_API);
    assert_eq!(conflicts.len(), 1, "{conflicts:#?}");
    let msg = &conflicts[0];
    assert!(
        msg.contains(
            r#"gateway "api" routes "/shared/{id}" to service "alpha" and to service "beta""#
        ),
        "{msg}"
    );
}

/// Writes two exposed services, each with one OpenAPI operation exposed at
/// its own path on `api`, and returns the gateway-route-conflict messages.
fn gateway_conflicts_between(alpha: (&str, &str), beta: (&str, &str)) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "encore.app.json", r#"{ "id": "test-app" }"#);
    write_api_gateway(root);
    for (svc, (method, path)) in [("alpha", alpha), ("beta", beta)] {
        write(
            root,
            &format!("{svc}/encore.service.json"),
            &format!(
                r#"{{ "name": "{svc}", "lang": "go", "api": {{"specs": [{{"type": "openapi", "spec": "openapi.yaml"}}], "expose": [{{"gateway": "api", "path": "{path}"}}]}} }}"#
            ),
        );
        write(
            root,
            &format!("{svc}/openapi.yaml"),
            &format!(
                r#"
openapi: 3.0.0
paths:
  {path}:
    {method}: {{ operationId: {svc}Op, responses: {{}} }}
"#
            ),
        );
    }
    codes(root)
        .into_iter()
        .filter(|(c, _)| *c == ErrorCode::ConflictingGatewayRoutes)
        .map(|(_, m)| m)
        .collect()
}

#[test]
fn parameter_names_do_not_decide_whether_two_routes_conflict() {
    // Paths differing only in a parameter's name are one route, served
    // twice.
    let conflicts = gateway_conflicts_between(("get", "/users/{id}"), ("get", "/users/{userId}"));
    assert_eq!(conflicts.len(), 1, "{conflicts:#?}");
    assert!(
        conflicts[0].contains("to service \"alpha\" and to service \"beta\""),
        "{}",
        conflicts[0]
    );
}

#[test]
fn methods_do_not_separate_routes_on_a_gateway() {
    // Every method of an exposed path is routed: `GET` on one service and
    // `DELETE` on another, both exposed at the path, conflict.
    let conflicts =
        gateway_conflicts_between(("get", "/users/{id}"), ("delete", "/users/{userId}"));
    assert_eq!(conflicts.len(), 1, "{conflicts:#?}");
    let conflicts = gateway_conflicts_between(("get", "/orders"), ("post", "/orders"));
    assert_eq!(conflicts.len(), 1, "{conflicts:#?}");
}

#[test]
fn a_static_route_and_a_parameter_beside_it_coexist() {
    // matchit prefers the static segment: `/users/me` and `/users/{id}`,
    // on different services, are routes of their own.
    let conflicts = gateway_conflicts_between(("get", "/users/me"), ("get", "/users/{id}"));
    assert!(conflicts.is_empty(), "{conflicts:#?}");
}

#[test]
fn the_same_route_on_different_gateways_does_not_conflict() {
    // Each gateway has its own table; neither sees the other's routes.
    let conflicts = gateway_route_conflicts(
        SHARED_ON_API,
        r#"[{"gateway": "admin", "path": "/shared/{id}"}]"#,
    );
    assert!(conflicts.is_empty(), "{conflicts:#?}");
}

#[test]
fn unexposed_routes_cannot_conflict() {
    // Nothing reachable, nothing to disambiguate.
    let conflicts = gateway_route_conflicts("[]", "[]");
    assert!(conflicts.is_empty(), "{conflicts:#?}");
}

#[test]
fn a_within_service_conflict_is_not_reported_twice() {
    // Two endpoints of one service colliding is ENC0015's job; the gateway
    // check must stay quiet rather than double-report it.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "encore.app.json", r#"{ "id": "test-app" }"#);
    write_api_gateway(root);
    write(
        root,
        "users/encore.service.json",
        r#"{ "name": "users", "lang": "go", "api": {"specs": [{"type": "openapi", "spec": "openapi.yaml"}], "expose": [{"gateway": "api", "path": "/users/{id}"}, {"gateway": "api", "path": "/users/{name}"}]} }"#,
    );
    write(
        root,
        "users/openapi.yaml",
        r#"
openapi: 3.0.0
paths:
  /users/{id}:
    get: { operationId: byId, responses: {} }
  /users/{name}:
    get: { operationId: byName, responses: {} }
"#,
    );

    let diags = codes(root);
    let within: Vec<_> = diags
        .iter()
        .filter(|(c, _)| *c == ErrorCode::ConflictingRoutes)
        .collect();
    let across: Vec<_> = diags
        .iter()
        .filter(|(c, _)| *c == ErrorCode::ConflictingGatewayRoutes)
        .collect();
    assert_eq!(
        within.len(),
        1,
        "the per-service check reports it: {diags:#?}"
    );
    assert!(
        across.is_empty(),
        "and the gateway check does not: {across:#?}"
    );
}

#[test]
fn http_passthrough_entries_reach_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "encore.app.json", r#"{ "id": "test-app" }"#);
    write(
        root,
        "sandboxgateway/encore.service.json",
        r#"{
          "name": "sandboxgateway",
          "lang": "go",
          "api": {"specs": [{"type": "http", "prefix": "/llm", "name": "llm"}, {"type": "http", "prefix": "/health", "name": "health", "sensitive": true}], "expose": [{"gateway": "sandbox", "path": "/llm"}, {"gateway": "sandbox", "path": "/llm/{*rest}"}, {"gateway": "sandbox", "path": "/health"}, {"gateway": "sandbox", "path": "/health/{*rest}"}]}
        }"#,
    );
    // The gateway the entries expose on has to exist.
    write(
        root,
        "gateways/sandbox/encore.gateway.json",
        r#"{ "name": "sandbox" }"#,
    );

    let out = ParseSession::seed(root.to_path_buf()).output();
    assert!(out.diagnostics.is_empty(), "{:#?}", out.diagnostics);

    let api = out
        .metadata
        .service_apis
        .iter()
        .find(|a| a.service == "sandboxgateway")
        .expect("service api");
    let endpoints: Vec<_> = api.specs.iter().flat_map(|s| &s.endpoints).collect();
    assert_eq!(endpoints.len(), 2);

    let llm = endpoints.iter().find(|e| e.name == "llm").unwrap();
    assert_eq!(llm.exposed_on, vec!["sandbox"]);
    match &llm.encoding {
        encore_parser::ir::EndpointEncoding::Http { prefix, methods } => {
            assert_eq!(prefix, "/llm");
            // Unnarrowed, so every method is forwarded.
            assert!(methods.contains(&"GET".to_string()));
            assert!(methods.contains(&"POST".to_string()));
        }
        other => panic!("expected an http passthrough encoding, got {other:?}"),
    }

    // There is no document, so the declaration itself carries the subtree.
    let proto = app_metadata_to_proto(
        &out.metadata,
        &out.usage_records,
        &out.service_refs,
        &out.env_vars,
        &out.definitions,
    );
    let r = proto.data.resources.expect("resources");
    let svc = &r.services["sandboxgateway"];
    assert_eq!(svc.api_specs.len(), 2);
    let apipb::api_spec::Spec::Http(llm) = svc.api_specs[0].spec.as_ref().expect("http spec")
    else {
        panic!("api_specs[0] should be http");
    };
    assert_eq!(llm.prefix, "/llm");
    assert_eq!(llm.name, "llm");
    assert!(llm.methods.contains(&"GET".to_string()));
    assert!(llm.methods.contains(&"POST".to_string()));
    let Some(apipb::api_spec::Spec::Http(health)) = svc.api_specs[1].spec.as_ref() else {
        panic!("api_specs[1] should be http");
    };
    assert_eq!(health.prefix, "/health");
    // Nothing goes into the TypeSet for a passthrough, so it stays unset.
    assert!(proto.repo.type_set.is_none());

    // Each subtree is exposed by two rules, its mount point and the
    // catch-all below it; the gateway's routes are by path.
    let paths: Vec<&str> = r.gateways["sandbox"]
        .routes
        .iter()
        .map(|r| r.path.as_str())
        .collect();
    assert_eq!(
        paths,
        ["/health", "/health/{*rest}", "/llm", "/llm/{*rest}"]
    );
    // Passthroughs, one a Sensitive Endpoint by its entry.
    let routes = encore_parser::routes::declared_routes(api);
    let sensitive: Vec<(&str, bool, bool)> = routes
        .iter()
        .map(|r| (r.path.as_str(), sensitive(r), recording(r).is_none()))
        .collect();
    assert_eq!(
        sensitive,
        [
            ("/llm", false, true),
            ("/llm/{*rest}", false, true),
            ("/health", true, false),
            ("/health/{*rest}", true, false),
        ]
    );
}

#[test]
fn grpc_sensitivity_reaches_the_services_routes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "encore.app", r#"{ "id": "test-app" }"#);
    write_api_gateway(root);
    write(
        root,
        "auth/encore.service.json",
        r#"{ "name": "auth", "lang": "go", "api": {"specs": [{"type": "grpc", "protos": "proto"}], "expose": [{"gateway": "api", "grpc": ["auth.v1.Auth"]}]} }"#,
    );
    write(
        root,
        "auth/proto/auth/v1/auth.proto",
        r#"
syntax = "proto3";
package auth.v1;
import "encore/annotations.proto";

message Credentials {
  string user_name = 1;
  string password = 2 [debug_redact = true];
}
message Session { string token = 1 [debug_redact = true]; }

service Auth {
  rpc Login(Credentials) returns (Session);
  rpc Reset(Credentials) returns (Session) { option (encore.sensitive) = true; }
}
"#,
    );

    let (_, md, diagnostics) = parse(root);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let api = md
        .service_apis
        .iter()
        .find(|a| a.service == "auth")
        .expect("auth");
    let routes = encore_parser::routes::declared_routes(api);
    let route = |path: &str| routes.iter().find(|r| r.path == path).expect(path);
    let login = redaction(route("/auth.v1.Auth/Login"));
    use encore_lib::runtimepb::redaction_rules::Rules;
    use encore_lib::runtimepb::{
        FieldPath, FieldPathElement, FieldType, JsonRules, ProtobufRules, RedactionRules,
    };
    // By number in binary, by JSON key or name in proto JSON.
    let rules = |number: i32, query: &str| {
        vec![
            RedactionRules {
                rules: Some(Rules::Protobuf(ProtobufRules {
                    paths: vec![FieldPath {
                        elements: vec![FieldPathElement {
                            field_number: number,
                            field_type: FieldType::String.into(),
                            value_type: None,
                        }],
                    }],
                })),
            },
            RedactionRules {
                rules: Some(Rules::Json(JsonRules {
                    paths: vec![encore_runtimecfg::scrub::fields(&[query])],
                })),
            },
        ]
    };
    assert_eq!(login.request, rules(2, "password"));
    assert_eq!(login.response, rules(1, "token"));
    // A Sensitive Endpoint locates no values: the gateway records none.
    assert!(sensitive(route("/auth.v1.Auth/Reset")));
}

#[test]
fn endpoints_derived_from_metadata_are_the_parses() {
    use prost::Message as _;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "encore.app", r#"{ "id": "test-app" }"#);
    write_api_gateway(root);
    write(
        root,
        "users/encore.service.json",
        r#"{ "name": "users", "lang": "go", "api": {"specs": [{"type": "openapi", "spec": "./openapi.yaml"}, {"type": "graphql", "schema": "schema.graphql", "sensitive": true}, {"type": "http", "prefix": "/hooks", "sensitive": true}, {"type": "http", "prefix": "/internal"}], "expose": [{"gateway": "api", "path": "/users/{id}"}, {"gateway": "api", "path": "/graphql"}, {"gateway": "api", "path": "/hooks"}, {"gateway": "api", "path": "/hooks/{*rest}"}]} }"#,
    );
    write(
        root,
        "users/openapi.yaml",
        r#"
openapi: 3.0.3
info: { title: Users API, version: "1.0.0" }
paths:
  /users/{id}:
    get:
      operationId: getUser
      responses: { "200": { description: ok } }
"#,
    );
    write(root, "users/schema.graphql", USERS_GRAPHQL);
    write(
        root,
        "auth/encore.service.json",
        r#"{ "name": "auth", "lang": "go", "api": {"specs": [{"type": "grpc", "protos": "proto"}], "expose": [{"gateway": "api", "grpc": ["auth.v1.Auth.Login", "auth.v1.Auth.Reset"]}]} }"#,
    );
    write(
        root,
        "auth/proto/auth/v1/auth.proto",
        r#"
syntax = "proto3";
package auth.v1;
import "encore/annotations.proto";

message Credentials {
  string user_name = 1;
  string password = 2 [debug_redact = true];
  map<string, Credentials> delegates = 3;
}
message Session { string token = 1 [debug_redact = true]; }

service Auth {
  rpc Login(Credentials) returns (Session);
  rpc Reset(Credentials) returns (Session) { option (encore.sensitive) = true; }
  rpc Health(Session) returns (Session);
}
"#,
    );

    let (proto, md, diagnostics) = parse(root);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    // Through the metadata's encoding, as a deploy reads it.
    let data = metapb::Data::decode(proto.data.encode_to_vec().as_slice()).unwrap();
    let repo = metapb::RepoInfo::decode(proto.repo.encode_to_vec().as_slice()).unwrap();
    let derived = encore_parser::routes::from_meta(&data, repo.type_set.as_ref());
    assert!(derived.unread.is_empty(), "{:?}", derived.unread);

    for api in &md.service_apis {
        assert_eq!(
            derived.services[&api.service],
            encore_parser::routes::declared_routes(api),
            "{}",
            api.service
        );
    }
    assert_eq!(derived.services.len(), md.service_apis.len());
    // The gateway's routes, as the metadata resolved them.
    let table: Vec<encore_lib::runtimepb::gateway::Route> = md
        .routes_of("api")
        .map(|r| encore_lib::runtimepb::gateway::Route {
            path: r.src.clone(),
            methods: Vec::new(),
            service: r.service.clone(),
            service_path: String::new(),
        })
        .collect();
    assert_eq!(derived.gateways["api"], table);
    assert_eq!(table.len(), 6, "{table:#?}");

    // Every kind is among them, its marks kept.
    let declared = |service: &str, path: &str| {
        derived.services[service]
            .iter()
            .find(|r| r.path == path)
            .expect(path)
            .clone()
    };
    let users = declared("users", "/users/{id}");
    // An OpenAPI operation, nothing marked: nothing to redact.
    assert_eq!(redaction(&users), &Default::default());
    assert!(sensitive(&declared("users", "/graphql")));
    assert!(sensitive(&declared("users", "/hooks")));
    assert!(sensitive(&declared("auth", "/auth.v1.Auth/Reset")));
    assert_eq!(recording(&declared("users", "/internal")), None);
    let login = declared("auth", "/auth.v1.Auth/Login");
    let login = redaction(&login);
    let paths = |listed: &[encore_lib::runtimepb::RedactionRules]| -> Vec<usize> {
        use encore_lib::runtimepb::redaction_rules::Rules;
        listed
            .iter()
            .map(|entry| match &entry.rules {
                Some(Rules::Protobuf(p)) => p.paths.len(),
                Some(Rules::Json(j)) => j.paths.len(),
                other => panic!("{other:?}"),
            })
            .collect()
    };
    assert_eq!(paths(&login.request), [2, 2], "{login:?}");
    assert_eq!(paths(&login.response), [1, 1], "{login:?}");
    // Unexposed, yet declared.
    assert!(!table.iter().any(|r| r.path == "/internal"));
    declared("users", "/internal");
    declared("auth", "/auth.v1.Auth/Health");
}

#[test]
fn proto_field_options_survive_in_the_type_set() {
    use prost::Message as _;
    use protox::prost_reflect::{DescriptorPool, ReflectMessage as _, Value};

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "encore.app", r#"{ "id": "test-app" }"#);
    write_api_gateway(root);
    write(
        root,
        "auth/encore.service.json",
        r#"{ "name": "auth", "lang": "go", "api": {"specs": [{"type": "grpc", "protos": "proto"}]} }"#,
    );
    write(
        root,
        "auth/proto/auth/v1/auth.proto",
        r#"
syntax = "proto3";
package auth.v1;
import "encore/annotations.proto";

message Credentials { string password = 1 [debug_redact = true]; }
message Session { string token = 1; }

service Auth {
  rpc Login(Credentials) returns (Session) { option (encore.sensitive) = true; }
}
"#,
    );

    let (proto, _, diagnostics) = parse(root);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let ts = proto.repo.type_set.as_ref().expect("type set");
    let files = ts.protos[0].files.as_ref().expect("descriptor set");
    // What a reader of the metadata decodes, in any language.
    let pool = DescriptorPool::decode(files.encode_to_vec().as_slice()).expect("descriptor pool");
    let method_options = pool
        .get_service_by_name("auth.v1.Auth")
        .expect("Auth")
        .methods()
        .find(|m| m.name() == "Login")
        .expect("Login")
        .options();
    let sensitive = pool
        .get_extension_by_name("encore.sensitive")
        .expect("encore.sensitive");
    assert_eq!(
        method_options.get_extension(&sensitive).as_ref(),
        &Value::Bool(true),
        "(encore.sensitive) is lost: {method_options:?}"
    );
    let password = pool
        .get_message_by_name("auth.v1.Credentials")
        .expect("Credentials")
        .get_field_by_name("password")
        .expect("password");
    let options = password.options();
    let debug_redact = options
        .descriptor()
        .get_field_by_name("debug_redact")
        .expect("FieldOptions declares debug_redact");
    assert_eq!(
        options.get_field(&debug_redact).as_ref(),
        &Value::Bool(true),
        "debug_redact is lost: {options:?}"
    );
}

#[test]
fn a_route_beneath_a_passthroughs_catch_all_coexists_with_it() {
    // matchit prefers a static route over a catch-all, so a route under a
    // passthrough's prefix, on another service, takes its own requests and
    // the passthrough the rest.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "encore.app.json", r#"{ "id": "test-app" }"#);
    write_api_gateway(root);
    write(
        root,
        "proxy/encore.service.json",
        r#"{ "name": "proxy", "lang": "go", "api": {"specs": [{"type": "http", "prefix": "/llm"}], "expose": [{"gateway": "api", "path": "/llm"}, {"gateway": "api", "path": "/llm/{*rest}"}]} }"#,
    );
    write(
        root,
        "other/encore.service.json",
        r#"{ "name": "other", "lang": "go", "api": {"specs": [{"type": "openapi", "spec": "openapi.yaml"}], "expose": [{"gateway": "api", "path": "/llm/models"}]} }"#,
    );
    write(
        root,
        "other/openapi.yaml",
        r#"
openapi: 3.0.0
paths:
  /llm/models:
    get:
      operationId: listModels
      responses: {}
"#,
    );

    let (_, md, diagnostics) = parse(root);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let routes: Vec<(&str, &str)> = md
        .routes_of("api")
        .map(|r| (r.src.as_str(), r.service.as_str()))
        .collect();
    assert_eq!(
        routes,
        [
            ("/llm/models", "other"),
            ("/llm", "proxy"),
            ("/llm/{*rest}", "proxy"),
        ]
    );
}

#[test]
fn a_passthrough_under_another_coexists_but_one_prefix_is_one_services() {
    // A passthrough at `/other` beside one at `/`: matchit prefers the
    // longer static prefix.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "encore.app.json", r#"{ "id": "test-app" }"#);
    write_api_gateway(root);
    write(
        root,
        "proxy/encore.service.json",
        r#"{ "name": "proxy", "lang": "go", "api": {"specs": [{"type": "http", "prefix": "/", "name": "proxy"}], "expose": [{"gateway": "api", "path": "/{*rest}"}]} }"#,
    );
    write(
        root,
        "other/encore.service.json",
        r#"{ "name": "other", "lang": "go", "api": {"specs": [{"type": "http", "prefix": "/other", "name": "other"}], "expose": [{"gateway": "api", "path": "/other"}, {"gateway": "api", "path": "/other/{*rest}"}]} }"#,
    );
    let diags = codes(root);
    assert!(diags.is_empty(), "{diags:#?}");

    // A second service exposing the same prefix: each of its two routes is
    // one conflict, whatever the methods.
    write(
        root,
        "third/encore.service.json",
        r#"{ "name": "third", "lang": "go", "api": {"specs": [{"type": "http", "prefix": "/other", "name": "third"}], "expose": [{"gateway": "api", "path": "/other"}, {"gateway": "api", "path": "/other/{*rest}"}]} }"#,
    );
    let conflicts: Vec<String> = codes(root)
        .into_iter()
        .filter(|(c, _)| *c == ErrorCode::ConflictingGatewayRoutes)
        .map(|(_, m)| m)
        .collect();
    assert_eq!(conflicts.len(), 2, "{conflicts:#?}");
    assert!(
        conflicts
            .iter()
            .all(|m| m.contains("service \"other\"") && m.contains("service \"third\"")),
        "{conflicts:#?}"
    );
}

#[test]
fn passthroughs_under_different_prefixes_coexist() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "encore.app.json", r#"{ "id": "test-app" }"#);
    write_api_gateway(root);
    write(
        root,
        "gw/encore.service.json",
        r#"{ "name": "gw", "lang": "go", "api": {"specs": [{"type": "http", "prefix": "/llm"}, {"type": "http", "prefix": "/health"}], "expose": [{"gateway": "api", "path": "/llm"}, {"gateway": "api", "path": "/llm/{*rest}"}, {"gateway": "api", "path": "/health"}, {"gateway": "api", "path": "/health/{*rest}"}]} }"#,
    );

    let diags = codes(root);
    assert!(diags.is_empty(), "{diags:#?}");
}

#[test]
fn unknown_dependencies_are_diagnosed() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "billing/encore.service.json",
        r#"{ "name": "billing", "lang": "go", "clients": ["users"] }"#,
    );
    let diags = codes(dir.path());
    assert_eq!(diags.len(), 1, "{diags:#?}");
    assert_eq!(diags[0].0, ErrorCode::UnknownDependency);
    assert!(diags[0].1.contains("\"users\""));
}

/// `encore.app.json` is HuJSON, so comments and trailing commas are valid input —
/// the same dialect the Go CLI reads it in (`pkg/appfile` standardizes with
/// `tailscale/hujson`).
#[test]
fn app_manifest_accepts_comments_and_trailing_commas() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "encore.app.json",
        "{\n  // Where the protos live.\n  \"api\": { \"protos\": [\"proto\",] },\n}",
    );
    write(dir.path(), "proto/money.proto", MONEY_PROTO);
    write(
        dir.path(),
        "billing/encore.service.json",
        r#"{ "name": "billing", "lang": "go" }"#,
    );
    let diags = codes(dir.path());
    assert!(diags.is_empty(), "{diags:#?}");
}

/// A manifest that is not valid HuJSON either is reported at the offending
/// token, rather than at the start of the file.
#[test]
fn malformed_app_manifest_is_reported_where_it_breaks() {
    let dir = tempfile::tempdir().unwrap();
    // The `"api"` member is missing the comma that should precede it.
    let text = "{\n  \"id\": \"x\"\n  \"api\": {}\n}";
    write(dir.path(), "encore.app.json", text);
    write(
        dir.path(),
        "billing/encore.service.json",
        r#"{ "name": "billing", "lang": "go" }"#,
    );

    let session = ParseSession::seed(dir.path().to_path_buf());
    let diags = &session.output().diagnostics;
    assert_eq!(diags.len(), 1, "{diags:#?}");
    assert_eq!(diags[0].code, ErrorCode::InvalidConfig);
    assert!(
        diags[0].message.contains("invalid encore.app.json"),
        "{:?}",
        diags[0].message
    );
    // Line 3, column 3: the `"api"` that needed a comma before it. Anchoring
    // there is what `serde_json`'s position buys, and it only survives because
    // standardizing HuJSON preserves offsets.
    let range = diags[0].range.expect("a range");
    assert_eq!(&text[range.lo as usize..], "\"api\": {}\n}");
}

#[test]
fn ambiguous_import_paths_are_diagnosed() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "encore.app.json",
        r#"{ "id": "x", "api": { "protos": ["proto"] } }"#,
    );
    // The same import path exists under the service's protos dir and the
    // app-level include root.
    write(dir.path(), "proto/common.proto", MONEY_PROTO);
    write(dir.path(), "billing/proto/common.proto", MONEY_PROTO);
    write(
        dir.path(),
        "billing/encore.service.json",
        r#"{ "name": "billing", "lang": "go", "api": {"specs": [{"type": "grpc", "protos": "proto"}]} }"#,
    );
    let diags = codes(dir.path());
    assert_eq!(diags.len(), 1, "{diags:#?}");
    assert_eq!(diags[0].0, ErrorCode::InvalidApiSpec);
    assert!(diags[0].1.contains("ambiguous"));
}

#[test]
fn spec_edits_update_metadata_without_restarting_services() {
    let dir = tempfile::tempdir().unwrap();
    write_fixture(dir.path());
    let mut session = ParseSession::seed(dir.path().to_path_buf());
    let before = session.output();
    assert!(before.diagnostics.is_empty(), "{:#?}", before.diagnostics);
    assert_eq!(
        endpoint_count(&before.metadata, "users"),
        3,
        "getUser + createUser + graphql"
    );

    // Add an operation to the OpenAPI document.
    let spec_path = dir.path().join("users/openapi.yaml");
    fs::write(
        &spec_path,
        format!(
            "{USERS_OPENAPI}  /users/{{id}}/avatar:\n    get:\n      operationId: getAvatar\n      responses: {{ \"200\": {{ description: ok }} }}\n"
        ),
    )
    .unwrap();
    session.apply_changes(&[spec_path]);
    let after = session.output();

    // The inventory grew...
    assert!(after.diagnostics.is_empty(), "{:#?}", after.diagnostics);
    assert_eq!(endpoint_count(&after.metadata, "users"), 4);
    // ...but specs are descriptive *for the target*: its own restart
    // fingerprint must not move. Its consumer is another story — billing
    // depends on users, so billing's generated client (a build input) changed
    // with the spec, and billing's fingerprint must move with it.
    let fp = |out: &encore_parser::SessionOutput, svc: &str| {
        out.fingerprints
            .entries
            .iter()
            .find(|e| e.service == svc)
            .map(|e| e.hash)
            .expect("fingerprint present")
    };
    assert_eq!(
        fp(&before, "users"),
        fp(&after, "users"),
        "a spec edit must not restart the target service"
    );
    assert_ne!(
        fp(&before, "billing"),
        fp(&after, "billing"),
        "a spec edit must rebuild consumers whose generated client changed"
    );

    // The spec files are part of the watch set (so the daemon hears edits).
    assert!(
        after
            .watch_set
            .files
            .iter()
            .any(|f| Path::new(f).ends_with("users/openapi.yaml"))
    );
}

#[test]
fn config_edits_ingest_newly_referenced_specs() {
    let dir = tempfile::tempdir().unwrap();
    // Start with a service with no api config; the spec file exists on disk
    // but is not referenced, so it is not ingested.
    write(
        dir.path(),
        "users/encore.service.json",
        r#"{ "name": "users", "lang": "go" }"#,
    );
    write(dir.path(), "users/openapi.yaml", USERS_OPENAPI);
    let mut session = ParseSession::seed(dir.path().to_path_buf());
    assert_eq!(endpoint_count(&session.output().metadata, "users"), 0);

    // Reference it: the config edit re-walks and ingests the spec.
    let config_path = dir.path().join("users/encore.service.json");
    fs::write(
        &config_path,
        r#"{ "name": "users", "lang": "go", "api": {"specs": [{"type": "openapi", "spec": "openapi.yaml"}]} }"#,
    )
    .unwrap();
    session.apply_changes(&[config_path]);
    let out = session.output();
    assert!(out.diagnostics.is_empty(), "{:#?}", out.diagnostics);
    assert_eq!(endpoint_count(&out.metadata, "users"), 2);
}

/// The number of extracted endpoints of `service` in the native metadata.
fn endpoint_count(meta: &encore_parser::AppMetadata, service: &str) -> usize {
    meta.service_apis
        .iter()
        .filter(|api| api.service == service)
        .flat_map(|api| api.specs.iter())
        .map(|spec| spec.endpoints.len())
        .sum()
}

/// How `route`'s endpoint's requests are recorded.
fn recording(
    route: &encore_lib::runtimepb::hosted_service::Route,
) -> Option<&encore_lib::runtimepb::endpoint::Recording> {
    route.endpoint.as_ref()?.recording.as_ref()
}

/// Whether `route`'s endpoint is a Sensitive Endpoint.
fn sensitive(route: &encore_lib::runtimepb::hosted_service::Route) -> bool {
    use encore_lib::runtimepb::endpoint::Recording;
    matches!(recording(route), Some(Recording::Sensitive(_)))
}

/// What is redacted of `route`'s endpoint's requests.
fn redaction(
    route: &encore_lib::runtimepb::hosted_service::Route,
) -> &encore_lib::runtimepb::Redaction {
    use encore_lib::runtimepb::endpoint::Recording;
    match recording(route) {
        Some(Recording::Redaction(r)) => r,
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_referenced_protos_directory_deleted_while_empty_is_found_missing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    write(&root, "encore.app.json", r#"{ "id": "test-app" }"#);
    write(
        &root,
        "users/encore.service.json",
        r#"{ "name": "users", "lang": "go", "api": {"specs": [{"type": "grpc", "protos": "protos"}]} }"#,
    );
    let protos = root.join("users/protos");
    fs::create_dir_all(&protos).unwrap();
    let messages = |session: &ParseSession| -> Vec<String> {
        session
            .output()
            .diagnostics
            .into_iter()
            .map(|d| d.message)
            .collect()
    };
    let mut session = ParseSession::seed(root.clone());
    let before = messages(&session);
    assert!(
        before.iter().any(|m| m.contains("no .proto files found")),
        "{before:?}"
    );

    fs::remove_dir(&protos).unwrap();
    assert!(session.watch_filter().should_reload(&protos));
    session.apply_changes(std::slice::from_ref(&protos));
    let after = messages(&session);
    assert!(
        after.iter().any(|m| m.contains("does not exist")),
        "{after:?}"
    );
}

#[test]
fn a_referenced_spec_under_an_ignored_path_is_watched() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    write(&root, "encore.app.json", r#"{ "id": "test-app" }"#);
    write(&root, ".gitignore", "gen/\n");
    write(
        &root,
        "users/encore.service.json",
        r#"{ "name": "users", "lang": "go", "api": {"specs": [{"type": "openapi", "spec": "gen/openapi.yaml"}]} }"#,
    );
    let spec = root.join("users/gen/openapi.yaml");
    write(&root, "users/gen/openapi.yaml", USERS_OPENAPI);
    let operations = |session: &ParseSession| -> usize {
        let out = session.output();
        assert!(out.diagnostics.is_empty(), "{:#?}", out.diagnostics);
        out.metadata
            .service_apis
            .iter()
            .filter(|a| a.service == "users")
            .map(|a| encore_parser::routes::declared_routes(a).len())
            .sum()
    };
    let mut session = ParseSession::seed(root.clone());
    assert_eq!(operations(&session), 2, "the ignored spec is parsed");

    write(
        &root,
        "users/gen/openapi.yaml",
        &USERS_OPENAPI.replace(
            "  /users:\n",
            "  /users/{id}/avatar:\n    get:\n      operationId: getAvatar\n      responses: { \"200\": { description: ok } }\n  /users:\n",
        ),
    );
    assert!(session.watch_filter().should_reload(&spec));
    session.apply_changes(std::slice::from_ref(&spec));
    assert_eq!(operations(&session), 3);
}
