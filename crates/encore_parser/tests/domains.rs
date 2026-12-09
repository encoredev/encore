//! Domains (`encore.domain.json`) and the tags of domains and services: how
//! domains nest, what is in each, and how both reach the meta v2 proto.

use encore_parser::{Database, FileInput, app_metadata_to_proto, build_workspace, parse_app};

/// Parse an app made up of the given `(path, contents)` files, classified by
/// filename like real discovery.
fn inputs(files: &[(&str, &str)]) -> Vec<FileInput> {
    files
        .iter()
        .map(|(path, text)| {
            let role = encore_parser::file_role(std::path::Path::new(path))
                .unwrap_or_else(|| panic!("unclassifiable test path {path:?}"));
            FileInput::new(*path, *text, role)
        })
        .collect()
}

fn parse(files: &[(&str, &str)]) -> (encore_parser::AppMetadata, Vec<String>) {
    let (metadata, diagnostics) = parse_app(inputs(files));
    let messages = diagnostics.into_iter().map(|d| d.message).collect();
    (metadata, messages)
}

const INVOICES: &str = r#"
import { Topic } from "@encore.dev/sdk/pubsub";
export const paid = new Topic<{ id: string }>("invoice-paid", {
  deliveryGuarantee: "at-least-once",
});
"#;

const VAULT: &str = r#"
import { Bucket } from "@encore.dev/sdk/storage/objects";
export const cards = new Bucket("cards");
"#;

const USERS: &str = r#"
import { Bucket } from "@encore.dev/sdk/storage/objects";
export const avatars = new Bucket("avatars");
"#;

/// Two top-level domains, one with a system in it, and a service in none.
fn app() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "/app/billing/encore.domain.json",
            r#"{ "name": "billing", "description": "Money in.", "tags": { "data": "pci" } }"#,
        ),
        (
            "/app/billing/invoices/encore.service.json",
            r#"{ "name": "invoices", "lang": "typescript", "tags": { "tier": "core" } }"#,
        ),
        ("/app/billing/invoices/topics.ts", INVOICES),
        (
            "/app/billing/payments/encore.domain.json",
            r#"{ "name": "payments", "tags": { "kind": "system" } }"#,
        ),
        (
            "/app/billing/payments/vault/encore.service.json",
            r#"{ "name": "vault", "lang": "typescript" }"#,
        ),
        ("/app/billing/payments/vault/cards.ts", VAULT),
        // A domain whose directory is its one service's.
        (
            "/app/identity/encore.domain.json",
            r#"{ "name": "identity" }"#,
        ),
        (
            "/app/identity/encore.service.json",
            r#"{ "name": "users", "lang": "typescript" }"#,
        ),
        ("/app/identity/avatars.ts", USERS),
        (
            "/app/tools/encore.service.json",
            r#"{ "name": "tools", "lang": "typescript" }"#,
        ),
    ]
}

#[test]
fn domains_nest_and_hold_what_is_declared_under_them() {
    let (metadata, diagnostics) = parse(&app());
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");

    let domains: Vec<(&str, Option<&str>)> = metadata
        .domains
        .iter()
        .map(|d| (d.id.as_str(), d.parent.as_deref()))
        .collect();
    assert_eq!(
        domains,
        [
            ("billing", None),
            ("billing/payments", Some("billing")),
            ("identity", None),
        ]
    );
    let billing = &metadata.domains[0];
    assert_eq!(billing.doc.as_deref(), Some("Money in."));
    assert_eq!(billing.tags["data"], "pci");
    assert_eq!(billing.root_dir, "/app/billing");

    let service_domain = |name: &str| {
        metadata
            .services
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("service {name}"))
            .domain
            .clone()
    };
    assert_eq!(service_domain("invoices").as_deref(), Some("billing"));
    assert_eq!(service_domain("vault").as_deref(), Some("billing/payments"));
    assert_eq!(service_domain("users").as_deref(), Some("identity"));
    assert_eq!(service_domain("tools"), None);

    let resource_domain = |name: &str| {
        metadata
            .resources
            .iter()
            .find(|r| match &r.resource {
                encore_parser::ir::Resource::PubSubTopic(t) => t.name == name,
                encore_parser::ir::Resource::Bucket(b) => b.name == name,
                _ => false,
            })
            .unwrap_or_else(|| panic!("resource {name}"))
            .domain
            .clone()
    };
    assert_eq!(resource_domain("invoice-paid").as_deref(), Some("billing"));
    assert_eq!(
        resource_domain("cards").as_deref(),
        Some("billing/payments")
    );
    assert_eq!(resource_domain("avatars").as_deref(), Some("identity"));

    let invoices = metadata
        .services
        .iter()
        .find(|s| s.name == "invoices")
        .unwrap();
    assert_eq!(invoices.tags["tier"], "core");
}

