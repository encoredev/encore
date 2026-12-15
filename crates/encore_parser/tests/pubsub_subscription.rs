//! Subscription lease durations and the `worker` option, in each language (ADR 0014): read from
//! the source, checked against its service's Workers (ENC0052), and required
//! in a service with no main process (ENC0053). The Go cases shell out to the
//! `encore_goparser` oracle, so they need Go on `PATH`.

use encore_parser::ir::{ErrorCode, Resource};
use encore_parser::{AppMetadata, FileInput, app_metadata_to_proto, parse_app};

/// The `orders` service in `lang`, with its `fulfillment` and `reconciler`
/// Workers, and with no main process (`"api": false`) when `no_main`.
fn service(lang: &str, no_main: bool) -> FileInput {
    let run = if no_main { r#""api": false,"# } else { "" };
    // Each Worker names its code by its language's target key.
    let target = match lang {
        "go" => "package",
        "rust" => "bin",
        "python" => "module",
        _ => "entry",
    };
    FileInput::encore_service(
        "orders/encore.service.json",
        format!(
            r#"{{
  "name": "orders",
  "lang": "{lang}",
  {run}
  "workers": {{
    "fulfillment": {{ "{target}": "fulfillment" }},
    "reconciler": {{ "{target}": "reconciler" }}
  }}
}}"#
        ),
    )
}

/// A subscription in TypeScript, with `option` among its options.
fn typescript(option: &str) -> FileInput {
    let src = format!(
        r#"import {{ Topic, Subscription }} from "@encore.dev/sdk/pubsub";
export const orders = new Topic<unknown>("orders", {{}});
export const fulfil = new Subscription(orders, "fulfil", {{
  handler: async () => {{}},
  {option}
}});
"#
    );
    FileInput::typescript("orders/app.ts", src.as_str())
}

/// A subscription in Go, with `option` among its config's fields.
fn go(option: &str) -> FileInput {
    let src = format!(
        r#"package orders

import (
	"context"
	"time"

	"sdk.encore.dev/v2/pubsub"
)

type Order struct{{ ID string }}

var Orders = pubsub.NewTopic[Order]("orders", pubsub.TopicConfig{{}})

var Fulfil = pubsub.NewSubscription(Orders, "fulfil", pubsub.SubscriptionConfig[Order]{{
	Handler: func(ctx context.Context, msg pubsub.Message[Order]) error {{ return nil }},
	{option}
}})
"#
    );
    FileInput::go("orders/app.go", src.as_str())
}

/// A subscription in Python, with `option` among its keywords.
fn python(option: &str) -> FileInput {
    let src = format!(
        r#"from encore import pubsub

ORDERS = pubsub.Topic("orders")


async def handle(msg):
    pass


FULFIL = pubsub.Subscription(ORDERS, "fulfil", handler=handle, {option})
"#
    );
    FileInput::python("orders/app.py", src.as_str())
}

/// A subscription in Rust, with `option` chained on.
fn rust(option: &str) -> FileInput {
    let src = format!(
        r#"use encore::pubsub::{{Subscription, Topic}};

static ORDERS: Topic<i32> = Topic::new("orders");
static FULFIL: Subscription<i32> = Subscription::new(&ORDERS, "fulfil", h){option};
"#
    );
    FileInput::rust("orders/app.rs", src.as_str())
}

/// Each language's subscription with the `worker` option naming `worker`,
/// and the service's `lang`.
fn declarations(worker: &str) -> Vec<(&'static str, FileInput)> {
    vec![
        ("typescript", typescript(&format!("worker: {worker:?},"))),
        (
            "typescript template",
            typescript(&format!("worker: `{worker}`,")),
        ),
        ("go", go(&format!("Worker: {worker:?},"))),
        ("python", python(&format!("worker={worker:?}"))),
        ("rust", rust(&format!(".worker({worker:?})"))),
    ]
}

fn lang(case: &str) -> &'static str {
    match case.split(',').next().unwrap().split(' ').next().unwrap() {
        "typescript" => "typescript",
        "go" => "go",
        "python" => "python",
        "rust" => "rust",
        other => panic!("unknown language {other}"),
    }
}

fn worker_of(metadata: &AppMetadata) -> Option<Option<String>> {
    metadata.resources.iter().find_map(|r| match &r.resource {
        Resource::PubSubSubscription(s) => Some(s.worker.clone()),
        _ => None,
    })
}

