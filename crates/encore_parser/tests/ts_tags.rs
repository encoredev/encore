//! The `tags` option of TypeScript resource declarations: read as written into
//! every resource kind, reported when it isn't written out, and checked by the
//! rules every language's tags follow.

use encore_parser::ir::{ErrorCode, Resource, ResourceKind};
use encore_parser::{FileInput, parse_app};

/// One declaration of every resource kind, each tagged `data: "pci"` and a
/// second tag naming its kind.
const TAGGED: &str = r#"
import { Topic, Subscription } from "@encore.dev/sdk/pubsub";
import { Database } from "@encore.dev/sdk/storage/postgres";
import { Bucket } from "@encore.dev/sdk/storage/objects";
import { CronJob } from "@encore.dev/sdk/cron";
import { config, secret } from "@encore.dev/sdk/config";
import { Counter, HistogramGroup } from "@encore.dev/sdk/metrics";
import { Database as RedisDatabase } from "@encore.dev/sdk/storage/redis";
import { Database as ClickHouseDatabase } from "@encore.dev/sdk/storage/clickhouse";
import { Field } from "@encore.dev/sdk/reqctx";

interface Outcome {
  ok: boolean;
}

interface Limits {
  max: number;
}

interface User {
  id: string;
}

export const orders = new Topic<unknown>("orders", {
  deliveryGuarantee: "at-least-once",
  tags: { data: "pci", kind: "topic" },
});

export const sub = new Subscription(orders, "process-orders", {
  handler: async () => {},
  tags: { data: "pci", "kind": "subscription" },
});

export const db = new Database("orders_db", { tags: { data: "pci", kind: `database` } });

export const uploads = new Bucket("uploads", { tags: { data: "pci", kind: "bucket" } });

export const cleanup = new CronJob("cleanup", {
  path: "/cleanup",
  every: "1h",
  tags: { data: "pci", kind: "cron" },
});

const apiKey = secret("ApiKey", { tags: { data: "pci", kind: "secret" } });

export const limits = config<Limits>("limits", { tags: { data: "pci", kind: "config" } });

export const requests = new Counter("requests_total", { tags: { data: "pci", kind: "metric" } });
export const latency = new HistogramGroup<Outcome>("latency", {
  buckets: [0.1, 1],
  tags: { data: "pci", kind: "metric_group" },
});

export const cache = new RedisDatabase("cache", { tags: { data: "pci", kind: "redis" } });

export const user = new Field<User>("user", { tags: { data: "pci", kind: "field" } });

export const events = new ClickHouseDatabase("events", { tags: { data: "pci", kind: "clickhouse" } });
"#;

fn service(src: &str) -> Vec<FileInput> {
    vec![
        FileInput::encore_service(
            "/app/orders/encore.service.json",
            r#"{ "name": "orders", "lang": "typescript" }"#,
        ),
        FileInput::typescript("/app/orders/app.ts", src),
    ]
}

#[test]
fn every_resource_kind_records_its_tags() {
    let (metadata, diagnostics) = parse_app(service(TAGGED));
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");

    let mut kinds: Vec<(ResourceKind, String)> = Vec::new();
    for info in &metadata.resources {
        let tags = info.resource.tags();
        assert_eq!(
            tags.get("data").map(String::as_str),
            Some("pci"),
            "{:?}",
            info.resource
        );
        kinds.push((info.resource.kind(), tags["kind"].clone()));
    }
    kinds.sort();
    let mut expected = vec![
        (ResourceKind::PubSubTopic, "topic"),
        (ResourceKind::PubSubSubscription, "subscription"),
        (ResourceKind::SqlDatabase, "database"),
        (ResourceKind::Bucket, "bucket"),
        (ResourceKind::CronJob, "cron"),
        (ResourceKind::Secret, "secret"),
        (ResourceKind::Config, "config"),
        (ResourceKind::Metric, "metric"),
        (ResourceKind::Metric, "metric_group"),
        (ResourceKind::RedisDatabase, "redis"),
        (ResourceKind::ContextField, "field"),
        (ResourceKind::ClickHouseDatabase, "clickhouse"),
    ]
    .into_iter()
    .map(|(k, v)| (k, v.to_string()))
    .collect::<Vec<_>>();
    expected.sort();
    assert_eq!(kinds, expected);
}

#[test]
fn a_resource_without_tags_has_none() {
    let src = r#"
import { Bucket } from "@encore.dev/sdk/storage/objects";
export const uploads = new Bucket("uploads");
"#;
    let (metadata, diagnostics) = parse_app(service(src));
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let Resource::Bucket(bucket) = &metadata.resources[0].resource else {
        panic!("a bucket");
    };
    assert!(bucket.tags.is_empty());
}

/// Tags that aren't written out as an object literal of string literals are
/// reported where they stop being one, and the declaration is skipped.
#[test]
fn tags_must_be_written_out() {
    let cases: &[(&str, &str)] = &[
        ("tags: someTags", "someTags"),
        ("tags: { data: level }", "level"),
        ("tags: { data: `${level}` }", "`${level}`"),
        ("tags: { ...someTags }", "...someTags"),
        ("tags: { [key]: \"pci\" }", "key"),
        ("tags: { data: \"pci\", level: 1 }", "1"),
        (
            "tags: { data: \"pci\", \"data\": \"pii\" }",
            "\"data\": \"pii\"",
        ),
    ];
    for (tags, underlined) in cases {
        let src = format!(
            "import {{ Bucket }} from \"@encore.dev/sdk/storage/objects\";\n\
             const level = \"pci\";\n\
             const key = \"data\";\n\
             const someTags = {{ data: \"pci\" }};\n\
             export const b = new Bucket(\"b\", {{ {tags} }});\n"
        );
        let (metadata, diagnostics) = parse_app(service(&src));
        assert_eq!(diagnostics.len(), 1, "{tags}: {diagnostics:#?}");
        let d = &diagnostics[0];
        assert_eq!(
            d.code,
            ErrorCode::InvalidConstructorArguments,
            "{tags}: {d:#?}"
        );
        assert!(
            d.message.contains("written out") || d.message.contains("written twice"),
            "{tags}: {}",
            d.message
        );
        let range = d.range.expect("has a range");
        assert_eq!(
            &src[range.lo as usize..range.hi as usize],
            *underlined,
            "{tags}"
        );
        assert!(metadata.resources.is_empty(), "{tags}");
    }
}

/// The rules are checked as they are for every language: the declaration is
/// recorded, and the tags reported as ENC0059.
#[test]
fn tags_breaking_the_rules_are_reported() {
    let src = r#"
import { Topic } from "@encore.dev/sdk/pubsub";
export const orders = new Topic<unknown>("orders", { tags: { Data: "pci" } });
"#;
    let (metadata, diagnostics) = parse_app(service(src));
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    let d = &diagnostics[0];
    assert_eq!(d.code, ErrorCode::InvalidTags);
    assert!(
        d.message.contains("invalid tag key \"Data\""),
        "{}",
        d.message
    );
    assert_eq!(metadata.resources.len(), 1);
}
