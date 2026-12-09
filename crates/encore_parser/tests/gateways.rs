//! End-to-end extraction and validation tests for gateways declared by
//! `encore.gateway.json` files.

use encore_parser::{FileInput, parse_app};

/// Parse an app made up of the given `(path, contents)` files, classified by
/// filename like real discovery.
fn parse(files: &[(&str, &str)]) -> (encore_parser::AppMetadata, Vec<String>) {
    let inputs = files
        .iter()
        .map(|(path, text)| {
            let role = encore_parser::file_role(std::path::Path::new(path))
                .unwrap_or_else(|| panic!("unclassifiable test path {path:?}"));
            FileInput::new(*path, *text, role)
        })
        .collect();
    let (metadata, diagnostics) = parse_app(inputs);
    let messages = diagnostics.into_iter().map(|d| d.message).collect();
    (metadata, messages)
}

#[test]
fn extracts_gateways() {
    let (metadata, diagnostics) = parse(&[
        ("gateways/api/encore.gateway.json", r#"{ "name": "api" }"#),
        (
            "gateways/admin/encore.gateway.json",
            r#"{
                "name": "admin",
                "cors": {
                    "allow_origins_with_credentials": ["https://admin.example.com"],
                    "allow_headers": ["x-tenant"]
                }
            }"#,
        ),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    assert_eq!(metadata.gateways.len(), 2);

    let admin = metadata
        .gateways
        .iter()
        .find(|g| g.name == "admin")
        .expect("admin gateway");
    assert_eq!(admin.root_dir, "gateways/admin");
    // It routes nothing of its own, and no frontend lists it.
    assert!(admin.expose.is_empty());
    assert!(admin.frontends.is_empty());
    let cors = admin.cors_policy().expect("cors");
    assert_eq!(
        cors.allow_origins_with_credentials,
        ["https://admin.example.com"]
    );
    assert_eq!(cors.allow_headers, vec!["x-tenant"]);
    // The credentialed and uncredentialed origin lists are independent; only
    // one was declared.
    assert_eq!(cors.allow_origins_without_credentials, None);
}

#[test]
fn reports_invalid_gateway_config() {
    let (_metadata, diagnostics) = parse(&[
        ("bad/encore.gateway.json", r#"{ "name": "x", }"#),
        ("noname/encore.gateway.json", r#"{ }"#),
        ("typo/encore.gateway.json", r#"{ "name": "y", "cros": {} }"#),
    ]);
    assert_eq!(diagnostics.len(), 3, "got: {diagnostics:#?}");
    assert!(
        diagnostics
            .iter()
            .any(|m| m.starts_with("invalid encore.gateway.json:"))
    );
    assert!(diagnostics.iter().any(|m| m.contains("non-empty \"name\"")));
    assert!(diagnostics.iter().any(|m| m.contains("cros")));
}

/// A gateway's CORS allows the frontends that list it in their `gateways`,
/// a file-declared frontend's or a service's that hosts one: they are its
/// `frontends`, sorted. A frontend listing no gateway is no gateway's.
#[test]
fn a_gateway_s_frontends_are_those_listing_it() {
    let (metadata, diagnostics) = parse(&[
        ("api/encore.gateway.json", r#"{ "name": "api" }"#),
        (
            "edge/encore.service.json",
            r#"{ "name": "edge", "lang": "go", "gateway": { "cors": false } }"#,
        ),
        (
            "web/encore.frontend.json",
            r#"{ "name": "web", "lang": "typescript", "gateways": ["api", "edge"] }"#,
        ),
        (
            "shop/encore.service.json",
            r#"{ "name": "shop", "lang": "typescript", "frontend": { "gateways": ["api"] } }"#,
        ),
        (
            "docs/encore.frontend.json",
            r#"{ "name": "docs", "lang": "typescript" }"#,
        ),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let frontends = |name: &str| {
        metadata
            .gateways
            .iter()
            .find(|g| g.name == name)
            .unwrap_or_else(|| panic!("gateway {name}"))
            .frontends
            .clone()
    };
    assert_eq!(frontends("api"), ["shop", "web"]);
    // Listed by a frontend, though its CORS is off: recorded all the same,
    // and the gateway allows nothing by it.
    assert_eq!(frontends("edge"), ["web"]);
}

/// `allow_frontends` is refused, at both hosts, saying what replaced it: a
/// frontend's `gateways`.
#[test]
fn allow_frontends_is_refused() {
    let text = r#"{ "name": "api", "cors": { "allow_frontends": ["web"] } }"#;
    let (_, diagnostics) = parse_codes(&[
        ("api/encore.gateway.json", text),
        (
            "edge/encore.service.json",
            r#"{ "name": "edge", "lang": "go",
                "gateway": { "cors": { "allow_frontends": ["web"] } } }"#,
        ),
        (
            "web/encore.frontend.json",
            r#"{ "name": "web", "lang": "typescript" }"#,
        ),
    ]);
    assert_eq!(diagnostics.len(), 2, "{diagnostics:#?}");
    for (code, message) in &diagnostics {
        assert_ne!(*code, encore_parser::ir::ErrorCode::UnknownFrontend);
        assert!(
            message.contains(
                "`allow_frontends` is no longer supported: a frontend's origins are allowed with \
                 credentials when it lists the gateway in its `gateways`"
            ),
            "{message}"
        );
    }
}

#[test]
fn reports_duplicate_gateway_names() {
    let (_metadata, diagnostics) = parse(&[
        ("a/encore.gateway.json", r#"{ "name": "api" }"#),
        ("b/encore.gateway.json", r#"{ "name": "api" }"#),
    ]);
    assert_eq!(diagnostics.len(), 1, "got: {diagnostics:#?}");
    assert!(
        diagnostics[0].contains("already declared"),
        "{diagnostics:#?}"
    );
}

#[test]
fn several_gateways_need_no_default() {
    // Every expose rule names its gateway, so an app may declare several
    // gateways with none of them the default.
    let (metadata, diagnostics) = parse(&[
        ("a/encore.gateway.json", r#"{ "name": "public" }"#),
        ("b/encore.gateway.json", r#"{ "name": "admin" }"#),
    ]);
    assert!(diagnostics.is_empty(), "got: {diagnostics:#?}");
    assert_eq!(metadata.gateways.len(), 2);
    assert_eq!(metadata.sole_gateway(), None);
}

#[test]
fn a_gateway_may_not_be_marked_the_default() {
    let (_, diagnostics) = parse(&[
        (
            "a/encore.gateway.json",
            r#"{ "name": "public", "default": true }"#,
        ),
        (
            "edge/encore.service.json",
            r#"{ "name": "edge", "lang": "typescript", "gateway": { "default": true } }"#,
        ),
    ]);
    assert_eq!(diagnostics.len(), 2, "got: {diagnostics:#?}");
    assert!(
        diagnostics.iter().all(|m| m.contains(
            "\"default\" on a gateway is no longer supported; remove it and specify the gateway name in each expose rule"
        )),
        "{diagnostics:#?}"
    );
}

#[test]
fn reports_overlapping_roots() {
    // A gateway's directory is its own, even though nothing lives in it yet:
    // the boundary is reserved for edge middleware.
    let (_metadata, diagnostics) = parse(&[
        (
            "shop/encore.service.json",
            r#"{ "name": "shop", "lang": "typescript" }"#,
        ),
        ("shop/gw/encore.gateway.json", r#"{ "name": "api" }"#),
    ]);
    assert_eq!(diagnostics.len(), 1, "got: {diagnostics:#?}");
    assert!(
        diagnostics[0].contains("overlapping root directories"),
        "{diagnostics:#?}"
    );
}

#[test]
fn a_stock_gateway_may_share_a_services_directory() {
    // An encore.gateway.json has no code, so it may sit beside a service's
    // encore.service.json: how an app whose one service is at its root
    // declares a gateway. The service's resources stay the service's, not
    // infrastructure in the gateway.
    let (metadata, diagnostics) = parse(&[
        (
            "shop/encore.service.json",
            r#"{ "name": "shop", "lang": "typescript" }"#,
        ),
        ("shop/encore.gateway.json", r#"{ "name": "api" }"#),
        (
            "shop/topics.ts",
            r#"import { Topic } from "@encore.dev/sdk/pubsub";

export const orders = new Topic<{ id: string }>("orders", {
  deliveryGuarantee: "at-least-once",
});
"#,
        ),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    assert_eq!(metadata.sole_gateway(), Some("api"));
    assert_eq!(metadata.resources.len(), 1, "{metadata:#?}");
}

#[test]
fn only_declared_gateways_can_be_named() {
    // The declared set is the whole truth, so "api" is not valid unless it is
    // declared.
    let (_metadata, diagnostics) = parse(&[
        ("gw/encore.gateway.json", r#"{ "name": "public" }"#),
        (
            "web/encore.frontend.json",
            r#"{ "name": "web", "lang": "typescript", "gateways": ["api"] }"#,
        ),
    ]);
    assert_eq!(diagnostics.len(), 1, "got: {diagnostics:#?}");
    assert!(
        diagnostics[0].contains("unknown gateway"),
        "{diagnostics:#?}"
    );
    // The message names the gateways that do exist, rather than just rejecting.
    assert!(diagnostics[0].contains("\"public\""), "{diagnostics:#?}");
}

#[test]
fn a_declared_gateway_is_accepted_by_name() {
    let (_metadata, diagnostics) = parse(&[
        ("gw/encore.gateway.json", r#"{ "name": "public" }"#),
        (
            "web/encore.frontend.json",
            r#"{ "name": "web", "lang": "typescript", "gateways": ["public"] }"#,
        ),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
}

#[test]
fn an_app_that_declares_no_gateway_has_none() {
    // Encore adds no default gateway of its own: with no gateway declared,
    // "api" is as unknown as any other name, and there is no sole gateway.
    let (metadata, diagnostics) = parse(&[(
        "web/encore.frontend.json",
        r#"{ "name": "web", "lang": "typescript", "gateways": ["api"] }"#,
    )]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert!(
        diagnostics[0].contains("unknown gateway")
            && diagnostics[0].contains("declares no gateways"),
        "{diagnostics:#?}"
    );
    assert!(metadata.gateways.is_empty());
    assert_eq!(metadata.sole_gateway(), None);
}

#[test]
fn the_sole_gateway_is_the_apps_only_one() {
    // What a call naming no gateway goes through: the app's only gateway,
    // whatever its name or host.
    for (gateways, sole) in [
        (
            &[("a/encore.gateway.json", r#"{ "name": "api" }"#)][..],
            Some("api"),
        ),
        (
            &[("a/encore.gateway.json", r#"{ "name": "public" }"#)],
            Some("public"),
        ),
        (
            &[(
                "edge/encore.service.json",
                r#"{ "name": "edge", "lang": "typescript", "gateway": {} }"#,
            )],
            Some("edge"),
        ),
        // With several, none: a call must name one, `api` included.
        (
            &[
                ("a/encore.gateway.json", r#"{ "name": "api" }"#),
                ("b/encore.gateway.json", r#"{ "name": "admin" }"#),
            ],
            None,
        ),
        (&[], None),
    ] {
        let (metadata, diagnostics) = parse(gateways);
        assert!(diagnostics.is_empty(), "{gateways:?}: {diagnostics:#?}");
        assert_eq!(metadata.sole_gateway(), sole, "{gateways:?}");
    }
}

/// Parse like [`parse`], keeping each diagnostic's code.
fn parse_codes(
    files: &[(&str, &str)],
) -> (
    encore_parser::AppMetadata,
    Vec<(encore_parser::ir::ErrorCode, String)>,
) {
    let inputs = files
        .iter()
        .map(|(path, text)| {
            let role = encore_parser::file_role(std::path::Path::new(path))
                .unwrap_or_else(|| panic!("unclassifiable test path {path:?}"));
            FileInput::new(*path, *text, role)
        })
        .collect();
    let (metadata, diagnostics) = parse_app(inputs);
    let diagnostics = diagnostics
        .into_iter()
        .map(|d| (d.code, d.message))
        .collect();
    (metadata, diagnostics)
}

const EDGE_SERVICE: &str = r#"{
    "name": "edge",
    "lang": "typescript",
    "gateway": {
        "cors": { "allow_origins_with_credentials": ["https://app.example.com"] }
    }
}"#;

#[test]
fn a_service_hosted_gateway_is_one_of_the_apps_gateways() {
    use encore_parser::ir::GatewayHost;

    let (metadata, diagnostics) = parse(&[
        ("edge/encore.service.json", EDGE_SERVICE),
        (
            "gateways/admin/encore.gateway.json",
            r#"{ "name": "admin" }"#,
        ),
        (
            "web/encore.frontend.json",
            r#"{ "name": "web", "lang": "typescript", "gateways": ["edge", "admin"] }"#,
        ),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");

    // The service is a service, and its gateway is a gateway named after it,
    // rooted where it is.
    assert_eq!(metadata.services.len(), 1);
    let edge = metadata
        .gateways
        .iter()
        .find(|g| g.name == "edge")
        .expect("the edge gateway");
    assert_eq!(edge.host, GatewayHost::Service("edge".to_string()));
    assert_eq!(edge.root_dir, "edge");
    assert_eq!(
        edge.cors_policy().unwrap().allow_origins_with_credentials,
        ["https://app.example.com"]
    );
    let admin = metadata
        .gateways
        .iter()
        .find(|g| g.name == "admin")
        .expect("the admin gateway");
    assert_eq!(admin.host, GatewayHost::Stock);
    // The frontend listing both is each one's.
    assert_eq!(edge.frontends, ["web"]);
    assert_eq!(admin.frontends, ["web"]);
    // Two gateways: neither is the app's sole one.
    assert_eq!(metadata.sole_gateway(), None);
}

#[test]
fn a_service_hosted_gateway_is_the_only_gateway() {
    // Hosting a gateway declares one, and only that one.
    let (_, diagnostics) = parse(&[
        ("edge/encore.service.json", EDGE_SERVICE),
        (
            "web/encore.frontend.json",
            r#"{ "name": "web", "lang": "typescript", "gateways": ["api"] }"#,
        ),
    ]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert!(
        diagnostics[0].contains("unknown gateway") && diagnostics[0].contains("\"edge\""),
        "{diagnostics:#?}"
    );
}

#[test]
fn a_stock_gateway_may_not_take_a_services_name() {
    use encore_parser::ir::ErrorCode;

    let (_, diagnostics) = parse_codes(&[
        (
            "users/encore.service.json",
            r#"{ "name": "users", "lang": "typescript" }"#,
        ),
        (
            "gateways/users/encore.gateway.json",
            r#"{ "name": "users" }"#,
        ),
    ]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].0, ErrorCode::GatewayNameTaken);
    assert!(
        diagnostics[0].1.contains("\"gateway\" section"),
        "it says how to give the service the gateway: {diagnostics:#?}"
    );

    // The same name declared both ways is one clash, reported once, rather
    // than also a duplicate gateway.
    let (_, diagnostics) = parse_codes(&[
        ("edge/encore.service.json", EDGE_SERVICE),
        ("gateways/edge/encore.gateway.json", r#"{ "name": "edge" }"#),
    ]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].0, ErrorCode::GatewayNameTaken);
    assert!(
        diagnostics[0].1.contains("already hosts a gateway"),
        "{diagnostics:#?}"
    );
}

#[test]
fn a_service_may_be_named_api() {
    // A service named `api` is too common to break.
    let (metadata, diagnostics) = parse(&[(
        "api/encore.service.json",
        r#"{ "name": "api", "lang": "typescript" }"#,
    )]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    assert_eq!(metadata.sole_gateway(), None);

    // A service named `api` beside a gateway of another name is fine too.
    let (_, diagnostics) = parse(&[
        (
            "api/encore.service.json",
            r#"{ "name": "api", "lang": "typescript" }"#,
        ),
        ("edge/encore.service.json", EDGE_SERVICE),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");

    // But declaring a gateway named `api` once a service has that name is
    // not.
    let (_, diagnostics) = parse_codes(&[
        (
            "api/encore.service.json",
            r#"{ "name": "api", "lang": "typescript" }"#,
        ),
        ("gateways/api/encore.gateway.json", r#"{ "name": "api" }"#),
    ]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(
        diagnostics[0].0,
        encore_parser::ir::ErrorCode::GatewayNameTaken
    );
}

#[test]
fn gateways_of_both_hosts_need_no_default() {
    let (metadata, diagnostics) = parse_codes(&[
        ("edge/encore.service.json", EDGE_SERVICE),
        (
            "gateways/public/encore.gateway.json",
            r#"{ "name": "public" }"#,
        ),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    assert_eq!(metadata.gateways.len(), 2);
    assert_eq!(metadata.sole_gateway(), None);
}

#[test]
fn a_gateway_service_declares_no_api() {
    let (_, diagnostics) = parse_codes(&[(
        "edge/encore.service.json",
        r#"{
            "name": "edge",
            "lang": "typescript",
            "gateway": {},
            "api": {"specs": [{"type": "http", "prefix": "/edge"}]}
        }"#,
    )]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(
        diagnostics[0].0,
        encore_parser::ir::ErrorCode::GatewayServiceInbound
    );
    assert!(diagnostics[0].1.contains("\"api\""), "{diagnostics:#?}");
}

#[test]
fn a_gateway_service_declares_no_cron_jobs() {
    let (_, diagnostics) = parse_codes(&[
        ("edge/encore.service.json", EDGE_SERVICE),
        (
            "edge/jobs.ts",
            r#"import { CronJob } from "@encore.dev/sdk/cron";

export const cleanup = new CronJob("cleanup", { path: "/cleanup", every: "1h" });
"#,
        ),
    ]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(
        diagnostics[0].0,
        encore_parser::ir::ErrorCode::GatewayServiceInbound
    );
    assert!(diagnostics[0].1.contains("cron job"), "{diagnostics:#?}");
}

#[test]
fn a_gateway_service_declares_infrastructure_like_any_service() {
    // The infra-free rule is a stock gateway's; a gateway service's secrets,
    // databases and subscriptions are its own.
    let (metadata, diagnostics) = parse(&[
        ("edge/encore.service.json", EDGE_SERVICE),
        (
            "edge/infra.ts",
            r#"import { secret } from "@encore.dev/sdk/config";
import { Topic, Subscription } from "@encore.dev/sdk/pubsub";

const signingKey = secret("SigningKey");

export const usage = new Topic<{ id: string }>("usage", {
  deliveryGuarantee: "at-least-once",
});

export const revocations = new Subscription(usage, "revocations", {
  handler: async () => {},
});
"#,
        ),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    assert_eq!(metadata.resources.len(), 3, "{metadata:#?}");

    // A stock gateway's root stays infra-free.
    let (_, diagnostics) = parse_codes(&[
        ("gw/encore.gateway.json", r#"{ "name": "public" }"#),
        (
            "gw/infra.ts",
            r#"import { Topic } from "@encore.dev/sdk/pubsub";

export const usage = new Topic<{ id: string }>("usage", {
  deliveryGuarantee: "at-least-once",
});
"#,
        ),
    ]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(
        diagnostics[0].0,
        encore_parser::ir::ErrorCode::GatewayInfraResource
    );
}

/// Encore v1's `global_cors` is read by nothing: an app that still has it is
/// warned, at the key, and pointed at a gateway's `cors`.
#[test]
fn global_cors_is_deprecated() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("encore.app.json"),
        "{\n  \"id\": \"app\",\n  \"global_cors\": { \"allow_headers\": [\"x-tenant\"] }\n}\n",
    )
    .unwrap();
    let out = encore_parser::session::ParseSession::seed(dir.path().to_path_buf()).output();
    let warning = out
        .diagnostics
        .iter()
        .find(|d| d.code == encore_parser::ir::ErrorCode::DeprecatedConfig)
        .expect("a deprecation warning");
    assert_eq!(warning.severity, encore_parser::ir::Severity::Warning);
    assert!(
        warning.message.contains("encore.gateway.json"),
        "{}",
        warning.message
    );
}