#[test]
fn domains_and_tags_reach_the_proto() {
    let mut db = Database::new();
    let ws = build_workspace(&mut db, inputs(&app()));
    let metadata = encore_parser::queries::app_metadata(&db, ws);
    let definitions = encore_parser::definitions::definitions(&db, ws);
    let proto = app_metadata_to_proto(&metadata, &[], &[], &[], definitions);
    let r = proto.data.resources.as_ref().expect("resources");

    let payments = &r.domains["billing/payments"];
    assert_eq!(payments.id, "billing/payments");
    assert_eq!(payments.name, "payments");
    assert_eq!(payments.parent, "billing");
    assert_eq!(payments.tags["kind"], "system");
    assert!(payments.defined_at.is_some());
    assert!(payments.root_dir.is_some());
    assert_eq!(r.domains["billing"].parent, "");
    assert_eq!(r.domains["billing"].doc.as_deref(), Some("Money in."));

    let invoices = r.services["invoices"].def.as_ref().expect("a def");
    assert_eq!(invoices.domain, "billing");
    assert_eq!(invoices.tags["tier"], "core");
    assert_eq!(r.services["tools"].def.as_ref().unwrap().domain, "");

    let topic = r.pubsub_topics["invoice-paid"].def.as_ref().expect("a def");
    assert_eq!(topic.domain, "billing");
    let cards = r.buckets["cards"].def.as_ref().expect("a def");
    assert_eq!(cards.domain, "billing/payments");
}

