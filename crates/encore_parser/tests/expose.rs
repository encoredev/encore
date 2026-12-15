//! Expose rules (parser ADR 0020), end to end: a service's `api.expose` and
//! a gateway's own `expose` resolved into each gateway's routes, the
//! conflicts and mistakes they can make, where each endpoint lands on a
//! gateway, the CORS a gateway takes from the frontends listing it, and the
//! client surface a gateway hands a frontend.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use encore_parser::ir::{
    Diagnostic, ErrorCode, Exposed, ExtractedEndpoint, GatewayRoute, Severity, SpecContent,
};
use encore_parser::session::ParseSession;
use encore_parser::{SessionOutput, app_metadata_to_proto, metapb};

/// Writes `contents` at `root/rel`, creating parent dirs.
fn write(root: &Path, rel: &str, contents: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

/// An app at `root` of the given `(path, contents)` files, beside its
/// `encore.app.json`.
fn app(root: &Path, files: &[(&str, &str)]) -> SessionOutput {
    write(root, "encore.app.json", r#"{ "id": "test-app" }"#);
    for (rel, contents) in files {
        write(root, rel, contents);
    }
    ParseSession::seed(root.to_path_buf()).output()
}

/// The meta.v2 resources of `out`.
fn resources(out: &SessionOutput) -> metapb::Resources {
    app_metadata_to_proto(
        &out.metadata,
        &out.usage_records,
        &out.service_refs,
        &out.env_vars,
        &out.definitions,
    )
    .data
    .resources
    .expect("resources")
}

/// `gateway`'s routes, as `(service, src, dst)`.
fn routes<'a>(out: &'a SessionOutput, gateway: &'a str) -> Vec<(&'a str, &'a str, &'a str)> {
    out.metadata
        .routes_of(gateway)
        .map(|r| (r.service.as_str(), r.src.as_str(), r.dst.as_str()))
        .collect()
}

/// A service's extracted endpoints (across all its specs), keyed by name.
fn endpoints<'a>(
    out: &'a SessionOutput,
    service: &str,
) -> BTreeMap<&'a str, &'a ExtractedEndpoint> {
    out.metadata
        .service_apis
        .iter()
        .filter(|a| a.service == service)
        .flat_map(|a| &a.specs)
        .flat_map(|s| &s.endpoints)
        .map(|e| (e.name.as_str(), e))
        .collect()
}

/// The diagnostics of `code`.
fn of(out: &SessionOutput, code: ErrorCode) -> Vec<&Diagnostic> {
    out.diagnostics.iter().filter(|d| d.code == code).collect()
}

const USERS_OPENAPI: &str = r#"
openapi: 3.0.3
info: { title: Users, version: "1" }
paths:
  /users/{id}:
    get: { operationId: getUser, responses: {} }
  /users:
    post: { operationId: createUser, responses: {} }
  /blogpost/comment/{commentId}:
    get: { operationId: getComment, responses: {} }
"#;

/// The `users` service, with an OpenAPI document, whose `api.expose` is
/// `expose`.
fn users(expose: &str) -> String {
    format!(
        r#"{{ "name": "users", "lang": "go", "api": {{ "specs": [{{ "type": "openapi", "spec": "openapi.yaml" }}], "expose": {expose} }} }}"#
    )
}

const ORDERS: &str = r#"{ "name": "orders", "lang": "go", "api": { "specs": [{ "type": "openapi", "spec": "openapi.yaml" }] } }"#;

const ORDERS_OPENAPI: &str = r#"
openapi: 3.0.3
paths:
  /orders:
    get: { operationId: listOrders, responses: {} }
"#;

// --- 1. Merging a gateway's routes -----------------------------------------

