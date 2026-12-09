//! A subscription's filter, in each language: read from the source, checked
//! against both clouds, and in the metadata as a tree. The Go case shells out
//! to the `encore_goparser` oracle, so it needs Go on `PATH`.

use encore_parser::ir::{Diagnostic, ErrorCode, Resource};
use encore_parser::metapb::pub_sub_filter as pb;
use encore_parser::{FileInput, app_metadata_to_proto, filter_from_proto, parse_app};

const FILTER: &str =
    r#"attrs.region in ["eu-west-1", "eu-north-1"] && !attrs.kind.startsWith("test-")"#;

fn typescript(filter: &str) -> FileInput {
    let src = format!(
        r#"import {{ Topic, Subscription }} from "@encore.dev/sdk/pubsub";
export const orders = new Topic<unknown>("orders", {{}});
export const eu = new Subscription(orders, "eu", {{
  handler: async () => {{}},
  filter: {filter},
}});
"#
    );
    FileInput::typescript("app.ts", src.as_str())
}

fn go(filter: &str) -> FileInput {
    let src = format!(
        r#"package app

import (
	"context"

	"sdk.encore.dev/v2/pubsub"
)

type Order struct{{ ID string }}

var Orders = pubsub.NewTopic[Order]("orders", pubsub.TopicConfig{{}})

var EU = pubsub.NewSubscription(Orders, "eu", pubsub.SubscriptionConfig[Order]{{
	Handler: func(ctx context.Context, msg pubsub.Message[Order]) error {{ return nil }},
	Filter:  {filter},
}})
"#
    );
    FileInput::go("app.go", src.as_str())
}

fn python(filter: &str) -> FileInput {
    let src = format!(
        r#"from encore import pubsub

ORDERS = pubsub.Topic("orders")


async def handle(msg):
    pass


EU = pubsub.Subscription(ORDERS, "eu", handler=handle, filter={filter})
"#
    );
    FileInput::python("app.py", src.as_str())
}

fn rust(filter: &str) -> FileInput {
    let src = format!(
        r#"use encore::pubsub::{{Subscription, Topic}};

static ORDERS: Topic<i32> = Topic::new("orders");
static EU: Subscription<i32> = Subscription::new(&ORDERS, "eu", h).filter({filter});
"#
    );
    FileInput::rust("app.rs", src.as_str())
}

/// Each language's declaration of the filter `FILTER`, as its strings write
/// it.
fn declarations() -> Vec<(&'static str, FileInput)> {
    vec![
        ("typescript", typescript(&format!("'{FILTER}'"))),
        ("typescript template", typescript(&format!("`{FILTER}`"))),
        ("go", go(&format!("`{FILTER}`"))),
        ("python", python(&format!("'{FILTER}'"))),
        ("rust", rust(&format!("r#\"{FILTER}\"#"))),
    ]
}

fn filter_of(file: FileInput) -> (Option<String>, Vec<Diagnostic>) {
    let (metadata, diagnostics) = parse_app(vec![file]);
    let filter = metadata.resources.iter().find_map(|r| match &r.resource {
        Resource::PubSubSubscription(s) => Some(s.filter.clone()),
        _ => None,
    });
    (filter.flatten(), diagnostics)
}

#[test]
fn a_filter_is_read_in_every_language() {
    for (lang, file) in declarations() {
        let (filter, diagnostics) = filter_of(file);
        assert!(diagnostics.is_empty(), "{lang}: {diagnostics:#?}");
        assert_eq!(filter.as_deref(), Some(FILTER), "{lang}");
    }
}