#[test]
fn the_worker_is_read_in_every_language() {
    for (case, file) in declarations("fulfillment") {
        let (metadata, diagnostics) = parse_app(vec![service(lang(case), false), file]);
        assert!(diagnostics.is_empty(), "{case}: {diagnostics:#?}");
        assert_eq!(
            worker_of(&metadata),
            Some(Some("fulfillment".to_string())),
            "{case}"
        );
    }
}

#[test]
fn the_worker_is_in_the_metadata() {
    let (metadata, diagnostics) = parse_app(vec![
        service("typescript", false),
        typescript(r#"worker: "fulfillment","#),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let proto = app_metadata_to_proto(&metadata, &[], &[], &[], &Default::default()).data;
    let resources = proto.resources.expect("resources");
    let def = resources.pubsub_subscriptions["orders.fulfil"]
        .def
        .clone()
        .expect("a def");
    assert_eq!(def.worker.as_deref(), Some("fulfillment"));
}

#[test]
fn without_a_worker_the_main_process_consumes_it() {
    let (metadata, diagnostics) = parse_app(vec![service("typescript", false), typescript("")]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    assert_eq!(worker_of(&metadata), Some(None));
}

#[test]
fn a_worker_not_written_out_is_an_error_and_the_subscription_is_left_out() {
    let cases = [
        (
            "typescript",
            typescript("worker: name,"),
            ErrorCode::InvalidFieldValue,
        ),
        (
            "typescript template",
            typescript("worker: `${name}`,"),
            ErrorCode::InvalidFieldValue,
        ),
        ("go", go("Worker: name,"), ErrorCode::InvalidFieldValue),
        (
            "python",
            python("worker=NAME"),
            ErrorCode::InvalidFieldValue,
        ),
        (
            "rust",
            rust(".worker(NAME)"),
            ErrorCode::InvalidConstructorArguments,
        ),
    ];
    for (case, file, code) in cases {
        let (metadata, diagnostics) = parse_app(vec![service(lang(case), false), file]);
        let found: Vec<_> = diagnostics.iter().filter(|d| d.code == code).collect();
        assert_eq!(found.len(), 1, "{case}: {diagnostics:#?}");
        assert!(
            found[0].message.contains("string literal"),
            "{case}: {diagnostics:#?}"
        );
        assert_eq!(worker_of(&metadata), None, "{case}");
    }
}

#[test]
fn a_worker_the_service_does_not_declare_is_an_error() {
    for (case, file) in declarations("fulfilment") {
        let (_, diagnostics) = parse_app(vec![service(lang(case), false), file]);
        assert_eq!(diagnostics.len(), 1, "{case}: {diagnostics:#?}");
        assert_eq!(diagnostics[0].code, ErrorCode::UnknownWorker, "{case}");
        assert_eq!(
            diagnostics[0].message,
            "Pub/Sub subscription \"fulfil\" references unknown Worker \"fulfilment\" in \
             service \"orders\"; its Workers are \"fulfillment\" and \"reconciler\"",
            "{case}"
        );
    }
}

#[test]
fn a_worker_of_a_service_without_workers_is_an_error() {
    let (_, diagnostics) = parse_app(vec![
        FileInput::encore_service(
            "orders/encore.service.json",
            r#"{ "name": "orders", "lang": "typescript" }"#,
        ),
        typescript(r#"worker: "fulfillment","#),
    ]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].code, ErrorCode::UnknownWorker);
    assert!(
        diagnostics[0].message.ends_with("it declares no Workers"),
        "{diagnostics:#?}"
    );
}

#[test]
fn a_worker_outside_every_service_is_an_error() {
    let (_, diagnostics) = parse_app(vec![typescript(r#"worker: "fulfillment","#)]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].code, ErrorCode::UnknownWorker);
    assert!(
        diagnostics[0].message.contains("outside any service"),
        "{diagnostics:#?}"
    );
}

#[test]
fn a_service_with_no_main_process_assigns_every_subscription_a_worker() {
    for (case, file) in declarations("fulfillment") {
        let (metadata, diagnostics) = parse_app(vec![service(lang(case), true), file]);
        assert!(diagnostics.is_empty(), "{case}: {diagnostics:#?}");
        let proto = app_metadata_to_proto(&metadata, &[], &[], &[], &Default::default()).data;
        let resources = proto.resources.expect("resources");
        let def = resources.services["orders"].def.clone().expect("a def");
        assert!(def.workers_only, "{case}");
        assert_eq!(def.workers.len(), 2, "{case}");
    }

    let without = [
        ("typescript", typescript("")),
        ("go", go("")),
        ("python", python("max_concurrency=1")),
        ("rust", rust("")),
    ];
    for (case, file) in without {
        let (_, diagnostics) = parse_app(vec![service(lang(case), true), file]);
        assert_eq!(diagnostics.len(), 1, "{case}: {diagnostics:#?}");
        assert_eq!(diagnostics[0].code, ErrorCode::MissingMainProcess, "{case}");
        assert_eq!(
            diagnostics[0].message,
            "Pub/Sub subscription \"fulfil\" requires a `worker` option because service \
             \"orders\" has no main process (\"api\": false); its Workers are \"fulfillment\" \
             and \"reconciler\"",
            "{case}"
        );
    }
}

#[test]
fn a_service_with_no_main_process_declares_no_cron_jobs() {
    let (_, diagnostics) = parse_app(vec![
        service("typescript", true),
        FileInput::typescript(
            "orders/jobs.ts",
            r#"import { CronJob } from "@encore.dev/sdk/cron";

export const cleanup = new CronJob("cleanup", { path: "/cleanup", every: "1h" });
"#,
        ),
    ]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].code, ErrorCode::MissingMainProcess);
    assert!(
        diagnostics[0]
            .message
            .starts_with("cron job \"cleanup\" cannot be declared in service \"orders\""),
        "{diagnostics:#?}"
    );
}

/// Workers need no opt-in in encore.app.json: an app without one declares
/// them, and a service with no main process.
#[test]
fn workers_need_no_opt_in() {
    let svc = FileInput::encore_service(
        "indexer/encore.service.json",
        r#"{ "name": "indexer", "lang": "python", "api": false,
             "workers": { "index": { "module": "index" } } }"#,
    );
    let (_, diagnostics) = parse_app(vec![svc]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
}

/// `"run": "none"` once said a service has no main process; `"api": false`
/// says so now, and the old spelling is refused, naming it.
#[test]
fn run_none_is_refused_for_api_false() {
    let (_, diagnostics) = parse_app(vec![FileInput::encore_service(
        "indexer/encore.service.json",
        r#"{ "name": "indexer", "lang": "python", "run": "none",
             "workers": { "index": { "module": "index" } } }"#,
    )]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert!(
        diagnostics[0]
            .message
            .contains(r#""run": "none" is now "api": false"#),
        "{}",
        diagnostics[0].message
    );
}

#[test]
fn pull_lease_duration_is_optional_and_independent_of_the_deadline() {
    for (lang, file) in [
        ("typescript", typescript(r#"maxLeaseDuration: "3h","#)),
        ("go", go("MaxLeaseDuration: 3 * time.Hour,")),
        ("python", python(r#"max_lease_duration="3h""#)),
        (
            "rust",
            rust(".max_lease_duration(Duration::from_secs(10800))"),
        ),
    ] {
        let (meta, errors) = parse_app(vec![service(lang, false), file]);
        assert!(errors.is_empty(), "{lang}: {errors:#?}");
        let proto = app_metadata_to_proto(&meta, &[], &[], &[], &Default::default()).data;
        let resources = proto.resources.unwrap();
        let sub = resources
            .pubsub_subscriptions
            .values()
            .next()
            .unwrap_or_else(|| panic!("{lang} subscription missing"));
        assert_eq!(sub.max_lease_duration, Some(10_800_000_000_000));
        assert_eq!(sub.ack_deadline, 30_000_000_000);
    }
    for (lang, file) in [
        ("typescript", typescript("")),
        ("go", go("")),
        ("python", python("max_lease_duration=None")),
        ("rust", rust("")),
    ] {
        let (meta, errors) = parse_app(vec![service(lang, false), file]);
        assert!(errors.is_empty(), "{lang}: {errors:#?}");
        let proto = app_metadata_to_proto(&meta, &[], &[], &[], &Default::default()).data;
        assert_eq!(
            proto
                .resources
                .unwrap()
                .pubsub_subscriptions
                .values()
                .next()
                .unwrap()
                .max_lease_duration,
            None
        );
    }
}

#[test]
fn pull_lease_duration_cannot_be_shorter_than_the_ack_deadline() {
    for (lang, file) in [
        ("typescript", typescript(r#"maxLeaseDuration: "29s","#)),
        ("go", go("MaxLeaseDuration: 0,")),
        ("python", python(r#"max_lease_duration="10s""#)),
        (
            "rust",
            rust(
                ".max_lease_duration(Duration::from_secs(45)).ack_deadline(Duration::from_secs(60))",
            ),
        ),
    ] {
        let (_, errors) = parse_app(vec![service(lang, false), file]);
        assert!(
            errors.iter().any(|e| e.code == ErrorCode::InvalidFieldValue
                && e.message.contains("must be at least")),
            "{lang}: {errors:#?}"
        );
    }
}