/// A gateway's routes are every rule naming it: services' `api.expose`
/// rules, a stock gateway's own `expose` and a service-hosted gateway's
/// `gateway.expose`. The same route declared twice is one.
#[test]
fn a_gateways_routes_merge_the_services_rules_and_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let out = app(
        dir.path(),
        &[
            (
                "gateway/encore.gateway.json",
                r#"{ "name": "api", "expose": [
                    { "service": "users", "path": "/users/{id}" },
                    { "service": "orders", "path": "/orders" }
                ] }"#,
            ),
            (
                "edge/encore.service.json",
                r#"{ "name": "edge", "lang": "typescript", "gateway": { "expose": [
                    { "service": "users", "path": "/users" }
                ] } }"#,
            ),
            (
                "users/encore.service.json",
                &users(
                    r#"[{ "gateway": "api", "path": "/users/{id}" }, { "gateway": "edge", "path": "/users/{id}" }, { "gateway": "edge", "path": "/users/{id}" }]"#,
                ),
            ),
            ("users/openapi.yaml", USERS_OPENAPI),
            ("orders/encore.service.json", ORDERS),
            ("orders/openapi.yaml", ORDERS_OPENAPI),
        ],
    );
    assert!(out.diagnostics.is_empty(), "{:#?}", out.diagnostics);

    // Declared by the gateway and by the service, `/users/{id}` is one route.
    assert_eq!(
        routes(&out, "api"),
        [
            ("orders", "/orders", "/orders"),
            ("users", "/users/{id}", "/users/{id}"),
        ]
    );
    // Declared twice by the service, and once by the hosted gateway.
    assert_eq!(
        routes(&out, "edge"),
        [
            ("users", "/users", "/users"),
            ("users", "/users/{id}", "/users/{id}"),
        ]
    );
    assert_eq!(out.metadata.gateway_routes.len(), 4);
    assert!(out.metadata.gateway_routes.contains(&GatewayRoute {
        gateway: "edge".into(),
        service: "users".into(),
        src: "/users".into(),
        dst: "/users".into(),
        methods: Vec::new(),
    }));

    // Each endpoint is on the gateways whose routes reach it.
    let users = endpoints(&out, "users");
    assert_eq!(users["getUser"].exposed_on, ["api", "edge"]);
    assert_eq!(users["createUser"].exposed_on, ["edge"]);
    assert!(users["getComment"].exposed_on.is_empty());
    assert_eq!(endpoints(&out, "orders")["listOrders"].exposed_on, ["api"]);

    // meta.v2 records them as each gateway's routes.
    let r = resources(&out);
    let paths = |gw: &str| -> Vec<(String, String)> {
        r.gateways[gw]
            .routes
            .iter()
            .map(|r| (r.path.clone(), r.service.clone()))
            .collect()
    };
    assert_eq!(
        paths("api"),
        [
            ("/orders".to_string(), "orders".to_string()),
            ("/users/{id}".to_string(), "users".to_string()),
        ]
    );
    assert_eq!(paths("edge").len(), 2);
}

// --- 2. Rewrites -----------------------------------------------------------