#[test]
fn a_filter_is_in_the_metadata_as_its_tree() {
    let (metadata, diagnostics) = parse_app(vec![typescript(&format!("'{FILTER}'"))]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let proto = app_metadata_to_proto(&metadata, &[], &[], &[], &Default::default()).data;
    let resources = proto.resources.expect("resources");
    let filter = resources.pubsub_subscriptions["orders.eu"]
        .filter
        .clone()
        .expect("a filter");
    assert_eq!(filter.source, FILTER);

    let test = |attribute: &str, negated: bool, condition: pb::test::Condition| pb::Expr {
        expr: Some(pb::expr::Expr::Test(pb::Test {
            attribute: attribute.into(),
            negated,
            condition: Some(condition),
        })),
    };
    let expected = pb::Expr {
        expr: Some(pb::expr::Expr::AllOf(pb::AllOf {
            exprs: vec![
                test(
                    "region",
                    false,
                    pb::test::Condition::Values(pb::Values {
                        values: vec!["eu-west-1".into(), "eu-north-1".into()],
                    }),
                ),
                test("kind", true, pb::test::Condition::Prefix("test-".into())),
            ],
        })),
    };
    assert_eq!(filter.expr, Some(expected));
    // And read back from it, as the daemon and the SDK core read it.
    let read = filter_from_proto(&filter).expect("a whole tree");
    assert_eq!(read.expr().to_string(), FILTER);
}

#[test]
fn a_subscription_without_a_filter_receives_every_message() {
    let (metadata, _) = parse_app(vec![FileInput::typescript(
        "app.ts",
        r#"import { Topic, Subscription } from "@encore.dev/sdk/pubsub";
export const orders = new Topic<unknown>("orders", {});
export const all = new Subscription(orders, "all", { handler: async () => {} });
"#,
    )]);
    let proto = app_metadata_to_proto(&metadata, &[], &[], &[], &Default::default()).data;
    let resources = proto.resources.expect("resources");
    assert_eq!(resources.pubsub_subscriptions["orders.all"].filter, None);
}

#[test]
fn a_filter_that_cannot_be_used_is_an_error_and_the_subscription_is_left_out() {
    let invalid = r#"attrs.k.startsWith("a") && attrs.k != "ab""#;
    let cases = [
        ("typescript", typescript(&format!("'{invalid}'"))),
        ("go", go(&format!("`{invalid}`"))),
        ("python", python(&format!("'{invalid}'"))),
        ("rust", rust(&format!("r#\"{invalid}\"#"))),
        (
            "typescript, not written out",
            typescript("`attrs.k == \"${x}\"`"),
        ),
        ("go, not written out", go("filter")),
        ("python, not written out", python("FILTER")),
        ("rust, not written out", rust("FILTER")),
    ];
    for (lang, file) in cases {
        let (metadata, diagnostics) = parse_app(vec![file]);
        let found: Vec<_> = diagnostics
            .iter()
            .filter(|d| d.code == ErrorCode::InvalidPubSubFilter)
            .collect();
        assert_eq!(found.len(), 1, "{lang}: {diagnostics:#?}");
        let expected = if lang.contains("not written out") {
            "string literal"
        } else {
            "cannot test one attribute twice"
        };
        assert!(
            found[0].message.contains(expected),
            "{lang}: {diagnostics:#?}"
        );
        let subscriptions = metadata
            .resources
            .iter()
            .filter(|r| matches!(r.resource, Resource::PubSubSubscription(_)))
            .count();
        assert_eq!(subscriptions, 0, "{lang}");
    }
}

#[test]
fn a_filter_written_in_expr_is_told_its_cel() {
    let (_, diagnostics) = parse_app(vec![typescript(
        r#"'attrs.region == "eu" and not (attrs.kind startsWith "test-")'"#,
    )]);
    let found: Vec<_> = diagnostics
        .iter()
        .filter(|d| d.code == ErrorCode::InvalidPubSubFilter)
        .collect();
    assert_eq!(found.len(), 1, "{diagnostics:#?}");
    assert!(
        found[0]
            .message
            .contains(r#"write `attrs.region == "eu" && !attrs.kind.startsWith("test-")`"#),
        "{diagnostics:#?}"
    );
}