#[test]
fn domains_beside_each_other_need_their_own_names() {
    let (metadata, diagnostics) = parse(&[
        ("/app/a/encore.domain.json", r#"{ "name": "billing" }"#),
        ("/app/b/encore.domain.json", r#"{ "name": "billing" }"#),
        // The same name in different domains is two domains.
        (
            "/app/a/reports/encore.domain.json",
            r#"{ "name": "reports" }"#,
        ),
        ("/app/c/encore.domain.json", r#"{ "name": "c" }"#),
        (
            "/app/c/reports/encore.domain.json",
            r#"{ "name": "reports" }"#,
        ),
    ]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert!(
        diagnostics[0].contains("domain \"billing\" is already declared"),
        "{diagnostics:#?}"
    );
    let ids: Vec<&str> = metadata.domains.iter().map(|d| d.id.as_str()).collect();
    assert_eq!(ids, ["billing", "billing/reports", "c", "c/reports"]);
}

#[test]
fn a_domain_is_not_inside_a_service() {
    let (metadata, diagnostics) = parse(&[
        (
            "/app/svc/encore.service.json",
            r#"{ "name": "svc", "lang": "typescript" }"#,
        ),
        (
            "/app/svc/inner/encore.domain.json",
            r#"{ "name": "inner" }"#,
        ),
    ]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert!(
        diagnostics[0].contains("inside the directory of service \"svc\""),
        "{diagnostics:#?}"
    );
    assert!(metadata.domains.is_empty());
    assert_eq!(metadata.services[0].domain, None);
}

#[test]
fn reports_invalid_domain_and_service_files() {
    let (_metadata, diagnostics) = parse(&[
        (
            "/app/a/encore.domain.json",
            r#"{ "name": "a", "exports": [] }"#,
        ),
        ("/app/b/encore.domain.json", r#"{ }"#),
        (
            "/app/c/encore.domain.json",
            r#"{ "name": "c", "tags": { "Data": "pci" } }"#,
        ),
        (
            "/app/d/encore.service.json",
            r#"{ "name": "d", "lang": "typescript", "tags": { "encore-x": "" } }"#,
        ),
    ]);
    assert_eq!(diagnostics.len(), 4, "{diagnostics:#?}");
    assert!(diagnostics.iter().any(|m| m.contains("exports")));
    assert!(diagnostics.iter().any(|m| m.contains("non-empty \"name\"")));
    assert!(
        diagnostics
            .iter()
            .any(|m| m.contains("invalid tag key \"Data\""))
    );
    assert!(diagnostics.iter().any(|m| m.contains("reserved")));
}

/// A frontend's and a gateway's tags are their files', and they are in the
/// domain around their directory. A gateway a service hosts is the service:
/// its tags and domain are the service's.
#[test]
fn frontends_and_gateways_have_tags_and_a_domain() {
    let files = [
        ("/app/shop/encore.domain.json", r#"{ "name": "shop" }"#),
        (
            "/app/shop/web/encore.frontend.json",
            r#"{ "name": "web", "lang": "typescript", "tags": { "audience": "public" } }"#,
        ),
        (
            "/app/shop/edge/encore.gateway.json",
            r#"{ "name": "edge", "tags": { "exposure": "internet" } }"#,
        ),
        (
            "/app/admin/encore.service.json",
            r#"{ "name": "admin", "lang": "typescript", "gateway": {}, "tags": { "team": "ops" } }"#,
        ),
    ];
    let (metadata, diagnostics) = parse(&files);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");

    let web = &metadata.frontends[0];
    assert_eq!(web.tags["audience"], "public");
    assert_eq!(web.domain.as_deref(), Some("shop"));
    let gateway = |name: &str| {
        metadata
            .gateways
            .iter()
            .find(|g| g.name == name)
            .unwrap_or_else(|| panic!("gateway {name}"))
    };
    assert_eq!(gateway("edge").tags["exposure"], "internet");
    assert_eq!(gateway("edge").domain.as_deref(), Some("shop"));
    assert_eq!(gateway("admin").tags["team"], "ops");
    assert_eq!(gateway("admin").domain, None);

    let mut db = Database::new();
    let ws = build_workspace(&mut db, inputs(&files));
    let metadata = encore_parser::queries::app_metadata(&db, ws);
    let definitions = encore_parser::definitions::definitions(&db, ws);
    let proto = app_metadata_to_proto(&metadata, &[], &[], &[], definitions);
    let r = proto.data.resources.as_ref().expect("resources");
    let web = r.frontends["web"].def.as_ref().expect("a def");
    assert_eq!(web.domain, "shop");
    assert_eq!(web.tags["audience"], "public");
    assert_eq!(r.gateways["edge"].domain, "shop");
    assert_eq!(r.gateways["edge"].tags["exposure"], "internet");
    assert_eq!(r.gateways["admin"].tags["team"], "ops");
}

#[test]
fn reports_invalid_tags_of_frontends_and_gateways() {
    let (_metadata, diagnostics) = parse(&[
        (
            "/app/web/encore.frontend.json",
            r#"{ "name": "web", "lang": "typescript", "tags": { "Audience": "public" } }"#,
        ),
        (
            "/app/edge/encore.gateway.json",
            r#"{ "name": "edge", "tags": { "exposure": 1 } }"#,
        ),
    ]);
    assert_eq!(diagnostics.len(), 2, "{diagnostics:#?}");
    assert!(
        diagnostics
            .iter()
            .any(|m| m.contains("invalid tag key \"Audience\""))
    );
    assert!(
        diagnostics
            .iter()
            .any(|m| m.contains("tag \"exposure\" must be a string"))
    );
}
