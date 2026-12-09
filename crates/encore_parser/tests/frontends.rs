//! End-to-end extraction, validation, and proto-conversion tests for
//! frontends declared by `encore.frontend.json` files and by services'
//! `frontend` sections.

use encore_parser::{FileInput, app_metadata_to_proto, parse_app};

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
fn extracts_frontends() {
    let (metadata, diagnostics) = parse(&[
        (
            "web/encore.frontend.json",
            r#"{ "name": "web", "lang": "typescript" }"#,
        ),
        (
            "admin/encore.frontend.json",
            r#"{ "name": "admin", "lang": "typescript", "dev": { "script": "start" } }"#,
        ),
    ]);
    assert!(
        diagnostics.is_empty(),
        "unexpected diagnostics: {diagnostics:#?}"
    );
    insta::assert_yaml_snapshot!(metadata.frontends);
}

#[test]
fn reports_invalid_frontend_config() {
    let (_metadata, diagnostics) = parse(&[
        (
            "bad/encore.frontend.json",
            r#"{ "name": "x", "lang": "typescript", }"#,
        ),
        ("noname/encore.frontend.json", r#"{ }"#),
        ("nolang/encore.frontend.json", r#"{ "name": "z" }"#),
        (
            "badlang/encore.frontend.json",
            r#"{ "name": "y", "lang": "cobol" }"#,
        ),
        // Server-side code is a service's.
        (
            "ssr/encore.frontend.json",
            r#"{ "name": "ssr", "lang": "typescript", "server": {} }"#,
        ),
    ]);
    assert_eq!(diagnostics.len(), 5, "got: {diagnostics:#?}");
    assert!(diagnostics[0].starts_with("invalid encore.frontend.json:"));
    assert!(diagnostics[1].contains("non-empty \"name\""));
    assert!(diagnostics[2].contains("must set \"lang\""));
    assert!(diagnostics[3].contains("unknown variant `cobol`"));
    assert!(diagnostics[4].contains("is hosted by a service"));
}

#[test]
fn reports_unknown_gateways() {
    // Both declaration sites: a file frontend and a frontend-hosting service.
    let (_metadata, diagnostics) = parse(&[
        ("gateway/encore.gateway.json", r#"{ "name": "api" }"#),
        (
            "web/encore.frontend.json",
            r#"{ "name": "web", "lang": "typescript", "gateways": ["api", "admin"] }"#,
        ),
        (
            "shop/encore.service.json",
            r#"{ "name": "shop", "lang": "typescript", "frontend": { "gateways": ["internal"] } }"#,
        ),
    ]);
    assert_eq!(diagnostics.len(), 2, "got: {diagnostics:#?}");
    assert!(
        diagnostics
            .iter()
            .any(|m| m.contains("\"web\"") && m.contains("\"admin\""))
    );
    assert!(
        diagnostics
            .iter()
            .any(|m| m.contains("\"shop\"") && m.contains("\"internal\""))
    );
}

#[test]
fn frontend_gateways_parse_at_both_sites() {
    let (metadata, diagnostics) = parse(&[
        ("gateway/encore.gateway.json", r#"{ "name": "api" }"#),
        (
            "web/encore.frontend.json",
            r#"{ "name": "web", "lang": "typescript", "gateways": ["api"] }"#,
        ),
        (
            "shop/encore.service.json",
            r#"{ "name": "shop", "lang": "typescript", "frontend": { "gateways": ["api"] } }"#,
        ),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let web = metadata.frontends.iter().find(|f| f.name == "web").unwrap();
    assert_eq!(web.gateways, vec!["api"]);
    let shop = metadata.services.iter().find(|s| s.name == "shop").unwrap();
    assert_eq!(shop.frontend.as_ref().unwrap().gateways, vec!["api"]);
}

#[test]
fn reports_duplicate_frontend_names() {
    // A file frontend colliding with another file frontend, and with a
    // frontend-hosting service.
    let (_metadata, diagnostics) = parse(&[
        (
            "a/encore.frontend.json",
            r#"{ "name": "web", "lang": "typescript" }"#,
        ),
        (
            "b/encore.frontend.json",
            r#"{ "name": "web", "lang": "typescript" }"#,
        ),
        (
            "c/encore.service.json",
            r#"{ "name": "web", "lang": "typescript", "frontend": {} }"#,
        ),
    ]);
    assert_eq!(
        diagnostics,
        vec![
            "frontend \"web\" is already defined".to_string(),
            "frontend \"web\" is already defined".to_string(),
        ]
    );
}

/// Services, gateways and frontends are one namespace: a file frontend may
/// take neither a service's name nor a stock gateway's.
#[test]
fn reports_a_frontend_with_a_service_or_gateway_name() {
    let taken = |kind: &str| {
        vec![format!(
            "frontend \"web\" conflicts with a {kind} of the same name; services, gateways, \
             and frontends share a single namespace, so rename one of them"
        )]
    };
    let (_metadata, diagnostics) = parse(&[
        (
            "a/encore.frontend.json",
            r#"{ "name": "web", "lang": "typescript" }"#,
        ),
        (
            "b/encore.service.json",
            r#"{ "name": "web", "lang": "go" }"#,
        ),
    ]);
    assert_eq!(diagnostics, taken("service"));

    let (_metadata, diagnostics) = parse(&[
        (
            "a/encore.frontend.json",
            r#"{ "name": "web", "lang": "typescript" }"#,
        ),
        ("gateways/web/encore.gateway.json", r#"{ "name": "web" }"#),
    ]);
    assert_eq!(diagnostics, taken("gateway"));

    // An app that declares no gateway has none to clash with.
    let (_metadata, diagnostics) = parse(&[(
        "a/encore.frontend.json",
        r#"{ "name": "api", "lang": "typescript" }"#,
    )]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
}

#[test]
fn reports_overlapping_roots() {
    // A frontend nested inside a service root (and vice versa) is an error;
    // siblings are fine.
    let (_metadata, diagnostics) = parse(&[
        (
            "app/encore.service.json",
            r#"{ "name": "app", "lang": "typescript" }"#,
        ),
        (
            "app/web/encore.frontend.json",
            r#"{ "name": "web", "lang": "typescript" }"#,
        ),
    ]);
    assert_eq!(diagnostics.len(), 1, "got: {diagnostics:#?}");
    assert!(diagnostics[0].contains("overlapping root directories"));

    let (_metadata, diagnostics) = parse(&[
        (
            "web/encore.frontend.json",
            r#"{ "name": "web", "lang": "typescript" }"#,
        ),
        (
            "web/api/encore.service.json",
            r#"{ "name": "api", "lang": "go" }"#,
        ),
    ]);
    assert_eq!(diagnostics.len(), 1, "got: {diagnostics:#?}");
    assert!(diagnostics[0].contains("overlapping root directories"));

    let (_metadata, diagnostics) = parse(&[
        (
            "web/encore.frontend.json",
            r#"{ "name": "web", "lang": "typescript" }"#,
        ),
        (
            "web/admin/encore.frontend.json",
            r#"{ "name": "admin", "lang": "typescript" }"#,
        ),
    ]);
    assert_eq!(diagnostics.len(), 1, "got: {diagnostics:#?}");
    assert!(diagnostics[0].contains("overlapping root directories"));

    let (_metadata, diagnostics) = parse(&[
        (
            "web/encore.frontend.json",
            r#"{ "name": "web", "lang": "typescript" }"#,
        ),
        (
            "api/encore.service.json",
            r#"{ "name": "api", "lang": "go" }"#,
        ),
    ]);
    assert!(diagnostics.is_empty(), "siblings: {diagnostics:#?}");
}

#[test]
fn reports_infra_resources_under_a_frontend_root() {
    // Declaring a resource under a frontend root is an error; the same
    // declaration under a frontend-hosting *service* is fine (that is the
    // whole point of the service host).
    let bucket_ts = r#"
        import { Bucket } from "@encore.dev/sdk/storage/objects";
        export const uploads = new Bucket("uploads");
    "#;
    let (_metadata, diagnostics) = parse(&[
        (
            "web/encore.frontend.json",
            r#"{ "name": "web", "lang": "typescript" }"#,
        ),
        ("web/src/uploads.ts", bucket_ts),
    ]);
    assert_eq!(diagnostics.len(), 1, "got: {diagnostics:#?}");
    assert!(
        diagnostics[0].contains("infrastructure resources cannot be declared in frontend \"web\""),
        "got: {:?}",
        diagnostics[0]
    );

    let (metadata, diagnostics) = parse(&[
        (
            "web/encore.service.json",
            r#"{ "name": "web", "lang": "typescript", "frontend": {} }"#,
        ),
        ("web/src/uploads.ts", bucket_ts),
    ]);
    assert!(
        diagnostics.is_empty(),
        "service-hosted frontends have full infra access: {diagnostics:#?}"
    );
    assert_eq!(metadata.resources.len(), 1);
}

#[test]
fn converts_frontends_to_proto() {
    let (metadata, diagnostics) = parse(&[
        (
            "web/encore.frontend.json",
            r#"{ "name": "web", "lang": "typescript" }"#,
        ),
        (
            "shop/encore.service.json",
            r#"{ "name": "shop", "lang": "typescript", "frontend": {} }"#,
        ),
        (
            "api/encore.service.json",
            r#"{ "name": "api", "lang": "go" }"#,
        ),
    ]);
    assert!(
        diagnostics.is_empty(),
        "unexpected diagnostics: {diagnostics:#?}"
    );

    let proto = app_metadata_to_proto(&metadata, &[], &[], &[], &Default::default());
    let r = proto.data.resources.expect("resources");

    // Every web surface appears in the frontends map — file-declared and
    // service-hosted alike; a plain service does not.
    assert_eq!(r.frontends.len(), 2);
    assert_eq!(r.services.len(), 2);

    use encore_parser::metapb::frontend::Host;
    let host = |name: &str| r.frontends[name].host.clone().expect("host");
    assert!(matches!(host("web"), Host::Static(_)));
    assert!(matches!(host("shop"), Host::Service(ref s) if s == "shop"));

    // The def carries language and a resolvable root dir.
    use encore_parser::metapb::Lang;
    let web_def = r.frontends["web"].def.as_ref().expect("frontend def");
    assert_eq!(web_def.language, Lang::Typescript as i32);
    let index = proto.repo.source_index.as_ref().expect("source index");
    assert_eq!(
        encore_parser::source_index::resolve(index, web_def.root_dir.as_ref().unwrap()),
        Some(std::path::PathBuf::from("web"))
    );
}
