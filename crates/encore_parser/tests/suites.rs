//! System test suites (`encore.systest.json`): what marks one, what its code
//! may do that code outside every service may not, and what it may not.

use std::fs;
use std::path::Path;

use encore_parser::ir::{ErrorCode, Operation, ResourceKind, ServiceLang};
use encore_parser::session::ParseSession;
use encore_parser::testing::native_path;
use encore_parser::{AppMetadata, FileInput, parse_app};

/// Parse an app made up of the given `(path, contents)` files, classified by
/// filename like real discovery.
fn parse(files: &[(&str, &str)]) -> (AppMetadata, Vec<(ErrorCode, String)>) {
    let inputs = files
        .iter()
        .map(|(path, text)| {
            let role = encore_parser::file_role(Path::new(path))
                .unwrap_or_else(|| panic!("unclassifiable test path {path:?}"));
            FileInput::new(native_path(path), *text, role)
        })
        .collect();
    let (metadata, diagnostics) = parse_app(inputs);
    let diagnostics = diagnostics
        .into_iter()
        .map(|d| (d.code, d.message))
        .collect();
    (metadata, diagnostics)
}

const ORDERS: &str = r#"{ "name": "orders", "lang": "typescript" }"#;
const BILLING: &str = r#"{ "name": "billing", "lang": "typescript" }"#;

const BILLING_DB: &str = r#"
import { Database } from "@encore.dev/sdk/storage/postgres";
export const db = new Database("billing");
"#;

const ORDERS_TOPIC: &str = r#"
import { Topic } from "@encore.dev/sdk/pubsub";
export const placed = new Topic<{ id: string }>("order-placed", {
  deliveryGuarantee: "at-least-once",
});
"#;

/// A test that reads billing's database by name, publishes to orders' topic
/// through its declaration, and looks up a service's URL.
const CHECKOUT_TEST: &str = r#"
import { Database } from "@encore.dev/sdk/storage/postgres";
import { service } from "@encore.dev/sdk/env";
import { placed } from "../orders/topics";

const billing = Database.named("billing");

export async function check() {
  await fetch(`${service("orders").url}/orders`, { method: "POST" });
  await placed.publish({ id: "1" });
  return billing.queryRow`SELECT count(*) FROM charges`;
}
"#;

/// Two services and a suite beside them.
fn app(suite: &'static str) -> Vec<(&'static str, &'static str)> {
    vec![
        ("/app/orders/encore.service.json", ORDERS),
        ("/app/orders/topics.ts", ORDERS_TOPIC),
        ("/app/billing/encore.service.json", BILLING),
        ("/app/billing/db.ts", BILLING_DB),
        ("/app/systemtests/encore.systest.json", suite),
        (
            "/app/systemtests/package.json",
            r#"{ "name": "systemtests" }"#,
        ),
        ("/app/systemtests/checkout.test.ts", CHECKOUT_TEST),
    ]
}

#[test]
fn an_empty_file_marks_a_suite_named_and_typed_by_its_directory() {
    let (meta, diagnostics) = parse(&app("{}"));
    assert_eq!(diagnostics, vec![]);
    assert_eq!(meta.suites.len(), 1);
    let suite = &meta.suites[0];
    assert_eq!(suite.name, "systemtests");
    assert_eq!(suite.lang, ServiceLang::TypeScript);
    assert_eq!(suite.root_dir, native_path("/app/systemtests"));
    assert_eq!(suite.clients, None);
}