/// A rewrite routes requests on `src` to the service at `dst`: meta.v2 has
/// it as `path` and `service_path`; a `path` rule has no `service_path`.
/// Every method is routed, so no route lists methods.
#[test]
fn a_rewrite_is_a_route_with_a_service_path() {
    let dir = tempfile::tempdir().unwrap();
    let out = app(
        dir.path(),
        &[
            ("gateway/encore.gateway.json", r#"{ "name": "api" }"#),
            (
                "users/encore.service.json",
                &users(
                    r#"[{ "gateway": "api", "src": "/api/blogpost/{id}/comments", "dst": "/blogpost/comment/{id}" }, { "gateway": "api", "path": "/users/{id}" }]"#,
                ),
            ),
            ("users/openapi.yaml", USERS_OPENAPI),
        ],
    );
    assert!(out.diagnostics.is_empty(), "{:#?}", out.diagnostics);
    assert_eq!(
        routes(&out, "api"),
        [
            (
                "users",
                "/api/blogpost/{id}/comments",
                "/blogpost/comment/{id}"
            ),
            ("users", "/users/{id}", "/users/{id}"),
        ]
    );

    let r = resources(&out);
    assert_eq!(
        r.gateways["api"].routes,
        [
            metapb::GatewayRoute {
                path: "/api/blogpost/{id}/comments".into(),
                methods: Vec::new(),
                service: "users".into(),
                service_path: "/blogpost/comment/{id}".into(),
            },
            metapb::GatewayRoute {
                path: "/users/{id}".into(),
                methods: Vec::new(),
                service: "users".into(),
                service_path: String::new(),
            },
        ]
    );
}

/// What a rewrite may say is checked where it is declared.
#[test]
fn a_malformed_rewrite_is_refused() {
    for (rule, want) in [
        (
            r#"{ "gateway": "api", "src": "/a/{id}", "dst": "/a/{x}" }"#,
            r#"write it as { "path": "/a/{id}" }"#,
        ),
        (
            r#"{ "gateway": "api", "src": "/a", "dst": "/b/{id}" }"#,
            r#"which its "src" doesn't bind"#,
        ),
        (
            r#"{ "gateway": "api", "src": "/a/{*rest}", "dst": "/b/{rest}" }"#,
            "can only fill a catch-all",
        ),
        (
            r#"{ "gateway": "api", "path": "/__encore/x" }"#,
            "under /__encore",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let out = app(
            dir.path(),
            &[
                ("gateway/encore.gateway.json", r#"{ "name": "api" }"#),
                ("users/encore.service.json", &users(&format!("[{rule}]"))),
                ("users/openapi.yaml", USERS_OPENAPI),
            ],
        );
        assert_eq!(out.diagnostics.len(), 1, "{rule}: {:#?}", out.diagnostics);
        let message = &out.diagnostics[0].message;
        assert!(
            message.contains(r#""api"."expose"[0]"#) && message.contains(want),
            "{rule}: {message}"
        );
    }
}

// --- 3. gRPC rules ---------------------------------------------------------

const SHOP_PROTO: &str = r#"
syntax = "proto3";
package shop.v1;

message Empty {}

service ProductService {
  rpc List(Empty) returns (Empty);
  rpc Get(Empty) returns (Empty);
}

service OrderService {
  rpc Get(Empty) returns (Empty);
  rpc Cancel(Empty) returns (Empty);
}
"#;

/// The `shop` service, serving [`SHOP_PROTO`], with `expose`.
fn shop(root: &Path, expose: &str, extra: &[(&str, &str)]) -> SessionOutput {
    let config = format!(
        r#"{{ "name": "shop", "lang": "go", "api": {{ "specs": [{{ "type": "grpc", "protos": "proto" }}], "expose": {expose} }} }}"#
    );
    let mut files = vec![
        ("gateway/encore.gateway.json", r#"{ "name": "api" }"#),
        ("shop/encore.service.json", config.as_str()),
        ("shop/proto/shop/v1/shop.proto", SHOP_PROTO),
    ];
    files.extend_from_slice(extra);
    app(root, &files)
}

/// A `grpc` rule names services, each every method, or single methods: each
/// method is a route at its own path.
#[test]
fn a_grpc_rule_expands_to_its_methods() {
    let dir = tempfile::tempdir().unwrap();
    let out = shop(
        dir.path(),
        r#"[{ "gateway": "api", "grpc": ["shop.v1.ProductService", "shop.v1.OrderService.Get"] }]"#,
        &[],
    );
    assert!(out.diagnostics.is_empty(), "{:#?}", out.diagnostics);
    assert_eq!(
        routes(&out, "api"),
        [
            (
                "shop",
                "/shop.v1.OrderService/Get",
                "/shop.v1.OrderService/Get"
            ),
            (
                "shop",
                "/shop.v1.ProductService/Get",
                "/shop.v1.ProductService/Get"
            ),
            (
                "shop",
                "/shop.v1.ProductService/List",
                "/shop.v1.ProductService/List"
            ),
        ]
    );
    let shop = endpoints(&out, "shop");
    assert_eq!(shop["shop.v1.OrderService.Get"].exposed_on, ["api"]);
    assert!(shop["shop.v1.OrderService.Cancel"].exposed_on.is_empty());
    assert_eq!(shop["shop.v1.ProductService.List"].exposed_on, ["api"]);
}

/// A name the service's protos don't serve is `ENC0068`: a misspelled
/// service gets a suggestion, a misspelled method its service's methods.
#[test]
fn an_unknown_grpc_name_is_diagnosed() {
    let cases = [
        (
            "shop.v1.ProductServce",
            r#"gRPC service "shop.v1.ProductServce" not found in the service's gRPC protos: make sure it is listed in "api"."specs" (did you mean "shop.v1.ProductService"?)"#,
        ),
        (
            "shop.v1.ProductService.Lsit",
            r#"gRPC method "shop.v1.ProductService.Lsit" not found in the service's gRPC protos: make sure it is listed in "api"."specs" (shop.v1.ProductService has Get, List)"#,
        ),
        (
            "billing.v1.Billing",
            r#"gRPC service "billing.v1.Billing" not found in the service's gRPC protos: make sure it is listed in "api"."specs""#,
        ),
    ];
    for (name, want) in cases {
        let dir = tempfile::tempdir().unwrap();
        let out = shop(
            dir.path(),
            &format!(r#"[{{ "gateway": "api", "grpc": ["{name}", "shop.v1.OrderService"] }}]"#),
            &[],
        );
        let found = of(&out, ErrorCode::InvalidExposeRule);
        assert_eq!(found.len(), 1, "{name}: {:#?}", out.diagnostics);
        assert_eq!(out.diagnostics.len(), 1, "{name}: {:#?}", out.diagnostics);
        assert_eq!(found[0].severity, Severity::Error);
        assert_eq!(found[0].message, want, "{name}");
        // The rule's other names are routed all the same.
        assert_eq!(routes(&out, "api").len(), 2, "{name}");
    }
}

/// A gRPC client calls a method at its own path, so a rewrite whose `dst`
/// reaches one is refused, saying to use a `grpc` rule.
#[test]
fn a_rewrite_onto_a_grpc_method_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let out = shop(
        dir.path(),
        r#"[{ "gateway": "api", "src": "/rpc/list", "dst": "/shop.v1.ProductService/List" }]"#,
        &[],
    );
    let found = of(&out, ErrorCode::InvalidExposeRule);
    assert_eq!(found.len(), 1, "{:#?}", out.diagnostics);
    assert_eq!(found[0].severity, Severity::Error);
    assert!(
        found[0].message.contains(
            r#"rewrites "/rpc/list" to "/shop.v1.ProductService/List", which reaches gRPC method "shop.v1.ProductService.List" of service "shop""#
        ) && found[0]
            .message
            .contains(r#"{ "grpc": ["shop.v1.ProductService.List"] }"#),
        "{}",
        found[0].message
    );
}

// --- 4. Conflicts ----------------------------------------------------------

/// Two services' routes on one gateway conflict when they take the same
/// requests and neither is more specific (`ENC0029`): one path, or one up
/// to its parameters' names, whatever the methods. A static segment beside
/// a parameter is more specific, so `/users/me` and `/users/{id}` coexist.
#[test]
fn routes_of_two_services_conflict_unless_one_is_more_specific() {
    let cases: [(&str, &str, usize); 5] = [
        ("/users", "/users", 1),
        ("/u/{id}", "/u/{name}", 1),
        ("/users/me", "/users/{id}", 0),
        ("/files/{*rest}", "/files/readme", 0),
        ("/a/{x}", "/b/{y}", 0),
    ];
    for (alpha, beta, conflicts) in cases {
        let dir = tempfile::tempdir().unwrap();
        let alpha_config = format!(
            r#"{{ "name": "alpha", "lang": "go", "api": {{ "specs": [{{ "type": "http", "prefix": "/", "name": "root" }}], "expose": [{{ "gateway": "api", "path": "{alpha}" }}] }} }}"#
        );
        let beta_config = format!(
            r#"{{ "name": "beta", "lang": "go", "api": {{ "specs": [{{ "type": "http", "prefix": "/", "name": "root" }}], "expose": [{{ "gateway": "api", "path": "{beta}" }}] }} }}"#
        );
        let out = app(
            dir.path(),
            &[
                ("gateway/encore.gateway.json", r#"{ "name": "api" }"#),
                ("alpha/encore.service.json", &alpha_config),
                ("beta/encore.service.json", &beta_config),
            ],
        );
        let found = of(&out, ErrorCode::ConflictingGatewayRoutes);
        assert_eq!(
            found.len(),
            conflicts,
            "{alpha} vs {beta}: {:#?}",
            out.diagnostics
        );
        assert_eq!(out.diagnostics.len(), conflicts, "{:#?}", out.diagnostics);
        for d in found {
            assert!(
                d.message.contains("service \"alpha\"") && d.message.contains("service \"beta\""),
                "{}",
                d.message
            );
            // At the second rule, with a note at the first.
            assert_eq!(d.related.len(), 1, "{d:#?}");
        }
    }
}

/// `GET` on one service and `POST` on another, at one path: the gateway
/// routes every method of a path, so they conflict.
#[test]
fn routes_of_different_methods_on_one_path_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let out = app(
        dir.path(),
        &[
            ("gateway/encore.gateway.json", r#"{ "name": "api" }"#),
            (
                "users/encore.service.json",
                &users(r#"[{ "gateway": "api", "path": "/users" }]"#),
            ),
            ("users/openapi.yaml", USERS_OPENAPI),
            (
                "orders/encore.service.json",
                r#"{ "name": "orders", "lang": "go", "api": { "specs": [{ "type": "openapi", "spec": "openapi.yaml" }], "expose": [{ "gateway": "api", "path": "/users" }] } }"#,
            ),
            (
                "orders/openapi.yaml",
                "openapi: 3.0.3\npaths:\n  /users:\n    get: { operationId: listUsers, responses: {} }\n",
            ),
        ],
    );
    let found = of(&out, ErrorCode::ConflictingGatewayRoutes);
    assert_eq!(found.len(), 1, "{:#?}", out.diagnostics);
    assert!(
        found[0].message.contains(
            r#"gateway "api" routes "/users" to service "orders" and to service "users"; each gateway path must map to a single target"#
        ),
        "{}",
        found[0].message
    );
}

/// A gateway's own rule and a service's conflict as two services' do.
#[test]
fn a_gateways_rule_conflicts_with_a_services() {
    let dir = tempfile::tempdir().unwrap();
    let out = app(
        dir.path(),
        &[
            (
                "gateway/encore.gateway.json",
                r#"{ "name": "api", "expose": [{ "service": "orders", "src": "/users/{id}", "dst": "/orders" }] }"#,
            ),
            (
                "users/encore.service.json",
                &users(r#"[{ "gateway": "api", "path": "/users/{id}" }]"#),
            ),
            ("users/openapi.yaml", USERS_OPENAPI),
            ("orders/encore.service.json", ORDERS),
            ("orders/openapi.yaml", ORDERS_OPENAPI),
        ],
    );
    let found = of(&out, ErrorCode::ConflictingGatewayRoutes);
    assert_eq!(found.len(), 1, "{:#?}", out.diagnostics);
    assert!(
        found[0]
            .message
            .contains(r#"service "orders" at "/orders""#)
            && found[0].message.contains(r#"service "users""#),
        "{}",
        found[0].message
    );
}

// --- 5. What a rule names --------------------------------------------------

/// A gateway's rule naming a service the app doesn't have is `ENC0068`,
/// with a suggestion; it routes nothing.
#[test]
fn a_gateways_rule_naming_an_unknown_service_is_diagnosed() {
    let dir = tempfile::tempdir().unwrap();
    let out = app(
        dir.path(),
        &[
            (
                "gateway/encore.gateway.json",
                r#"{ "name": "api", "expose": [{ "service": "user", "path": "/users/{id}" }] }"#,
            ),
            ("users/encore.service.json", &users("[]")),
            ("users/openapi.yaml", USERS_OPENAPI),
        ],
    );
    assert_eq!(out.diagnostics.len(), 1, "{:#?}", out.diagnostics);
    let d = &out.diagnostics[0];
    assert_eq!(d.code, ErrorCode::InvalidExposeRule);
    assert_eq!(d.severity, Severity::Error);
    assert_eq!(
        d.message,
        r#"gateway "api" exposes unknown service "user" (did you mean "users"?)"#
    );
    assert!(out.metadata.gateway_routes.is_empty());
}

/// A service's rule naming a gateway the app doesn't have is `ENC0022`,
/// listing the gateways it has; it routes nothing, there or anywhere.
#[test]
fn a_services_rule_naming_an_unknown_gateway_is_diagnosed() {
    let dir = tempfile::tempdir().unwrap();
    let out = app(
        dir.path(),
        &[
            ("gateway/encore.gateway.json", r#"{ "name": "api" }"#),
            (
                "users/encore.service.json",
                &users(r#"[{ "gateway": "admin", "path": "/users/{id}" }]"#),
            ),
            ("users/openapi.yaml", USERS_OPENAPI),
        ],
    );
    assert_eq!(out.diagnostics.len(), 1, "{:#?}", out.diagnostics);
    let d = &out.diagnostics[0];
    assert_eq!(d.code, ErrorCode::UnknownGateway);
    assert!(
        d.message
            .contains(r#"an expose rule of service "users" names unknown gateway "admin""#)
            && d.message.contains("\"api\""),
        "{}",
        d.message
    );
    assert!(out.metadata.gateway_routes.is_empty());
    assert!(endpoints(&out, "users")["getUser"].exposed_on.is_empty());
}

/// A route whose `dst` reaches no route the service declares is likely a
/// mistake, but not a wrong one: a warning, and the route stands.
#[test]
fn a_dst_reaching_no_declared_route_is_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    let out = app(
        dir.path(),
        &[
            ("gateway/encore.gateway.json", r#"{ "name": "api" }"#),
            (
                "users/encore.service.json",
                &users(
                    r#"[{ "gateway": "api", "path": "/accounts/{id}" }, { "gateway": "api", "src": "/v1/{*rest}", "dst": "/v2/{*rest}" }]"#,
                ),
            ),
            ("users/openapi.yaml", USERS_OPENAPI),
        ],
    );
    let found = of(&out, ErrorCode::InvalidExposeRule);
    assert_eq!(found.len(), 2, "{:#?}", out.diagnostics);
    assert_eq!(out.diagnostics.len(), 2, "{:#?}", out.diagnostics);
    assert!(found.iter().all(|d| d.severity == Severity::Warning));
    assert!(
        found.iter().any(|d| d.message
            == r#"expose rule on gateway "api" routes "/accounts/{id}" to "/accounts/{id}" on service "users", which has no matching route"#),
        "{found:#?}"
    );
    assert!(
        found.iter().any(|d| d.message
            == r#"expose rule on gateway "api" routes "/v1/{*rest}" to "/v2/{*rest}" on service "users", which has no matching route"#),
        "{found:#?}"
    );
    assert_eq!(routes(&out, "api").len(), 2);
}

// --- 6. Where each endpoint is ---------------------------------------------

/// Each endpoint's `exposed_on` is the gateways with a route reaching it,
/// and `exposed` where on each: its own path, the rewritten one through a
/// rewrite, or none when a route takes only part of it, as `/users/me`
/// takes of `/users/{id}`.
#[test]
fn an_endpoints_place_on_each_gateway_is_computed_from_the_rules() {
    let dir = tempfile::tempdir().unwrap();
    let out = app(
        dir.path(),
        &[
            ("gateway/encore.gateway.json", r#"{ "name": "api" }"#),
            ("admin/encore.gateway.json", r#"{ "name": "admin" }"#),
            (
                "users/encore.service.json",
                &users(
                    r#"[
                        { "gateway": "api", "path": "/users/{id}" },
                        { "gateway": "api", "src": "/api/blogpost/{id}/comments", "dst": "/blogpost/comment/{id}" },
                        { "gateway": "admin", "path": "/users/me" },
                        { "gateway": "admin", "src": "/internal/{*rest}", "dst": "/{*rest}" }
                    ]"#,
                ),
            ),
            ("users/openapi.yaml", USERS_OPENAPI),
        ],
    );
    assert!(out.diagnostics.is_empty(), "{:#?}", out.diagnostics);
    // The daemon derives the same exposure from the serialized metadata,
    // reusing each gateway route across all three endpoints.
    let proto = app_metadata_to_proto(
        &out.metadata,
        &out.usage_records,
        &out.service_refs,
        &out.env_vars,
        &out.definitions,
    );
    let derived = encore_parser::routes::from_meta(&proto.data, proto.repo.type_set.as_ref());
    assert!(derived.unread.is_empty(), "{:?}", derived.unread);
    let users = endpoints(&out, "users");
    assert_eq!(derived.services["users"].len(), users.len());
    for route in &derived.services["users"] {
        let ep = route.endpoint.as_ref().unwrap();
        assert_eq!(ep.exposed_on, users[ep.name.as_str()].exposed_on);
    }

    let exposed = |gateway: &str, path: Option<&str>| Exposed {
        gateway: gateway.into(),
        path: path.map(String::from),
    };

    // On `api` at its path; on `admin` through the catch-all rewrite, the
    // `/users/me` route reaching only part of it.
    assert_eq!(users["getUser"].exposed_on, ["admin", "api"]);
    assert_eq!(
        users["getUser"].exposed,
        [
            exposed("admin", Some("/internal/users/{id}")),
            exposed("api", Some("/users/{id}")),
        ]
    );
    // Through the rewrite, at the gateway's path, with the endpoint's own
    // parameter name.
    assert_eq!(users["getComment"].exposed_on, ["admin", "api"]);
    assert_eq!(
        users["getComment"].exposed[1],
        exposed("api", Some("/api/blogpost/{commentId}/comments"))
    );
    assert_eq!(
        users["createUser"].exposed,
        [exposed("admin", Some("/internal/users"))]
    );
}

/// An endpoint a route reaches only in part has no place on the gateway:
/// exposed, but left out of the gateway's client, which a frontend
/// consuming the gateway is warned of.
#[test]
fn an_endpoint_that_cant_be_placed_has_no_path() {
    let dir = tempfile::tempdir().unwrap();
    let files = [
        ("gateway/encore.gateway.json", r#"{ "name": "api" }"#),
        (
            "users/encore.service.json",
            &users(r#"[{ "gateway": "api", "path": "/users/me" }]"#) as &str,
        ),
        ("users/openapi.yaml", USERS_OPENAPI),
    ];
    let out = app(dir.path(), &files);
    assert!(out.diagnostics.is_empty(), "{:#?}", out.diagnostics);
    let get = endpoints(&out, "users")["getUser"];
    assert_eq!(get.exposed_on, ["api"]);
    assert_eq!(
        get.exposed,
        [Exposed {
            gateway: "api".into(),
            path: None
        }]
    );

    // Consumed by a frontend, the gateway's client leaves it out: a warning.
    let out = app(
        dir.path(),
        &[(
            "web/encore.frontend.json",
            r#"{ "name": "web", "lang": "typescript", "gateways": ["api"] }"#,
        )],
    );
    assert_eq!(out.diagnostics.len(), 1, "{:#?}", out.diagnostics);
    let d = &out.diagnostics[0];
    assert_eq!(
        (d.code, d.severity),
        (ErrorCode::InvalidExposeRule, Severity::Warning)
    );
    assert!(
        d.message.starts_with(
            r#"endpoint "getUser" of service "users" is exposed on gateway "api", but its public path cannot be determined from its expose rules"#
        ),
        "{}",
        d.message
    );
    assert!(out.gateway_clients[0].gateways[0].services.is_empty());
}

// --- 7. CORS ---------------------------------------------------------------

/// A gateway allows, with credentials, the origins of the frontends that
/// list it, static or a service's: its `frontends`, which meta.v2 records
/// on each frontend, as `FrontendDef.gateways`. A gateway with CORS off
/// still says only that.
#[test]
fn a_gateways_cors_allows_the_frontends_listing_it() {
    let dir = tempfile::tempdir().unwrap();
    let out = app(
        dir.path(),
        &[
            (
                "gateway/encore.gateway.json",
                r#"{ "name": "api", "cors": { "allow_origins_with_credentials": ["https://partner.example.com"] } }"#,
            ),
            (
                "raw/encore.gateway.json",
                r#"{ "name": "raw", "cors": false }"#,
            ),
            ("other/encore.gateway.json", r#"{ "name": "other" }"#),
            (
                "web/encore.frontend.json",
                r#"{ "name": "web", "lang": "typescript", "gateways": ["api", "raw"] }"#,
            ),
            (
                "shop/encore.service.json",
                r#"{ "name": "shop", "lang": "typescript", "frontend": { "gateways": ["api"] } }"#,
            ),
        ],
    );
    assert!(out.diagnostics.is_empty(), "{:#?}", out.diagnostics);
    let frontends = |name: &str| -> Vec<String> {
        out.metadata
            .gateways
            .iter()
            .find(|g| g.name == name)
            .unwrap()
            .frontends
            .clone()
    };
    assert_eq!(frontends("api"), ["shop", "web"]);
    assert_eq!(frontends("raw"), ["web"]);
    assert!(frontends("other").is_empty());

    let r = resources(&out);
    // The metadata records the relation on each frontend.
    let gateways_of = |name: &str| r.frontends[name].def.as_ref().unwrap().gateways.clone();
    assert_eq!(gateways_of("web"), ["api", "raw"]);
    assert_eq!(gateways_of("shop"), ["api"]);
    let cors = |name: &str| r.gateways[name].cors.clone().expect("cors");
    let api = cors("api");
    assert!(!api.disabled);
    assert_eq!(
        api.allow_origins_with_credentials,
        ["https://partner.example.com"]
    );
    assert_eq!(
        cors("raw"),
        metapb::GatewayCors {
            disabled: true,
            ..Default::default()
        }
    );
}

/// `allow_frontends` in a gateway's config is refused.
#[test]
fn allow_frontends_in_config_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let out = app(
        dir.path(),
        &[
            (
                "gateway/encore.gateway.json",
                r#"{ "name": "api", "cors": { "allow_frontends": ["web"] } }"#,
            ),
            (
                "web/encore.frontend.json",
                r#"{ "name": "web", "lang": "typescript", "gateways": ["api"] }"#,
            ),
        ],
    );
    let refused: Vec<&Diagnostic> = out
        .diagnostics
        .iter()
        .filter(|d| {
            d.message
                .contains("`allow_frontends` is no longer supported")
        })
        .collect();
    assert_eq!(refused.len(), 1, "{:#?}", out.diagnostics);
    assert_eq!(refused[0].severity, Severity::Error);
    assert!(of(&out, ErrorCode::UnknownFrontend).is_empty());
}

// --- 8. The gateway's client surface ---------------------------------------

/// What a gateway hands a frontend's client is what it exposes, where: an
/// OpenAPI document with only the exposed operations, keyed by their
/// gateway paths; a GraphQL entry at its gateway path; a gRPC entry with
/// the methods exposed.
#[test]
fn a_gateways_client_surface_is_what_it_exposes() {
    let dir = tempfile::tempdir().unwrap();
    let out = app(
        dir.path(),
        &[
            ("gateway/encore.gateway.json", r#"{ "name": "api" }"#),
            (
                "web/encore.frontend.json",
                r#"{ "name": "web", "lang": "typescript", "gateways": ["api"] }"#,
            ),
            (
                "users/encore.service.json",
                r#"{ "name": "users", "lang": "go", "api": {
                    "specs": [
                        { "type": "openapi", "spec": "openapi.yaml" },
                        { "type": "graphql", "schema": "schema.graphql" },
                        { "type": "grpc", "protos": "proto" }
                    ],
                    "expose": [
                        { "gateway": "api", "path": "/users/{id}" },
                        { "gateway": "api", "src": "/api/blogpost/{id}/comments", "dst": "/blogpost/comment/{id}" },
                        { "gateway": "api", "src": "/gql", "dst": "/graphql" },
                        { "gateway": "api", "grpc": ["shop.v1.ProductService.List"] }
                    ]
                } }"#,
            ),
            ("users/openapi.yaml", USERS_OPENAPI),
            ("users/schema.graphql", "type Query { me: String }\n"),
            ("users/proto/shop/v1/shop.proto", SHOP_PROTO),
        ],
    );
    assert!(out.diagnostics.is_empty(), "{:#?}", out.diagnostics);
    let web = &out.gateway_clients[0];
    assert_eq!(web.frontend, "web");
    let surface = &web.gateways[0];
    assert_eq!(surface.gateway, "api");
    assert_eq!(surface.services.len(), 1);
    let specs = &surface.services[0].surface.specs;
    assert_eq!(specs.len(), 3, "{specs:#?}");

    // OpenAPI: `createUser` is not exposed; `getComment` is keyed by its
    // gateway path.
    let SpecContent::OpenApi { json, .. } = &specs[0].content else {
        panic!("{:?}", specs[0].content);
    };
    let doc: serde_json::Value = serde_json::from_str(json).unwrap();
    let paths: Vec<&str> = doc["paths"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(paths, ["/api/blogpost/{commentId}/comments", "/users/{id}"]);
    assert_eq!(
        doc["paths"]["/api/blogpost/{commentId}/comments"]["get"]["operationId"],
        "getComment"
    );
    assert!(!json.contains("createUser"), "{json}");

    // GraphQL: at its path on the gateway.
    assert!(matches!(specs[1].content, SpecContent::GraphQl { .. }));
    assert_eq!(specs[1].graphql_path.as_deref(), Some("/gql"));

    // gRPC: only the method exposed.
    assert!(matches!(specs[2].content, SpecContent::Grpc { .. }));
    assert_eq!(
        specs[2].grpc_methods.as_deref(),
        Some(&["shop.v1.ProductService.List".to_string()][..])
    );
}

/// A service whose endpoints are exposed on no gateway gives a gateway's
/// client nothing.
#[test]
fn a_service_with_nothing_exposed_is_not_in_the_gateways_client() {
    let dir = tempfile::tempdir().unwrap();
    let out = app(
        dir.path(),
        &[
            (
                "web/encore.frontend.json",
                r#"{ "name": "web", "lang": "typescript", "gateways": ["api"] }"#,
            ),
            ("users/encore.service.json", &users("[]")),
            ("users/openapi.yaml", USERS_OPENAPI),
            ("orders/encore.service.json", ORDERS),
            ("orders/openapi.yaml", ORDERS_OPENAPI),
            (
                "gateway/encore.gateway.json",
                r#"{ "name": "api", "expose": [{ "service": "orders", "path": "/orders" }] }"#,
            ),
        ],
    );
    assert!(out.diagnostics.is_empty(), "{:#?}", out.diagnostics);
    let services: Vec<&str> = out.gateway_clients[0].gateways[0]
        .services
        .iter()
        .map(|s| s.surface.service.as_str())
        .collect();
    assert_eq!(services, ["orders"]);
}

/// A framework service's endpoints are in a gateway's client as an OpenAPI
/// service's operations are: those exposed, at their gateway paths, with what
/// OpenAPI has no word for. A type that never ends does (it once overflowed
/// the stack).
#[test]
fn framework_endpoints_are_in_the_gateways_client_where_exposed() {
    let dir = tempfile::tempdir().unwrap();
    let out = app(
        dir.path(),
        &[
            ("gateway/encore.gateway.json", r#"{ "name": "api" }"#),
            (
                "web/encore.frontend.json",
                r#"{ "name": "web", "lang": "typescript", "gateways": ["api"] }"#,
            ),
            (
                "rooms/encore.service.json",
                r#"{ "name": "rooms", "lang": "typescript", "type": "encore-api", "api": {
                    "expose": [
                        { "gateway": "api", "path": "/rooms/{id}" },
                        { "gateway": "api", "src": "/live/{id}", "dst": "/rooms/{id}/chat" }
                    ]
                } }"#,
            ),
            (
                "rooms/index.ts",
                r#"
import { api, Service } from "@encore.dev/framework";
export default new Service("rooms");
interface ByID { id: string }
interface Msg { text: string }
interface Grow<T> { more?: Grow<T[]> }
export const get = api({ method: "GET", path: "/rooms/:id" },
  async (p: ByID): Promise<Grow<string>> => { throw new Error(); });
export const remove = api({ method: "DELETE", path: "/rooms/:id/all" },
  async (p: ByID): Promise<void> => {});
export const chat = api.streamInOut<ByID, Msg, Msg>({ path: "/rooms/:id/chat" },
  async (p, stream) => {});
"#,
            ),
        ],
    );
    assert!(out.diagnostics.is_empty(), "{:#?}", out.diagnostics);
    let specs = &out.gateway_clients[0].gateways[0].services[0].surface.specs;
    assert_eq!(specs.len(), 1, "{specs:#?}");
    assert!(specs[0].framework);
    assert_eq!(specs[0].name, "api");
    let SpecContent::OpenApi { json, .. } = &specs[0].content else {
        panic!("{:?}", specs[0].content);
    };
    let doc: serde_json::Value = serde_json::from_str(json).unwrap();
    let mut paths: Vec<&str> = doc["paths"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    paths.sort();
    assert_eq!(paths, ["/live/{id}", "/rooms/{id}"]);
    let chat = &doc["paths"]["/live/{id}"]["get"];
    assert_eq!(chat["operationId"], "chat");
    assert!(chat["x-encore-stream"]["incoming"].is_object(), "{chat}");
    assert!(chat["x-encore-stream"]["outgoing"].is_object(), "{chat}");
}