#[test]
fn a_suite_s_language_is_the_nearest_project_file_s() {
    let suite_of = |files: &[(&str, &str)]| {
        let mut all = vec![("/app/systemtests/e2e/encore.systest.json", "{}")];
        all.extend_from_slice(files);
        parse(&all)
    };
    // A Go app is most often one module, whose go.mod is at its root.
    let (meta, diagnostics) = suite_of(&[("/app/go.mod", "module app\n\ngo 1.25\n")]);
    assert_eq!(diagnostics, vec![]);
    assert_eq!(meta.suites[0].lang, ServiceLang::Go);

    // The nearest says, not the ones above it.
    let (meta, diagnostics) = suite_of(&[
        ("/app/go.mod", "module app\n\ngo 1.25\n"),
        ("/app/systemtests/package.json", r#"{ "name": "tests" }"#),
    ]);
    assert_eq!(diagnostics, vec![]);
    assert_eq!(meta.suites[0].lang, ServiceLang::TypeScript);

    let (meta, diagnostics) = suite_of(&[]);
    assert!(meta.suites.is_empty());
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    assert_eq!(diagnostics[0].0, ErrorCode::InvalidSuite);
    assert!(
        diagnostics[0].1.contains("this or any parent directory"),
        "{diagnostics:?}"
    );
}

#[test]
fn a_suite_s_code_uses_any_resource_and_names_any_service() {
    let (meta, diagnostics) = parse(&app("{}"));
    assert_eq!(diagnostics, vec![]);

    // What it uses is recorded as the suite's, and grants no service anything.
    assert!(meta.usage.is_empty(), "{:#?}", meta.usage);
    assert_eq!(meta.suite_usage.len(), 1);
    let usage = &meta.suite_usage[0];
    assert_eq!(usage.suite, "systemtests");
    let used: Vec<(&str, &[Operation])> = usage
        .resources
        .iter()
        .map(|r| (r.resource.name.as_str(), r.operations.as_slice()))
        .collect();
    assert_eq!(used.len(), 2, "{used:?}");
    assert_eq!(used[0].0, "order-placed");
    assert_eq!(used[0].1, [Operation::Publish]);
    assert_eq!(used[1].0, "billing");
    // With no `clients`, it has a client for every service.
    assert_eq!(usage.services, ["billing", "orders"]);
}

#[test]
fn the_clients_it_lists_and_the_services_it_names_are_what_it_reaches() {
    let (meta, diagnostics) = parse(&app(r#"{ "clients": ["billing"], "start": ["orders"] }"#));
    assert_eq!(diagnostics, vec![]);
    // `orders` by the URL lookup in its code, `billing` as a client.
    assert_eq!(meta.suite_usage[0].services, ["billing", "orders"]);
    assert_eq!(meta.suites[0].start, ["orders"]);

    let mut files = app(r#"{ "clients": [] }"#);
    files.pop();
    let (meta, diagnostics) = parse(&files);
    assert_eq!(diagnostics, vec![]);
    assert!(meta.suite_usage[0].services.is_empty());
}

#[test]
fn code_outside_services_and_suites_is_still_refused() {
    let mut files = app("{}");
    files.push(("/app/lib/checkout.ts", CHECKOUT_TEST));
    let (_, diagnostics) = parse(&files);
    let codes: Vec<ErrorCode> = diagnostics.iter().map(|(code, _)| *code).collect();
    assert!(
        codes.contains(&ErrorCode::ResourceUsedOutsideService),
        "{diagnostics:#?}"
    );
    assert!(
        codes.contains(&ErrorCode::InvalidServiceRef),
        "{diagnostics:#?}"
    );
    assert!(
        diagnostics
            .iter()
            .all(|(_, m)| m.contains("outside any service")),
        "{diagnostics:#?}"
    );
}

/// A suite reads any service's config, but not one whose name two services
/// each have their own config of: its tests run as neither.
#[test]
fn a_suite_reads_no_config_two_services_each_have_their_own_of() {
    const LIMITS: &str = r#"
import { config } from "@encore.dev/sdk/config";
export const limits = config<{ max: number }>("limits");
"#;
    const READS: &str = r#"
import { limits } from "../orders/limits";
export function max() { return limits().max; }
"#;
    // One service's own config is the suite's to read.
    let mut files = app("{}");
    files.push(("/app/orders/limits.ts", LIMITS));
    files.push(("/app/systemtests/limits.test.ts", READS));
    let (_, diagnostics) = parse(&files);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");

    // With another service's of the same name, it is not said whose.
    files.push(("/app/billing/limits.ts", LIMITS));
    let (_, diagnostics) = parse(&files);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    let (code, message) = &diagnostics[0];
    assert_eq!(*code, ErrorCode::InvalidResourceUsage);
    assert!(
        message.starts_with(
            "config \"limits\" is read in system test suite \"systemtests\", which is \
             ambiguous because services \"billing\" and \"orders\" each declare their own config \
             with that name"
        ),
        "{message}"
    );
}

/// The same holds for a secret: two services may each have their own under
/// one name, with different values.
#[test]
fn a_suite_reads_no_secret_two_services_each_have_their_own_of() {
    const KEY: &str = r#"
import { secret } from "@encore.dev/sdk/config";
export const stripeKey = secret("StripeKey");
"#;
    const READS: &str = r#"
import { stripeKey } from "../orders/keys";
export function key() { return stripeKey(); }
"#;
    let mut files = app("{}");
    files.push(("/app/orders/keys.ts", KEY));
    files.push(("/app/systemtests/keys.test.ts", READS));
    let (_, diagnostics) = parse(&files);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");

    files.push(("/app/billing/keys.ts", KEY));
    let (_, diagnostics) = parse(&files);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    let (code, message) = &diagnostics[0];
    assert_eq!(*code, ErrorCode::InvalidResourceUsage);
    assert!(
        message.starts_with(
            "secret \"StripeKey\" is used in system test suite \"systemtests\", which is \
             ambiguous because services \"billing\" and \"orders\" each declare their own secret \
             with that name"
        ),
        "{message}"
    );
}

/// Nor a config whose fields read such a secret: the config is one
/// service's, but its secret is read by name in the suite's process.
#[test]
fn a_suite_reads_no_config_whose_secret_two_services_each_have_their_own_of() {
    const SETTINGS: &str = r#"
import { config, secret, type Secret } from "@encore.dev/sdk/config";
export const stripeKey = secret("StripeKey");
interface Stripe {
  endpoint: string;
  apiKey: Secret<"StripeKey">;
}
export const stripe = config<Stripe>("stripe");
"#;
    const KEY: &str = r#"
import { secret } from "@encore.dev/sdk/config";
export const stripeKey = secret("StripeKey");
"#;
    const READS: &str = r#"
import { stripe } from "../orders/settings";
export function endpoint() { return stripe().endpoint; }
"#;
    let mut files = app("{}");
    files.push(("/app/orders/settings.ts", SETTINGS));
    files.push(("/app/systemtests/settings.test.ts", READS));
    let (_, diagnostics) = parse(&files);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");

    files.push(("/app/billing/keys.ts", KEY));
    let (_, diagnostics) = parse(&files);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    let (code, message) = &diagnostics[0];
    assert_eq!(*code, ErrorCode::InvalidResourceUsage);
    assert!(
        message.starts_with(
            "config \"stripe\" is read in system test suite \"systemtests\", and its fields \
             read secret \"StripeKey\", which is ambiguous because services \"billing\" and \
             \"orders\" each declare their own secret with that name"
        ),
        "{message}"
    );
}

/// A suite that reads a config reads the secrets its fields name, as a
/// service does: a shared config only the suite reads is no service's read,
/// so its secrets are no service's either, and the suite's process is given
/// them by what the suite's own usage says.
#[test]
fn a_suite_reading_a_config_reads_the_secrets_of_its_fields() {
    const SETTINGS: &str = r#"
import { config, secret, type Secret } from "@encore.dev/sdk/config";
export const stripeKey = secret("StripeKey", { scope: "shared" });
interface Stripe {
  endpoint: string;
  apiKey: Secret<"StripeKey">;
}
export const stripe = config<Stripe>("stripe", { scope: "shared" });
"#;
    const READS: &str = r#"
import { stripe } from "../orders/settings";
export function endpoint() { return stripe().endpoint; }
"#;
    let mut files = app("{}");
    files.push(("/app/orders/settings.ts", SETTINGS));
    files.push(("/app/systemtests/settings.test.ts", READS));
    let (meta, diagnostics) = parse(&files);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");

    let read = |kind, name: &str| {
        meta.suite_usage[0]
            .resources
            .iter()
            .find(|used| used.resource.kind == kind && used.resource.name == name)
            .map(|used| used.operations.clone())
    };
    assert_eq!(
        read(ResourceKind::Config, "stripe"),
        Some(vec![Operation::ReadConfig])
    );
    assert_eq!(
        read(ResourceKind::Secret, "StripeKey"),
        Some(vec![Operation::ReadSecret])
    );
    // No service reads either.
    assert!(
        meta.usage
            .iter()
            .all(|usage| usage.resources.iter().all(|used| !matches!(
                used.resource.kind,
                ResourceKind::Config | ResourceKind::Secret
            ))),
        "{:#?}",
        meta.usage
    );
}

#[test]
fn a_suite_declares_no_infrastructure() {
    let mut files = app("{}");
    files.push((
        "/app/systemtests/observe.ts",
        r#"
import { Bucket } from "@encore.dev/sdk/storage/objects";
import { Database } from "@encore.dev/sdk/storage/postgres";
export const scratch = new Bucket("scratch");
export const mine = new Database("mine");
"#,
    ));
    let (_, diagnostics) = parse(&files);
    assert_eq!(diagnostics.len(), 2, "{diagnostics:#?}");
    for (code, message) in &diagnostics {
        assert_eq!(*code, ErrorCode::SuiteInfraResource);
        assert!(
            message.contains("system test suite \"systemtests\""),
            "{message}"
        );
    }
    // It says how to refer to one a service declares.
    assert!(
        diagnostics
            .iter()
            .any(|(_, m)| m.contains("`Bucket.named`"))
    );
    assert!(
        diagnostics
            .iter()
            .any(|(_, m)| m.contains("`Database.named`"))
    );
}

#[test]
fn a_suite_is_not_in_a_service_nor_around_one() {
    // In a service: no suite, so its code is the service's.
    let (meta, diagnostics) = parse(&[
        ("/app/orders/encore.service.json", ORDERS),
        ("/app/orders/topics.ts", ORDERS_TOPIC),
        (
            "/app/orders/e2e/encore.systest.json",
            r#"{ "lang": "typescript" }"#,
        ),
    ]);
    assert!(meta.suites.is_empty());
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].0, ErrorCode::OverlappingRoots);
    assert!(
        diagnostics[0]
            .1
            .contains("suite \"e2e\" and service \"orders\""),
        "{}",
        diagnostics[0].1
    );

    // Around one.
    let (meta, diagnostics) = parse(&[
        (
            "/app/encore.systest.json",
            r#"{ "name": "all", "lang": "typescript" }"#,
        ),
        ("/app/orders/encore.service.json", ORDERS),
    ]);
    assert!(meta.suites.is_empty());
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].0, ErrorCode::OverlappingRoots);
}

#[test]
fn a_suite_s_name_is_no_other_suite_s_and_no_service_s() {
    let (meta, diagnostics) = parse(&[
        ("/app/orders/encore.service.json", ORDERS),
        ("/app/a/e2e/encore.systest.json", r#"{ "lang": "go" }"#),
        ("/app/b/e2e/encore.systest.json", r#"{ "lang": "go" }"#),
        (
            "/app/c/encore.systest.json",
            r#"{ "name": "orders", "lang": "go" }"#,
        ),
    ]);
    let codes: Vec<ErrorCode> = diagnostics.iter().map(|(code, _)| *code).collect();
    assert_eq!(
        codes,
        [ErrorCode::DuplicateSuite, ErrorCode::DuplicateSuite]
    );
    assert!(
        diagnostics[0]
            .1
            .contains("conflicts with another suite of the same name"),
        "{}",
        diagnostics[0].1
    );
    assert!(
        diagnostics[1]
            .1
            .contains("conflicts with a service of the same name"),
        "{}",
        diagnostics[1].1
    );
    // The first of a name keeps it.
    let names: Vec<&str> = meta.suites.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["e2e", "orders"]);
}

#[test]
fn the_services_and_gateways_it_names_must_exist() {
    let (_, diagnostics) = parse(&app(
        r#"{ "clients": ["orders", "nope"], "start": ["gone"], "gateways": ["api"] }"#,
    ));
    let codes: Vec<ErrorCode> = diagnostics.iter().map(|(code, _)| *code).collect();
    assert_eq!(
        codes,
        [
            ErrorCode::UnknownDependency,
            ErrorCode::UnknownDependency,
            ErrorCode::UnknownGateway
        ]
    );
    assert!(
        diagnostics[0].1.contains("\"clients\" names \"nope\""),
        "{}",
        diagnostics[0].1
    );
    assert!(
        diagnostics[1].1.contains("\"start\" names \"gone\""),
        "{}",
        diagnostics[1].1
    );
}

#[test]
fn a_malformed_file_is_reported_and_marks_no_suite() {
    let (meta, diagnostics) = parse(&app(r#"{ "client": ["orders"] }"#));
    assert!(meta.suites.is_empty());
    assert_eq!(diagnostics[0].0, ErrorCode::InvalidSuite);
    assert!(
        diagnostics[0].1.contains("unknown field `client`"),
        "{}",
        diagnostics[0].1
    );
    // Its code is then held to the rules of code outside every service.
    assert!(
        diagnostics
            .iter()
            .any(|(code, _)| *code == ErrorCode::ResourceUsedOutsideService)
    );
}

/// Writes `contents` at `root/rel`, creating parent directories.
fn write(root: &Path, rel: &str, contents: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

#[test]
fn editing_a_test_restarts_no_service() {
    // Go files in no module: their imports are not tracked, so code outside
    // every service counts as every service's. A suite's does not.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "encore.app.json", "{}");
    write(
        root,
        "orders/encore.service.json",
        r#"{ "name": "orders", "lang": "go" }"#,
    );
    write(
        root,
        "orders/orders.go",
        "package orders\n\nfunc Place() int { return 1 }\n",
    );
    write(
        root,
        "systemtests/encore.systest.json",
        r#"{ "lang": "go" }"#,
    );
    write(
        root,
        "systemtests/helpers.go",
        "package systemtests\n\nfunc Seed() {}\n",
    );

    let mut session = ParseSession::seed(root.to_path_buf());
    let before = session.output().fingerprints.clone();
    assert_eq!(session.output().metadata.suites.len(), 1);
    assert_eq!(before.entries.len(), 1);

    for (rel, contents) in [
        (
            "systemtests/helpers.go",
            "package systemtests\n\nfunc Seed() int { return 2 }\n",
        ),
        (
            "systemtests/more.go",
            "package systemtests\n\nfunc More() {}\n",
        ),
        (
            "systemtests/encore.systest.json",
            r#"{ "lang": "go", "start": ["orders"] }"#,
        ),
    ] {
        write(root, rel, contents);
        session.apply_changes(&[root.join(rel)]);
        assert_eq!(session.output().fingerprints, before, "after editing {rel}");
    }

    // Code that is nobody's still restarts the service.
    write(root, "lib/lib.go", "package lib\n\nfunc Shared() {}\n");
    session.apply_changes(&[root.join("lib/lib.go")]);
    assert_ne!(session.output().fingerprints, before);
}

#[test]
fn an_overlay_s_suite_is_hidden_and_its_problems_are_its_own() {
    // An app whose one service is at its root: an overlay under its
    // `.encore` is still no service's.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "encore.app.json", "{}");
    write(root, "package.json", r#"{ "name": "shop" }"#);
    write(
        root,
        "encore.service.json",
        r#"{ "name": "shop", "lang": "typescript" }"#,
    );
    write(root, "db.ts", BILLING_DB);

    let mut session = ParseSession::seed(root.to_path_buf());
    let before = session.output().fingerprints.clone();
    assert!(session.output().diagnostics.is_empty());

    let overlay = root.join(".encore/validations/v1");
    write(
        &overlay,
        "encore.systest.json",
        r#"{ "name": "validation-v1", "lang": "typescript" }"#,
    );
    write(
        &overlay,
        "check.test.ts",
        r#"
import { Database } from "@encore.dev/sdk/storage/postgres";
const billing = Database.named("billing");
export const rows = () => billing.queryRow`SELECT 1`;
"#,
    );
    // Not found by the walk: the watcher never sees it either.
    session.apply_changes(std::slice::from_ref(&overlay));
    assert!(session.output().metadata.suites.is_empty());

    session.set_overlays([overlay.clone()]);
    let out = session.output();
    assert_eq!(out.metadata.suites.len(), 1, "{:?}", out.diagnostics);
    let suite = &out.metadata.suites[0];
    assert!(suite.hidden);
    assert_eq!(suite.name, "validation-v1");
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    assert!(out.overlay_diagnostics.is_empty());
    // Its code is the suite's, not the service's around it.
    let usage = &out.metadata.suite_usage;
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].suite, "validation-v1");
    assert_eq!(out.fingerprints, before);

    // A problem in it is the overlay's, not the app's.
    write(
        &overlay,
        "bad.ts",
        r#"
import { Bucket } from "@encore.dev/sdk/storage/objects";
export const b = new Bucket("scratch");
"#,
    );
    session.set_overlays([overlay.clone()]);
    let out = session.output();
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    let problems = &out.overlay_diagnostics[&overlay];
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(problems[0].code, ErrorCode::SuiteInfraResource);
    let files = session.diagnostic_files(&out);
    let bad = &files[problems[0].range.unwrap().file_id as usize];
    assert!(bad.path.ends_with("bad.ts"));
    assert!(bad.text.contains("scratch"));
    assert!(session.secret_declarations().complete);

    // Walking the app again keeps it; taking it away leaves the app as it
    // was.
    session.rescan();
    assert_eq!(session.output().metadata.suites.len(), 1);
    session.set_overlays([]);
    let out = session.output();
    assert!(out.metadata.suites.is_empty());
    assert!(out.overlay_diagnostics.is_empty());
    assert_eq!(out.fingerprints, before);
}

#[test]
fn an_overlay_declares_no_endpoint_of_the_service_around_it() {
    // An app whose one service, on the API Framework, is at its root: an
    // overlay's `api(...)` calls are no endpoints of it, right or wrong.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "encore.app.json", "{}");
    write(root, "package.json", r#"{ "name": "shop" }"#);
    write(
        root,
        "encore.service.json",
        r#"{ "name": "shop", "lang": "typescript", "type": "encore-api" }"#,
    );
    write(
        root,
        "ping.ts",
        r#"
import { api } from "@encore.dev/framework";
export const ping = api({}, async () => {});
"#,
    );

    let mut session = ParseSession::seed(root.to_path_buf());
    let overlay = root.join(".encore/validations/v1");
    write(
        &overlay,
        "encore.systest.json",
        r#"{ "name": "validation-v1", "lang": "typescript" }"#,
    );
    write(
        &overlay,
        "check.test.ts",
        r#"
import { api } from "@encore.dev/framework";
export const leaked = api({}, async () => {});
const unexported = api({}, async () => {});
"#,
    );
    session.set_overlays([overlay.clone()]);
    let out = session.output();
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    assert!(
        out.overlay_diagnostics.is_empty(),
        "{:?}",
        out.overlay_diagnostics
    );
    let endpoints: Vec<&str> = out.metadata.service_apis[0].specs[0]
        .endpoints
        .iter()
        .map(|e| e.name.as_str())
        .collect();
    assert_eq!(endpoints, ["ping"]);
}

#[test]
fn an_overlay_declares_no_go_endpoint_of_the_service_around_it() {
    // The same, for a Go service: an overlay's package is none of its.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write(root, "encore.app.json", "{}");
    write(root, "go.mod", "module example.com/shop\n\ngo 1.22\n");
    write(
        root,
        "encore.service.json",
        r#"{ "name": "shop", "lang": "go", "type": "encore-api" }"#,
    );
    write(
        root,
        "shop.go",
        "package shop\n\nimport (\n\t\"context\"\n\t\"framework.encore.dev/v2/api\"\n)\n\ntype Service struct{}\n\nvar API = api.Service[*Service]{\n\tRoutes: api.Routes[*Service]{\n\t\t\"/shop.Ping\": {Handle: api.Void((*Service).Ping)},\n\t},\n}\n\nfunc (s *Service) Ping(ctx context.Context) error { return nil }\n",
    );

    let mut session = ParseSession::seed(root.to_path_buf());
    let overlay = root.join(".encore/validations/v1");
    write(
        &overlay,
        "encore.systest.json",
        r#"{ "name": "validation-v1", "lang": "go" }"#,
    );
    write(
        &overlay,
        "check.go",
        "package v1\n\nimport (\n\t\"context\"\n\t\"framework.encore.dev/v2/api\"\n)\n\ntype Check struct{}\n\nvar API = api.Service[*Check]{\n\tRoutes: api.Routes[*Check]{\n\t\t\"/leaked\": {Handle: api.Void((*Check).Leaked)},\n\t\t\"/x/{id}\": {Handle: api.Void((*Check).Broken)},\n\t},\n}\n\nfunc (c *Check) Leaked(ctx context.Context) error { return nil }\nfunc (c *Check) Broken(ctx context.Context) error { return nil }\n",
    );
    session.set_overlays([overlay.clone()]);
    let out = session.output();
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    assert!(
        out.overlay_diagnostics.is_empty(),
        "{:?}",
        out.overlay_diagnostics
    );
    let endpoints: Vec<&str> = out.metadata.service_apis[0].specs[0]
        .endpoints
        .iter()
        .map(|e| e.name.as_str())
        .collect();
    assert_eq!(endpoints, ["Ping"]);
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
"##;

/// A Go service with an API, one without, and a gateway.
fn write_services(root: &Path) {
    write(root, "encore.app.json", r#"{ "id": "test-app" }"#);
    write(
        root,
        "users/encore.service.json",
        r#"{ "name": "users", "lang": "go", "api": {"specs": [{"type": "openapi", "spec": "./openapi.yaml"}]} }"#,
    );
    write(root, "users/openapi.yaml", USERS_OPENAPI);
    write(
        root,
        "jobs/encore.service.json",
        r#"{ "name": "jobs", "lang": "go" }"#,
    );
    write(root, "edge/encore.gateway.json", r#"{ "name": "api" }"#);
}

#[test]
fn a_suite_gets_a_client_for_every_service_in_its_language() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_services(root);
    write(root, "e2e/encore.systest.json", "{}");
    write(root, "e2e/package.json", r#"{ "name": "e2e" }"#);
    write(
        root,
        "pytests/encore.systest.json",
        r#"{ "lang": "python" }"#,
    );

    let out = ParseSession::seed(root.to_path_buf()).output();
    assert_eq!(out.diagnostics, vec![], "{:#?}", out.diagnostics);
    assert_eq!(out.suite_clients.len(), 2);

    let ts = &out.suite_clients[0];
    assert_eq!(ts.suite, "e2e");
    assert_eq!(ts.lang, ServiceLang::TypeScript);
    assert_eq!(Path::new(&ts.root_dir), root.join("e2e"));
    assert!(Path::new(&ts.anchor.path).ends_with("e2e/encore.systest.json"));
    // `jobs` has no API, so no client.
    let targets: Vec<&str> = ts
        .clients
        .iter()
        .map(|c| c.surface.service.as_str())
        .collect();
    assert_eq!(targets, ["users"]);
    // Problems with it are reported at its config.
    assert!(Path::new(&ts.clients[0].anchor.path).ends_with("users/encore.service.json"));
    // A TypeScript suite gets the gateways' clients too.
    let gateways: Vec<&str> = ts.gateways.iter().map(|g| g.gateway.as_str()).collect();
    assert_eq!(gateways, ["api"]);

    let py = &out.suite_clients[1];
    assert_eq!(py.suite, "pytests");
    assert_eq!(py.lang, ServiceLang::Python);
    assert_eq!(py.clients, ts.clients);
    // Gateway Clients are TypeScript.
    assert!(py.gateways.is_empty());
}

/// A suite's Gateway Client is generated from the same surface as a
/// frontend's of the gateway (the daemon generates it with a suite's
/// defaults: `encore_cli::daemon::clients`).
#[test]
fn a_suite_s_gateway_client_is_the_frontends_surface() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_services(root);
    // Something for the gateway to expose.
    write(
        root,
        "users/encore.service.json",
        r#"{ "name": "users", "lang": "go", "api": {"specs": [{"type": "openapi", "spec": "./openapi.yaml"}], "expose": [{"gateway": "api", "path": "/users/{id}"}]} }"#,
    );
    write(root, "e2e/encore.systest.json", "{}");
    write(root, "e2e/package.json", r#"{ "name": "e2e" }"#);
    write(
        root,
        "web/encore.frontend.json",
        r#"{ "name": "web", "lang": "typescript", "gateways": ["api"] }"#,
    );

    let out = ParseSession::seed(root.to_path_buf()).output();
    assert_eq!(out.diagnostics, vec![], "{:#?}", out.diagnostics);
    let suite = &out.suite_clients[0].gateways;
    assert_eq!(suite.len(), 1);
    assert_eq!(suite[0].gateway, "api");
    let services: Vec<&str> = suite[0]
        .services
        .iter()
        .map(|s| s.surface.service.as_str())
        .collect();
    assert_eq!(services, ["users"]);
    assert_eq!(suite, &out.gateway_clients[0].gateways);
}

#[test]
fn a_suite_that_lists_its_clients_gets_those() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_services(root);
    write(
        root,
        "e2e/encore.systest.json",
        r#"{ "lang": "typescript", "clients": [], "gateways": [] }"#,
    );
    let out = ParseSession::seed(root.to_path_buf()).output();
    assert_eq!(out.diagnostics, vec![], "{:#?}", out.diagnostics);
    assert!(out.suite_clients[0].clients.is_empty());
    assert!(out.suite_clients[0].gateways.is_empty());
}

/// The Request Context field Encore carries a test's id in is `encore-test`:
/// no app declares a field of an `encore-` name.
#[test]
fn a_context_field_of_encore_s_is_not_an_app_s_to_declare() {
    let (_, diagnostics) = parse(&[
        ("/app/orders/encore.service.json", ORDERS),
        (
            "/app/orders/fields.ts",
            r#"
import { Field } from "@encore.dev/sdk/reqctx";
export const test = new Field<string>("encore-test", {});
export const tenant = new Field<string>("tenant", {});
"#,
        ),
    ]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].0, ErrorCode::InvalidResourceName);
    assert!(
        diagnostics[0].1.contains("encore-test"),
        "{}",
        diagnostics[0].1
    );
}
