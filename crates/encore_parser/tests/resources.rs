//! End-to-end extraction snapshots for the TypeScript frontend.

use encore_parser::ir::{ErrorCode, Metric, MetricKind, MetricScope, Resource, SecretScope};
use encore_parser::{FileInput, parse_app};

/// A TypeScript module exercising every milestone-1 infrastructure resource.
///
/// Its secret is the *shared* form: the fixture is a single file belonging to no
/// service, and a service-scoped secret would (rightly) be rejected there. The
/// service-scoped default is covered by
/// [`secrets_are_service_scoped_unless_declared_shared`].
const ALL_RESOURCES: &str = r#"
import { OrderedTopic, Subscription } from "@encore.dev/sdk/pubsub";
import { Database } from "@encore.dev/sdk/storage/postgres";
import { Bucket } from "@encore.dev/sdk/storage/objects";
import { CronJob } from "@encore.dev/sdk/cron";
import { secret } from "@encore.dev/sdk/config";
import { Counter, GaugeGroup } from "@encore.dev/sdk/metrics";
import { Database as RedisDatabase } from "@encore.dev/sdk/storage/redis";

// The orders topic.
export const orders = new OrderedTopic<unknown>("orders", {
  deliveryGuarantee: "exactly-once",
});

export const ordersSub = new Subscription(orders, "process-orders", {
  handler: async () => {},
  ackDeadline: "1m",
  maxConcurrency: 5,
});

export const db = new Database("orders_db", {
  migrations: "./migrations",
});

export const uploads = new Bucket("uploads", { versioned: true, public: false });

export const cleanup = new CronJob("cleanup", {
  title: "Nightly cleanup",
  path: "/internal/cleanup",
  every: "24h",
});

const apiKey = secret("ApiKey", { scope: "shared" });

interface Route {
  /** The request's method. */
  method: string;
}

export const requests = new Counter("requests_total", { scope: "shared", unit: "{request}" });
export const latency = new GaugeGroup<Route>("request_latency", { scope: "global" });

export const cache = new RedisDatabase("primary");
export const ledger = new RedisDatabase("ledger", { persistent: true });
"#;

#[test]
fn extracts_all_resources() {
    // The fixture declares `migrations: "./migrations"`, and the
    // `MissingMigrationsDir` validation reads the real filesystem — so label the
    // in-memory file with a path under a real root containing that directory.
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("migrations")).unwrap();
    let path = |name: &str| root.path().join(name).to_string_lossy().into_owned();

    // A cron job requests its path of the service that declares it, so the
    // fixture is a service.
    let (metadata, diagnostics) = parse_app(vec![
        FileInput::encore_service(
            path("encore.service.json"),
            r#"{ "name": "orders", "lang": "typescript" }"#,
        ),
        FileInput::typescript(path("app.ts"), ALL_RESOURCES),
    ]);
    assert!(
        diagnostics.is_empty(),
        "unexpected diagnostics: {diagnostics:#?}"
    );
    // `migrations_dir` resolves against the defining file's directory — here
    // under the tempdir root, so redact the machine-specific prefix.
    let root_path = root.path().to_str().unwrap().to_string();
    insta::assert_yaml_snapshot!(metadata, {
        ".services[].root_dir" => "[app-root]",
        ".resources[].migrations_dir" => insta::dynamic_redaction(move |value, _| {
            let dir = value.as_str().expect("migrations_dir is a string");
            assert!(
                dir.starts_with(&root_path) && dir.ends_with("migrations"),
                "migrations_dir not resolved against the app root: {dir}"
            );
            "[app-root]/migrations"
        }),
    });
}

/// Only the Infra SDK declares resources: the same declarations imported from
/// the legacy framework package (`encore.dev/*`) are not recognized.
#[test]
fn legacy_framework_specifiers_declare_nothing() {
    let legacy_src = ALL_RESOURCES.replace(" from \"@encore.dev/sdk/", " from \"encore.dev/");
    assert_ne!(legacy_src, ALL_RESOURCES);

    let (legacy, _) = parse_app(vec![FileInput::typescript("app.ts", &legacy_src)]);
    assert!(legacy.resources.is_empty(), "{:#?}", legacy.resources);
}

#[test]
fn reports_invalid_metric_name() {
    let src = r#"
import { Counter } from "@encore.dev/sdk/metrics";
export const bad = new Counter("5xx_responses", { scope: "global" });
"#;
    let (_metadata, diagnostics) = parse_app(vec![FileInput::typescript("m.ts", src)]);
    insta::assert_yaml_snapshot!(diagnostics);
}

#[test]
fn reports_invalid_kebab_resource_names() {
    // Topics/buckets/cron/Redis databases are lowercase, and end with a letter or
    // digit.
    let code_for = |src: &str| {
        let (_metadata, diagnostics) = parse_app(vec![FileInput::typescript("c.ts", src)]);
        assert_eq!(diagnostics.len(), 1, "expected one diagnostic for: {src}");
        diagnostics[0].code
    };
    assert_eq!(
        code_for(
            "import { Topic } from \"@encore.dev/sdk/pubsub\";\n\
             export const t = new Topic(\"bad_topic_\", {});\n"
        ),
        ErrorCode::InvalidResourceName
    );
    assert_eq!(
        code_for(
            "import { Bucket } from \"@encore.dev/sdk/storage/objects\";\n\
             export const b = new Bucket(\"Bad-Bucket\", {});\n"
        ),
        ErrorCode::InvalidResourceName
    );
}

#[test]
fn accepts_dotted_topic_names() {
    // A topic name is an event name, and dotted event names are conventional —
    // so periods are valid there, unlike in the other kebab-case kinds.
    let src = r#"
import { Topic, Subscription } from "@encore.dev/sdk/pubsub";
export const siteAdded = new Topic("site.added", {});
export const _ = new Subscription(siteAdded, "notify", { handler: async () => {} });
"#;
    let (_metadata, diagnostics) = parse_app(vec![FileInput::typescript("t.ts", src)]);
    assert!(
        diagnostics.is_empty(),
        "unexpected diagnostics: {diagnostics:#?}"
    );

    // The leading/trailing rules still hold: a name may not start or end on a
    // separator, period included.
    for name in ["site.", ".added"] {
        let src = format!(
            "import {{ Topic }} from \"@encore.dev/sdk/pubsub\";\n\
             export const t = new Topic(\"{name}\", {{}});\n"
        );
        let (_metadata, diagnostics) = parse_app(vec![FileInput::typescript("t.ts", &src)]);
        let codes: Vec<ErrorCode> = diagnostics.iter().map(|d| d.code).collect();
        assert_eq!(
            codes,
            [ErrorCode::InvalidResourceName],
            "expected {name:?} to be rejected"
        );
    }

    // Periods are a topic's privilege alone; the other kinds stay strict.
    let src = r#"
import { Bucket } from "@encore.dev/sdk/storage/objects";
export const b = new Bucket("my.bucket", {});
"#;
    let (_metadata, diagnostics) = parse_app(vec![FileInput::typescript("b.ts", src)]);
    let codes: Vec<ErrorCode> = diagnostics.iter().map(|d| d.code).collect();
    assert_eq!(codes, [ErrorCode::InvalidResourceName], "{diagnostics:#?}");
}

#[test]
fn secrets_are_service_scoped_unless_declared_shared() {
    let src = r#"
import { secret } from "@encore.dev/sdk/config";
export const apiKey = secret("ApiKey");
export const signing = secret("SigningKey", { scope: "shared" });
"#;
    let (metadata, diagnostics) = parse_app(vec![
        FileInput::encore_service(
            "users/encore.service.json",
            r#"{ "name": "users", "lang": "typescript" }"#,
        ),
        FileInput::typescript("users/secrets.ts", src),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");

    let mut found: Vec<(&str, SecretScope, Option<&str>)> = metadata
        .resources
        .iter()
        .filter_map(|r| match &r.resource {
            Resource::Secret(s) => Some((s.name.as_str(), s.scope, s.service_name.as_deref())),
            _ => None,
        })
        .collect();
    found.sort_unstable_by_key(|f| f.0);
    assert_eq!(
        found,
        [
            ("ApiKey", SecretScope::Service, Some("users")),
            ("SigningKey", SecretScope::Shared, None),
        ]
    );
}

#[test]
fn aliased_secret_imports_keep_their_scope() {
    // The tracked import, not the local name, is what makes it a secret, so
    // an alias still reads as one, with its scope option.
    let src = r#"
import { secret as s } from "@encore.dev/sdk/config";
export const signing = s("SigningKey", { scope: "shared" });
"#;
    let (metadata, diagnostics) = parse_app(vec![FileInput::typescript("app/secrets.ts", src)]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");

    let found: Vec<_> = metadata
        .resources
        .iter()
        .filter_map(|r| match &r.resource {
            Resource::Secret(s) => Some((s.name.as_str(), s.scope)),
            _ => None,
        })
        .collect();
    assert_eq!(found, [("SigningKey", SecretScope::Shared)]);
}

#[test]
fn rejects_a_service_scoped_secret_outside_a_service() {
    let src = r#"
import { secret } from "@encore.dev/sdk/config";
export const apiKey = secret("ApiKey");
"#;
    let (_metadata, diagnostics) = parse_app(vec![FileInput::typescript("app/secrets.ts", src)]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].code, ErrorCode::SecretOutsideService);
    assert!(
        diagnostics[0]
            .message
            .contains("secret(name, { scope: \"shared\" })"),
        "the hint should name TypeScript's shared form: {diagnostics:#?}"
    );
}

/// Structural and semantic problems get specific codes rather than the generic
/// `ENC0002 InvalidConfig`: a malformed constructor call is `ENC0003`, a bad
/// binding is `ENC0004`, and an out-of-set field value is `ENC0008`.
#[test]
fn structural_errors_get_specific_codes() {
    let code_for = |src: &str| {
        let (_metadata, diagnostics) = parse_app(vec![FileInput::typescript("c.ts", src)]);
        assert_eq!(diagnostics.len(), 1, "expected one diagnostic for: {src}");
        diagnostics[0].code
    };

    // Name argument is not a string literal → invalid constructor arguments.
    assert_eq!(
        code_for(
            r#"
import { Bucket } from "@encore.dev/sdk/storage/objects";
const n = "uploads";
export const b = new Bucket(n);
"#,
        ),
        ErrorCode::InvalidConstructorArguments,
    );

    // A secret that is not bound to a variable → invalid resource binding.
    assert_eq!(
        code_for(
            r#"
import { secret } from "@encore.dev/sdk/config";
secret("ApiKey");
"#,
        ),
        ErrorCode::InvalidResourceBinding,
    );

    // An unknown delivery guarantee → invalid field value.
    assert_eq!(
        code_for(
            r#"
import { Topic } from "@encore.dev/sdk/pubsub";
export const t = new Topic<unknown>("orders", { deliveryGuarantee: "someday" });
"#,
        ),
        ErrorCode::InvalidFieldValue,
    );
}

/// A field-level decode error underlines just the offending field, but carries
/// the enclosing config object as `context` so the surroundings stay visible.
#[test]
fn unexpected_field_points_at_the_field_with_config_as_context() {
    let src = r#"
import { Bucket } from "@encore.dev/sdk/storage/objects";
export const b = new Bucket("b", {
  versioned: false,
  encrypted: true,
});
"#;
    let (_metadata, diagnostics) = parse_app(vec![FileInput::typescript("b.ts", src)]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
    let d = &diagnostics[0];

    let range = d.range.expect("has a range");
    assert_eq!(
        &src[range.lo as usize..range.hi as usize],
        "encrypted: true",
        "the underline is just the offending field"
    );

    let context = d.context.expect("carries an enclosing context");
    assert_eq!(
        &src[context.lo as usize..context.hi as usize],
        "{\n  versioned: false,\n  encrypted: true,\n}",
        "the context is the whole config object"
    );
    // Context must enclose the underlined range.
    assert!(context.lo <= range.lo && range.hi <= context.hi);
}

#[test]
fn reports_duplicate_resource_names() {
    let src = r#"
import { Topic } from "@encore.dev/sdk/pubsub";
export const a = new Topic("orders", {});
export const b = new Topic("orders", {});
"#;
    let (_metadata, diagnostics) = parse_app(vec![FileInput::typescript("app.ts", src)]);
    insta::assert_yaml_snapshot!(diagnostics);
}

/// A resource's name takes `-` and `_` alike (parser ADR 0017), and a topic's
/// `.` too; a context field's only `-`.
#[test]
fn resource_names_take_hyphens_and_underscores() {
    let src = r#"
import { Topic, Subscription } from "@encore.dev/sdk/pubsub";
import { Bucket } from "@encore.dev/sdk/storage/objects";
import { Database } from "@encore.dev/sdk/storage/postgres";
export const t = new Topic("user_events.created-v2", {});
export const s = new Subscription(t, "send_welcome-mail", { handler: async () => {} });
export const b = new Bucket("user_files-2", {});
export const db = new Database("user-data", {});
"#;
    let (_metadata, diagnostics) = parse_app(vec![FileInput::typescript("app.ts", src)]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");

    let src = r#"
import { Field } from "@encore.dev/sdk/reqctx";
export const f = new Field<string>("tenant_id", {});
"#;
    let (_metadata, diagnostics) = parse_app(vec![FileInput::typescript("ctx.ts", src)]);
    let codes: Vec<ErrorCode> = diagnostics.iter().map(|d| d.code).collect();
    assert_eq!(codes, [ErrorCode::InvalidResourceName], "{diagnostics:#?}");
}

/// Two resources of a kind may not differ only in `-` against `_`: a
/// deployment maps one to the other where a cloud takes only one.
#[test]
fn names_differing_only_in_hyphen_and_underscore_are_duplicates() {
    let src = r#"
import { Bucket } from "@encore.dev/sdk/storage/objects";
export const a = new Bucket("user_files", {});
export const b = new Bucket("user-files", {});
"#;
    let (_metadata, diagnostics) = parse_app(vec![FileInput::typescript("app.ts", src)]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].code, ErrorCode::DuplicateResource);
    assert!(
        diagnostics[0]
            .message
            .starts_with("bucket \"user-files\" conflicts with \"user_files\" (already defined); `-` and `_` are treated as equivalent in resource names"),
        "{}",
        diagnostics[0].message
    );
    assert!(
        diagnostics[0]
            .message
            .ends_with("`Bucket.named(\"user_files\")`"),
        "{}",
        diagnostics[0].message
    );
}

#[test]
fn max_concurrency_is_at_least_1() {
    let parse = |n: i64| {
        let src = format!(
            r#"
import {{ Topic, Subscription }} from "@encore.dev/sdk/pubsub";
export const t = new Topic("orders", {{}});
export const s = new Subscription(t, "worker", {{
  handler: async () => {{}},
  maxConcurrency: {n},
}});
"#
        );
        parse_app(vec![FileInput::typescript("app.ts", src.as_str())]).1
    };
    for n in [1, i64::from(i32::MAX)] {
        let diagnostics = parse(n);
        assert!(diagnostics.is_empty(), "{n}: {diagnostics:#?}");
    }
    for n in [0, -1, i64::from(i32::MAX) + 1] {
        let diagnostics = parse(n);
        let [d] = diagnostics.as_slice() else {
            panic!("{n}: {diagnostics:#?}");
        };
        assert!(d.message.contains("between 1 and"), "{n}: {}", d.message);
    }
}

#[test]
fn max_attempts_is_between_1_and_100() {
    let parse = |option: &str| {
        let src = format!(
            r#"
import {{ Topic, Subscription }} from "@encore.dev/sdk/pubsub";
export const t = new Topic("orders", {{}});
export const s = new Subscription(t, "worker", {{
  handler: async () => {{}},
  retryPolicy: {{ {option} }},
}});
"#
        );
        let (metadata, diagnostics) =
            parse_app(vec![FileInput::typescript("app.ts", src.as_str())]);
        let attempts = metadata.resources.iter().find_map(|r| match &r.resource {
            Resource::PubSubSubscription(s) => Some(s.max_attempts),
            _ => None,
        });
        (attempts, diagnostics)
    };
    for (option, want) in [
        ("maxAttempts: 1", 1),
        ("maxAttempts: 100", 100),
        ("minBackoff: '1s'", 100),
    ] {
        let (attempts, diagnostics) = parse(option);
        assert!(diagnostics.is_empty(), "{option}: {diagnostics:#?}");
        assert_eq!(attempts, Some(want), "{option}");
    }
    for (option, code, message) in [
        (
            "maxAttempts: 0",
            ErrorCode::InvalidFieldValue,
            "between 1 and 100",
        ),
        (
            "maxAttempts: -1",
            ErrorCode::InvalidFieldValue,
            "between 1 and 100",
        ),
        (
            "maxAttempts: 101",
            ErrorCode::InvalidFieldValue,
            "between 1 and 100",
        ),
        (
            "maxAttempts: Attempts",
            ErrorCode::InvalidConfig,
            "expected integer literal",
        ),
        // What it replaced.
        (
            "maxRetries: 5",
            ErrorCode::InvalidFieldValue,
            "`maxAttempts: 5`",
        ),
        (
            "maxRetries: InfiniteRetries",
            ErrorCode::InvalidFieldValue,
            "`maxAttempts: 5`",
        ),
    ] {
        let (_, diagnostics) = parse(option);
        let [d] = diagnostics.as_slice() else {
            panic!("{option}: {diagnostics:#?}");
        };
        assert_eq!(d.code, code, "{option}");
        assert!(d.message.contains(message), "{option}: {}", d.message);
    }
}

#[test]
fn only_an_ordered_topic_is_ordered() {
    let src = r#"
import { OrderedTopic, Topic } from "@encore.dev/sdk/pubsub";
export const plain = new Topic("plain", {});
export const ordered = new OrderedTopic("ordered", {});
"#;
    let (metadata, diagnostics) = parse_app(vec![FileInput::typescript("t.ts", src)]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let mut ordered: Vec<(&str, bool)> = metadata
        .resources
        .iter()
        .filter_map(|r| match &r.resource {
            Resource::PubSubTopic(t) => Some((t.name.as_str(), t.ordered)),
            _ => None,
        })
        .collect();
    ordered.sort();
    assert_eq!(ordered, [("ordered", true), ("plain", false)]);
}

#[test]
fn reserves_the_encore_database_name_prefix() {
    let src = r#"
import { Database } from "@encore.dev/sdk/storage/postgres";
export const db = new Database("encore_system", {});
"#;
    let (_metadata, diagnostics) = parse_app(vec![FileInput::typescript("db.ts", src)]);
    let codes: Vec<ErrorCode> = diagnostics.iter().map(|d| d.code).collect();
    assert_eq!(codes, [ErrorCode::InvalidResourceName], "{diagnostics:#?}");
}

#[test]
fn ignores_modules_without_encore_imports() {
    let src = r#"
const x = 1;
export function foo() { return x; }
"#;
    let (metadata, diagnostics) = parse_app(vec![FileInput::typescript("plain.ts", src)]);
    assert!(metadata.resources.is_empty());
    assert!(diagnostics.is_empty());
}

#[test]
fn a_subscription_names_its_topic_rather_than_the_variable_holding_it() {
    // The reference is a binding, and the topic is normally declared in another
    // module — so the metadata reports the topic's *name*, which is what the
    // runtime provisions and subscribes to.
    let (metadata, diagnostics) = parse_app(vec![
        FileInput::typescript(
            "events/topics.ts",
            r#"
import { Topic } from "@encore.dev/sdk/pubsub";
export const noteEvents = new Topic<{ id: string }>("note-events", {
  deliveryGuarantee: "at-least-once",
});
"#,
        ),
        FileInput::typescript(
            "events/subscriber.ts",
            r#"
import { Subscription } from "@encore.dev/sdk/pubsub";
import { noteEvents } from "./topics";
export const record = new Subscription(noteEvents, "record-notes", {
  handler: async () => {},
});
"#,
        ),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");

    let topic = metadata.resources.iter().find_map(|r| match &r.resource {
        Resource::PubSubSubscription(sub) => Some(sub.topic.clone()),
        _ => None,
    });
    assert_eq!(topic, Some(Some("note-events".to_string())));
}

#[test]
fn a_subscription_on_no_topic_at_all_is_reported() {
    // Left unreported this is silent: the subscription is created against a
    // topic nobody publishes to and no message is ever delivered.
    let (_metadata, diagnostics) = parse_app(vec![FileInput::typescript(
        "events/subscriber.ts",
        r#"
import { Subscription } from "@encore.dev/sdk/pubsub";
const notATopic = {} as any;
export const record = new Subscription(notATopic, "record-notes", {
  handler: async () => {},
});
"#,
    )]);

    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].code, ErrorCode::UnknownTopic);
    assert!(
        diagnostics[0].message.contains("record-notes"),
        "{}",
        diagnostics[0].message
    );
}

/// The bucket rule, independent of any frontend.
#[test]
fn metric_buckets_are_finite_and_strictly_increasing() {
    use encore_parser::validate::validate_buckets;

    assert!(validate_buckets(&[]).is_ok());
    assert!(validate_buckets(&[-1.0, 0.0, 0.5, 10.0]).is_ok());
    let err = |b: &[f64]| validate_buckets(b).unwrap_err();
    assert!(err(&[1.0, 1.0]).contains("strictly increasing"));
    assert!(err(&[2.0, 1.0]).contains("strictly increasing"));
    assert!(err(&[1.0, f64::INFINITY]).contains("finite"));
    assert!(err(&[f64::NAN]).contains("finite"));
}

#[test]
fn a_histogram_has_at_most_a_thousand_buckets() {
    let buckets = |n: usize| (0..n).map(|i| i.to_string()).collect::<Vec<_>>().join(", ");
    let (found, diagnostics) = ts_metrics(&[(
        "metrics.ts",
        &format!(
            r#"import {{ Histogram }} from "@encore.dev/sdk/metrics";

export const most = new Histogram("most", {{ buckets: [{}] }});
export const more = new Histogram("more", {{ buckets: [{}] }});
"#,
            buckets(1000),
            buckets(1001)
        ),
    )]);
    assert_eq!(found.len(), 2);
    let messages: Vec<&str> = diagnostics.iter().map(|d| d.message.as_str()).collect();
    assert_eq!(
        messages,
        ["invalid buckets for metric \"more\": at most 1000 bucket boundaries (got 1001)"]
    );
}

/// The metrics a TypeScript service `app` declares in `files` (paths under
/// `app/`), with the diagnostics.
fn ts_metrics(files: &[(&str, &str)]) -> (Vec<Metric>, Vec<encore_parser::ir::Diagnostic>) {
    let mut inputs = vec![FileInput::encore_service(
        "app/encore.service.json",
        r#"{ "name": "app", "lang": "typescript" }"#,
    )];
    inputs.extend(
        files
            .iter()
            .map(|(path, src)| FileInput::typescript(format!("app/{path}"), *src)),
    );
    let (metadata, diagnostics) = parse_app(inputs);
    let metrics = metadata
        .resources
        .iter()
        .filter_map(|r| match &r.resource {
            Resource::Metric(m) => Some(m.clone()),
            _ => None,
        })
        .collect();
    (metrics, diagnostics)
}

#[test]
fn every_metric_kind_comes_in_every_scope_and_as_a_group() {
    let kinds = [
        ("Counter", MetricKind::Counter),
        ("UpDownCounter", MetricKind::UpDownCounter),
        ("Gauge", MetricKind::Gauge),
        ("Histogram", MetricKind::Histogram { buckets: vec![] }),
    ];
    let mut imports = Vec::new();
    let mut decls = String::new();
    let mut expected = Vec::new();
    for (class, kind) in kinds {
        for (written, scope) in [
            ("service", MetricScope::Service),
            ("shared", MetricScope::Shared),
            ("global", MetricScope::Global),
        ] {
            let name = format!("{}_{written}", class.to_lowercase());
            decls += &format!(
                "export const a_{name} = new {class}(\"{name}\", {{ scope: \"{written}\" }});\n"
            );
            decls += &format!(
                "export const b_{name} = new {class}Group<Outcome>(\"{name}_by_outcome\", \
                 {{ scope: \"{written}\" }});\n"
            );
            expected.push((name.clone(), kind.clone(), scope, Vec::<String>::new()));
            expected.push((
                format!("{name}_by_outcome"),
                kind.clone(),
                scope,
                vec!["status_code".to_string()],
            ));
        }
        imports.push(format!("{class}Group"));
        imports.push(class.to_string());
    }
    let src = format!(
        "import {{ {} }} from \"@encore.dev/sdk/metrics\";\n\n\
         interface Outcome {{ statusCode: number }}\n\n{decls}",
        imports.join(", ")
    );
    let (found, diagnostics) = ts_metrics(&[("metrics.ts", &src)]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let mut found: Vec<_> = found
        .iter()
        .map(|m| {
            let keys = m.labels.iter().map(|l| l.key.clone()).collect::<Vec<_>>();
            (m.name.clone(), m.kind.clone(), m.scope, keys)
        })
        .collect();
    found.sort_by(|a, b| a.0.cmp(&b.0));
    expected.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(found, expected);
}

#[test]
fn a_metric_takes_its_options_as_an_object() {
    let (found, diagnostics) = ts_metrics(&[(
        "metrics.ts",
        r#"import { Counter as Count, Histogram } from "@encore.dev/sdk/metrics";

export const orders = new Count("orders_placed");
export const spent = new Count("amount_spent", {
  unit: "USD",
  description: "Money spent.",
});
export const latency = new Histogram("order_latency", {
  unit: "s",
  buckets: [0.005, 0.5, 5],
});
export const offsets = new Histogram("clock_offset", { scope: "global", buckets: [-1, 0, 1] });
"#,
    )]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let mut found: Vec<_> = found
        .iter()
        .map(|m| {
            (
                m.name.as_str(),
                m.scope,
                m.unit.as_deref(),
                m.description.as_deref(),
                buckets(m),
            )
        })
        .collect();
    found.sort_by_key(|m| m.0);
    assert_eq!(
        found,
        [
            (
                "amount_spent",
                MetricScope::Service,
                Some("USD"),
                Some("Money spent."),
                vec![]
            ),
            (
                "clock_offset",
                MetricScope::Global,
                None,
                None,
                vec![-1.0, 0.0, 1.0]
            ),
            (
                "order_latency",
                MetricScope::Service,
                Some("s"),
                None,
                vec![0.005, 0.5, 5.0]
            ),
            ("orders_placed", MetricScope::Service, None, None, vec![]),
        ]
    );
}

/// The JSDoc comment is a metric's description; a `description` option is,
/// in its absence.
#[test]
fn a_metrics_description_is_its_doc_comment() {
    let parsed = encore_parser::parse_app_with_usage(vec![
        FileInput::encore_service(
            "app/encore.service.json",
            r#"{ "name": "app", "lang": "typescript" }"#,
        ),
        FileInput::typescript(
            "app/metrics.ts",
            r#"import { Counter } from "@encore.dev/sdk/metrics";

/** Orders placed. */
export const orders = new Counter("orders", { description: "Ignored." });
export const refunds = new Counter("refunds", { description: "Refunds made." });
"#,
        ),
    ]);
    let diagnostics = &parsed.diagnostics;
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let proto = parsed.to_proto().data;
    let metrics = proto.resources.unwrap().metrics;
    assert_eq!(
        metrics["app.orders"].description.as_deref(),
        Some("Orders placed.")
    );
    assert_eq!(
        metrics["app.refunds"].description.as_deref(),
        Some("Refunds made.")
    );
}

/// A group's labels are the fields of its label type, an interface or type
/// alias declared anywhere the file imports from, keyed in snake_case and
/// described by their JSDoc comments.
#[test]
fn a_groups_labels_are_its_label_types_fields() {
    let (found, diagnostics) = ts_metrics(&[
        (
            "labels.ts",
            r#"export interface Base {
  /** The request's method. */
  method: "GET" | "POST";
}
export interface Outcome extends Base {
  statusCode: number;
  cached: boolean;
}
export type Region = { region: string };
"#,
        ),
        (
            "metrics.ts",
            r#"import { CounterGroup, GaugeGroup } from "@encore.dev/sdk/metrics";
import { Outcome } from "./labels";
import * as labels from "./labels";

type Local = { HTTPVersion: string };

export const requests = new CounterGroup<Outcome>("requests");
export const regions = new GaugeGroup<labels.Region>("regions", { scope: "shared" });
export const versions = new CounterGroup<Local>("versions");
"#,
        ),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let labels = |name: &str| {
        let m = found.iter().find(|m| m.name == name).unwrap();
        m.labels
            .iter()
            .map(|l| (l.key.as_str(), l.description.as_deref()))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        labels("requests"),
        [
            ("method", Some("The request's method.")),
            ("status_code", None),
            ("cached", None)
        ]
    );
    assert_eq!(labels("regions"), [("region", None)]);
    assert_eq!(labels("versions"), [("http_version", None)]);
}

/// Two fields keyed alike in snake_case are one label twice.
#[test]
fn a_label_type_with_two_fields_keyed_alike_is_rejected() {
    let (_, diagnostics) = ts_metrics(&[(
        "metrics.ts",
        r#"import { CounterGroup } from "@encore.dev/sdk/metrics";

interface Dup {
  statusCode: string;
  status_code: string;
}

export const c = new CounterGroup<Dup>("dup");
"#,
    )]);
    let messages: Vec<&str> = diagnostics.iter().map(|d| d.message.as_str()).collect();
    assert_eq!(
        messages,
        ["invalid label type for metric \"dup\": two labels of `Dup` are named `status_code`"]
    );
}

#[test]
fn a_metric_declaration_that_cannot_be_read_is_rejected() {
    let (_, diagnostics) = ts_metrics(&[(
        "metrics.ts",
        r#"import { Counter, CounterGroup, Histogram } from "@encore.dev/sdk/metrics";

interface Labels {
  ok: boolean;
  maybe?: string;
}
interface Nested {
  inner: { a: string };
}
const name = "dynamic";

export const a = new Counter(name);
export const b = new CounterGroup("no_type_argument");
export const c = new CounterGroup<{ inline: string }>("inline_labels");
export const d = new CounterGroup<Missing>("missing_labels");
export const e = new CounterGroup<Labels>("optional_label");
export const f = new CounterGroup<Nested>("nested_label");
export const g = new Histogram("buckets", { buckets: [name] });
export const h = new Counter("unknown_option", { units: "s" });
export const i = new Counter("only_histograms_have_buckets", { buckets: [1] });
function local() {
  return new Counter("in_a_function");
}
"#,
    )]);
    let mut messages: Vec<&str> = diagnostics.iter().map(|d| d.message.as_str()).collect();
    messages.sort();
    insta::assert_yaml_snapshot!(messages);
}

/// A histogram's buckets; empty for every other kind.
fn buckets(metric: &Metric) -> Vec<f64> {
    match &metric.kind {
        MetricKind::Histogram { buckets } => buckets.clone(),
        _ => Vec::new(),
    }
}

/// A `named` Bind's labels take the values its declaration's do, whatever
/// the languages.
#[test]
fn a_named_metrics_label_values_are_its_declarations() {
    let service = |name: &str, lang: &str| {
        FileInput::encore_service(
            format!("{name}/encore.service.json"),
            format!(r#"{{ "name": "{name}", "lang": "{lang}" }}"#),
        )
    };
    let (_, diagnostics) = parse_app(vec![
        service("users", "typescript"),
        FileInput::typescript(
            "users/metrics.ts",
            r#"import { CounterGroup } from "@encore.dev/sdk/metrics";

interface Served {
  status: string;
  ok: boolean;
  code: number;
}

export const served = new CounterGroup<Served>("served", { scope: "shared" });
"#,
        ),
        FileInput::new(
            "go.mod",
            "module example.com/app\n\ngo 1.25.0\n",
            encore_parser::queries::FileRole::GoMod,
        ),
        service("orders", "go"),
        FileInput::go(
            "orders/metrics.go",
            r#"package orders

import "sdk.encore.dev/v2/metrics"

type Served struct {
	Status int
	Ok     bool
	Code   uint16
}

var served = metrics.NamedCounterGroup[Served, uint64]("served")
"#,
        ),
        service("billing", "python"),
        FileInput::python(
            "billing/metrics.py",
            r#"from typing import TypedDict

from encore.metrics import CounterGroup


class Served(TypedDict):
    status: str
    ok: bool
    code: int


SERVED = CounterGroup[Served].named("served")
"#,
        ),
        service("payments", "rust"),
        FileInput::new(
            "payments/Cargo.toml",
            "[package]\nname = \"payments\"\nversion = \"0.1.0\"\n\n[dependencies]\n",
            encore_parser::queries::FileRole::CargoToml,
        ),
        FileInput::rust(
            "payments/src/main.rs",
            r#"use encore::metrics::*;

#[derive(Labels)]
struct Served {
    status: &'static str,
    ok: String,
    code: u16,
}

static SERVED: CounterGroup<Served> = CounterGroup::named("served");

fn main() {}
"#,
        ),
    ]);
    let mut found: Vec<(ErrorCode, &str)> = diagnostics
        .iter()
        .map(|d| (d.code, d.message.as_str()))
        .collect();
    found.sort_by_key(|f| f.1);
    assert_eq!(
        found,
        [
            (
                ErrorCode::UnknownNamedResource,
                "metric \"served\" is bound by name with label `ok` as a string, but was \
                 declared as a bool"
            ),
            (
                ErrorCode::UnknownNamedResource,
                "metric \"served\" is bound by name with label `status` as an integer, but was \
                 declared as a string"
            ),
        ]
    );
}

/// A Redis database's configuration is read from its declaration, so what
/// Encore cannot read there is reported rather than taken as the default.
#[test]
fn rejects_redis_configuration_it_cannot_read() {
    for (decl, code) in [
        // An app can't choose an eviction policy.
        (
            r#"new Database("db", { evictionPolicy: "allkeys-lru" })"#,
            ErrorCode::InvalidConfig,
        ),
        (
            r#"new Database("db", { persistent: "yes" })"#,
            ErrorCode::InvalidConfig,
        ),
        (r#"new Database("Db_1")"#, ErrorCode::InvalidResourceName),
    ] {
        let src = format!(
            "import {{ Database }} from \"@encore.dev/sdk/storage/redis\";\n\
             export const db = {decl};\n"
        );
        let (_metadata, diagnostics) = parse_app(vec![FileInput::typescript("r.ts", &src)]);
        let codes: Vec<ErrorCode> = diagnostics.iter().map(|d| d.code).collect();
        assert_eq!(codes, [code], "{decl}: {diagnostics:#?}");
    }
}

/// `Database.named` of the Redis SDK names a Redis database, not a Postgres one.
#[test]
fn a_named_redis_database_names_a_declared_one() {
    let (metadata, diagnostics) = parse_app(vec![
        FileInput::typescript(
            "a.ts",
            "import { Database } from \"@encore.dev/sdk/storage/redis\";\n\
             export const sessions = new Database(\"sessions\");\n",
        ),
        FileInput::typescript(
            "b.ts",
            "import { Database } from \"@encore.dev/sdk/storage/redis\";\n\
             export const sessions = Database.named(\"sessions\");\n\
             export const missing = Database.named(\"missing\");\n",
        ),
    ]);
    let codes: Vec<ErrorCode> = diagnostics.iter().map(|d| d.code).collect();
    assert_eq!(codes, [ErrorCode::UnknownNamedResource], "{diagnostics:#?}");
    assert!(
        diagnostics[0].message.contains("missing"),
        "{diagnostics:#?}"
    );
    assert_eq!(metadata.resources.len(), 1);
}

/// A bucket's storage class, lifecycle rules and retention are read into its
/// declaration.
#[test]
fn a_buckets_storage_class_lifecycle_and_retention_are_read() {
    use encore_parser::ir::{Bucket, LifecycleRule, StorageClass};

    let src = r#"
import { Bucket } from "@encore.dev/sdk/storage/objects";
export const uploads = new Bucket("uploads", {
  versioned: true,
  storageClass: "infrequent",
  lifecycle: [
    { prefix: "tmp/", deleteAfterDays: 1 },
    { prefix: "logs/", moveToInfrequentAfterDays: 30, moveToColdAfterDays: 90, deleteAfterDays: 365 },
    { deleteNoncurrentAfterDays: 30, keepNoncurrentVersions: 5 },
  ],
});
export const invoices = new Bucket("invoices", { retention: { days: 2555 }, objectRetention: true });
export const media = new Bucket("media", { storageClass: "auto", lifecycle: [] });
"#;
    let (metadata, diagnostics) = parse_app(vec![FileInput::typescript("b.ts", src)]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let buckets: Vec<&Bucket> = metadata
        .resources
        .iter()
        .filter_map(|r| match &r.resource {
            Resource::Bucket(b) => Some(b),
            _ => None,
        })
        .collect();
    assert_eq!(buckets.len(), 3);
    assert_eq!(buckets[0].storage_class, StorageClass::Infrequent);
    assert_eq!(
        buckets[0].lifecycle,
        vec![
            LifecycleRule {
                prefix: Some("tmp/".into()),
                delete_after_days: Some(1),
                ..Default::default()
            },
            LifecycleRule {
                prefix: Some("logs/".into()),
                move_to_infrequent_after_days: Some(30),
                move_to_cold_after_days: Some(90),
                delete_after_days: Some(365),
                ..Default::default()
            },
            LifecycleRule {
                delete_noncurrent_after_days: Some(30),
                keep_noncurrent_versions: Some(5),
                ..Default::default()
            },
        ]
    );
    assert_eq!(buckets[0].retention_days, None);
    assert!(!buckets[0].object_retention);
    assert_eq!(buckets[1].retention_days, Some(2555));
    assert!(buckets[1].object_retention);
    assert_eq!(buckets[1].storage_class, StorageClass::Standard);
    assert_eq!(buckets[2].storage_class, StorageClass::Auto);
}

/// Each bucket rule the parser checks, with the text its diagnostic
/// underlines: `(config, code, message prefix, underlined)`.
#[test]
fn a_buckets_lifecycle_and_retention_are_checked() {
    let rules = (0..101)
        .map(|_| "{ deleteAfterDays: 1 }")
        .collect::<Vec<_>>()
        .join(", ");
    let too_many = format!("{{ lifecycle: [{rules}] }}");
    let cases: &[(&str, ErrorCode, &str, &str)] = &[
        (
            r#"{ lifecycle: [{ prefix: "a/" }] }"#,
            ErrorCode::InvalidBucketLifecycle,
            "a lifecycle rule needs an action: one or more of `moveToInfrequentAfterDays`",
            r#"{ prefix: "a/" }"#,
        ),
        (
            "{ lifecycle: [{ deleteAfterDays: 0 }] }",
            ErrorCode::InvalidBucketLifecycle,
            "`deleteAfterDays` is a whole number of days from 1 to 36500 (got 0)",
            "0",
        ),
        (
            "{ versioned: true, lifecycle: [{ keepNoncurrentVersions: 40000 }] }",
            ErrorCode::InvalidBucketLifecycle,
            "`keepNoncurrentVersions` is a whole number from 1 to 36500 (got 40000)",
            "40000",
        ),
        (
            "{ lifecycle: [{ moveToInfrequentAfterDays: 10 }] }",
            ErrorCode::InvalidBucketLifecycle,
            "`moveToInfrequentAfterDays` is at least 30 (got 10)",
            "10",
        ),
        (
            "{ lifecycle: [{ moveToInfrequentAfterDays: 30, moveToColdAfterDays: 45 }] }",
            ErrorCode::InvalidBucketLifecycle,
            "`moveToColdAfterDays` is at least 30 days after `moveToInfrequentAfterDays` (30), \
             so at least 60 (got 45)",
            "45",
        ),
        (
            "{ lifecycle: [{ moveToColdAfterDays: 90, deleteAfterDays: 90 }] }",
            ErrorCode::InvalidBucketLifecycle,
            "`deleteAfterDays` (90) must be later than the rule's `moveToColdAfterDays` (90)",
            "90",
        ),
        (
            "{ lifecycle: [{ deleteNoncurrentAfterDays: 30 }] }",
            ErrorCode::InvalidBucketLifecycle,
            "`deleteNoncurrentAfterDays` has no effect: bucket \"b\" is not versioned",
            "30",
        ),
        (
            r#"{ storageClass: "auto", lifecycle: [{ moveToColdAfterDays: 90 }] }"#,
            ErrorCode::InvalidBucketLifecycle,
            "`moveToColdAfterDays` can't be used in bucket \"b\": its storage class is `\"auto\"`",
            "90",
        ),
        (
            &too_many,
            ErrorCode::InvalidBucketLifecycle,
            "a bucket has at most 100 lifecycle rules (got 101)",
            &too_many[13..too_many.len() - 2],
        ),
        (
            "{ retention: { days: 0 } }",
            ErrorCode::InvalidBucketLifecycle,
            "a bucket's retention is a whole number of days from 1 to 36500 (got 0)",
            "0",
        ),
        (
            "{ retention: { days: 365 }, lifecycle: [{ deleteAfterDays: 30 }] }",
            ErrorCode::InvalidBucketLifecycle,
            "`deleteAfterDays` (30) is shorter than the bucket's retention (365 days)",
            "30",
        ),
        (
            r#"{ storageClass: "glacier" }"#,
            ErrorCode::InvalidFieldValue,
            "unknown storage class \"glacier\"",
            r#""glacier""#,
        ),
        (
            "{ lifecycle: [{ deleteAfterDays: days }] }",
            ErrorCode::InvalidConfig,
            "",
            "days",
        ),
    ];
    for (config, code, message, underlined) in cases {
        let src = format!(
            "import {{ Bucket }} from \"@encore.dev/sdk/storage/objects\";\n\
             const days = 1;\n\
             export const b = new Bucket(\"b\", {config});\n"
        );
        let (_metadata, diagnostics) = parse_app(vec![FileInput::typescript("b.ts", &src)]);
        assert_eq!(diagnostics.len(), 1, "{config}: {diagnostics:#?}");
        let d = &diagnostics[0];
        assert_eq!(d.code, *code, "{config}: {d:#?}");
        assert!(
            d.message.starts_with(message),
            "{config}: {:?} does not start with {message:?}",
            d.message
        );
        let range = d.range.expect("has a range");
        assert_eq!(
            &src[range.lo as usize..range.hi as usize],
            *underlined,
            "{config}"
        );
    }
}

#[test]
fn namespace_imports_declare_what_named_imports_do() {
    // `import * as redis` and `new redis.Database(...)` declare a Redis
    // database as `import { Database }` and `new Database(...)` do.
    let named = r#"
import { Topic, Subscription } from "@encore.dev/sdk/pubsub";
import { Database } from "@encore.dev/sdk/storage/postgres";
import { Bucket } from "@encore.dev/sdk/storage/objects";
import { CronJob } from "@encore.dev/sdk/cron";
import { secret } from "@encore.dev/sdk/config";
import { Counter } from "@encore.dev/sdk/metrics";
import { Database as RedisDatabase } from "@encore.dev/sdk/storage/redis";

export const orders = new Topic<unknown>("orders", {});
export const ordersSub = new Subscription(orders, "process-orders", { handler: async () => {} });
export const db = new Database("orders_db");
export const uploads = new Bucket("uploads");
export const cleanup = new CronJob("cleanup", { title: "Cleanup", path: "/cleanup", every: "24h" });
const apiKey = secret("ApiKey");
export const requests = new Counter("requests_total", { unit: "{request}" });
export const cache = new RedisDatabase("primary");
"#;
    let namespaced = r#"
import * as pubsub from "@encore.dev/sdk/pubsub";
import * as postgres from "@encore.dev/sdk/storage/postgres";
import * as objects from "@encore.dev/sdk/storage/objects";
import * as cron from "@encore.dev/sdk/cron";
import * as config from "@encore.dev/sdk/config";
import * as metrics from "@encore.dev/sdk/metrics";
import * as redis from "@encore.dev/sdk/storage/redis";

export const orders = new pubsub.Topic<unknown>("orders", {});
export const ordersSub = new pubsub.Subscription(orders, "process-orders", { handler: async () => {} });
export const db = new postgres.Database("orders_db");
export const uploads = new objects.Bucket("uploads");
export const cleanup = new cron.CronJob("cleanup", { title: "Cleanup", path: "/cleanup", every: "24h" });
const apiKey = config.secret("ApiKey");
export const requests = new metrics.Counter("requests_total", { unit: "{request}" });
export const cache = new redis.Database("primary");
"#;
    let declared = |src: &str| {
        let (metadata, diagnostics) = parse_app(vec![
            FileInput::encore_service(
                "orders/encore.service.json",
                r#"{ "name": "orders", "lang": "typescript" }"#,
            ),
            FileInput::typescript("orders/app.ts", src),
        ]);
        assert!(diagnostics.is_empty(), "{diagnostics:#?}");
        metadata
            .resources
            .iter()
            .map(|r| {
                let name = match &r.resource {
                    Resource::PubSubTopic(r) => &r.name,
                    Resource::PubSubSubscription(r) => &r.name,
                    Resource::SqlDatabase(r) => &r.name,
                    Resource::Bucket(r) => &r.name,
                    Resource::CronJob(r) => &r.name,
                    Resource::Secret(r) => &r.name,
                    Resource::Metric(r) => &r.name,
                    Resource::RedisDatabase(r) => &r.name,
                    other => panic!("unexpected resource {other:?}"),
                };
                (r.resource.kind(), name.clone())
            })
            .collect::<Vec<_>>()
    };
    let want = declared(named);
    assert_eq!(want.len(), 8, "{want:#?}");
    assert_eq!(declared(namespaced), want);

    // In parentheses too, as a named import's constructor is found in them.
    let parenthesized = namespaced
        .replace("new postgres.", "new (postgres).")
        .replace("new objects.", "new ((objects)).")
        .replace("new redis.Database", "new (redis.Database)");
    assert_eq!(declared(&parenthesized), want);
}

#[test]
fn a_namespace_member_that_is_not_a_resource_declares_nothing() {
    // Only the SDK's own resource classes count, reached through the
    // namespace: not another of its members, nor a member of another module.
    let src = r#"
import * as redis from "@encore.dev/sdk/storage/redis";
import * as other from "./other";
export const a = new other.Database("primary");
export const b = redis.Database;
"#;
    let (metadata, diagnostics) = parse_app(vec![FileInput::typescript("app.ts", src)]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    assert!(metadata.resources.is_empty(), "{:#?}", metadata.resources);
}

/// A ClickHouse database: its migrations path and tags, and `Database.named`
/// of the ClickHouse SDK naming it rather than a Postgres one of its name.
#[test]
fn extracts_a_typescript_clickhouse_database() {
    let (metadata, diagnostics) = parse_app(vec![
        FileInput::typescript(
            "a.ts",
            "import { Database } from \"@encore.dev/sdk/storage/clickhouse\";\n\
             import { Database as Postgres } from \"@encore.dev/sdk/storage/postgres\";\n\
             // The analytics events.\n\
             export const events = new Database(\"events\", {\n\
               migrations: \"./migrations\",\n\
               tags: { data: \"analytics\" },\n\
             });\n\
             export const orders = new Postgres(\"events\");\n",
        ),
        FileInput::typescript(
            "b.ts",
            "import { Database } from \"@encore.dev/sdk/storage/clickhouse\";\n\
             export const events = Database.named(\"events\");\n\
             export const missing = Database.named(\"missing\");\n",
        ),
        FileInput::app_manifest("encore.app.json", "{}"),
    ]);
    let codes: Vec<ErrorCode> = diagnostics.iter().map(|d| d.code).collect();
    assert_eq!(codes, [ErrorCode::UnknownNamedResource], "{diagnostics:#?}");
    assert!(
        diagnostics[0].message.contains("missing"),
        "{diagnostics:#?}"
    );
    assert_eq!(metadata.resources.len(), 2);
    let info = metadata
        .resources
        .iter()
        .find(|r| matches!(r.resource, Resource::ClickHouseDatabase(_)))
        .expect("a ClickHouse database");
    let Resource::ClickHouseDatabase(db) = &info.resource else {
        unreachable!()
    };
    assert_eq!(info.doc.as_deref(), Some("The analytics events."));
    assert_eq!(db.name, "events");
    assert_eq!(db.migrations_path.as_deref(), Some("migrations"));
    assert_eq!(db.tags.get("data").map(String::as_str), Some("analytics"));
}

/// A ClickHouse database's migrations are a path: there is no `source`.
#[test]
fn a_clickhouse_databases_migrations_are_a_path_alone() {
    let (metadata, diagnostics) = parse_app(vec![FileInput::typescript(
        "a.ts",
        "import { Database } from \"@encore.dev/sdk/storage/clickhouse\";\n\
         export const events = new Database(\"events\", {\n\
           migrations: { path: \"./migrations\", source: \"drizzle\" },\n\
         });\n",
    )]);
    let codes: Vec<ErrorCode> = diagnostics.iter().map(|d| d.code).collect();
    assert_eq!(codes, [ErrorCode::InvalidConfig], "{diagnostics:#?}");
    assert!(
        diagnostics[0]
            .message
            .contains("do not accept a `source` option"),
        "{diagnostics:#?}"
    );
    assert!(metadata.resources.is_empty(), "{metadata:#?}");
}

#[test]
fn an_unresolved_topic_expression_is_reported_on_its_own_declaration() {
    // The same names in another file must not mask a missing topic.
    let app = encore_parser::parse_app_with_usage(vec![
        FileInput::python(
            "topics.py",
            r#"from encore import pubsub
ORDERS = pubsub.Topic("orders")
SUB = pubsub.Subscription(ORDERS, "sub", handler=h)
"#,
        ),
        FileInput::python(
            "jobs.py",
            r#"from encore import pubsub
import topics
SUB = pubsub.Subscription(topics.MISSING, "sub", handler=h)
"#,
        ),
        FileInput::typescript(
            "jobs.ts",
            r#"import { Subscription } from "@encore.dev/sdk/pubsub";
export const consume = new Subscription(getTopic(), "consume", { handler: async () => {} });
"#,
        ),
        FileInput::python(
            "missing.py",
            r#"from encore import pubsub
SUB = pubsub.Subscription(ORDERS, "sub", handler=h)
"#,
        ),
    ]);
    assert_eq!(app.diagnostics.len(), 3, "{:#?}", app.diagnostics);
    for file_id in [1, 2, 3] {
        assert!(
            app.diagnostics
                .iter()
                .any(|d| d.code == ErrorCode::UnknownTopic && d.range.unwrap().file_id == file_id)
        );
    }
    let subs = app.to_proto().data.resources.unwrap().pubsub_subscriptions;
    assert!(!subs.contains_key(".sub"));
    assert!(!subs.contains_key(".consume"));
    assert!(subs.contains_key("orders.sub"));
}

#[test]
fn subscription_uniqueness_uses_the_resolved_topic() {
    let (_, diagnostics) = parse_app(vec![
        FileInput::python(
            "orders.py",
            r#"from encore import pubsub
T = pubsub.Topic("orders")
S = pubsub.Subscription(T, "send", handler=h)
"#,
        ),
        FileInput::python(
            "receipts.py",
            r#"from encore import pubsub
T = pubsub.Topic("receipts")
S = pubsub.Subscription(T, "send", handler=h)
OTHER = pubsub.Topic.named("orders")
DUP = pubsub.Subscription(OTHER, "send", handler=h)
"#,
        ),
    ]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].code, ErrorCode::DuplicateResource);
    assert_eq!(diagnostics[0].range.unwrap().file_id, 1);
    assert_eq!(diagnostics[0].related[0].range.unwrap().file_id, 0);
}

#[test]
fn subscription_durations_must_be_representable_in_metadata() {
    for file in [
        FileInput::go(
            "app.go",
            r#"package app
import ("sdk.encore.dev/v2/pubsub"; "time")
var T = pubsub.NewTopic[string]("orders", pubsub.TopicConfig{})
var S = pubsub.NewSubscription(T, "sub", pubsub.SubscriptionConfig[string]{Handler: h, AckDeadline: -time.Second})
"#,
        ),
        FileInput::typescript(
            "app.ts",
            r#"import { Topic, Subscription } from "@encore.dev/sdk/pubsub";
const t = new Topic("orders", {});
const s = new Subscription(t, "sub", { handler: async () => {}, retryPolicy: { minBackoff: "500us" } });
"#,
        ),
    ] {
        let (metadata, diagnostics) = parse_app(vec![file]);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
        assert_eq!(diagnostics[0].code, ErrorCode::InvalidFieldValue);
        assert!(diagnostics[0].message.contains("whole milliseconds"));
        assert_eq!(metadata.resources.len(), 1);
    }
}

#[test]
fn cron_jobs_reject_unreadable_titles_and_fractional_minutes() {
    for (lang, file, code) in [
        (
            "python",
            FileInput::python(
                "jobs/app.py",
                r#"from encore import cron
TITLE = "Cleanup"
J = cron.Job("cleanup", title=TITLE, path="/a", every="1h")
"#,
            ),
            ErrorCode::InvalidFieldValue,
        ),
        (
            "go",
            FileInput::go(
                "jobs/app.go",
                r#"package jobs
import "sdk.encore.dev/v2/cron"
const title = "Cleanup"
var J = cron.NewJob("cleanup", cron.JobConfig{Title: title, Path: "/a", Every: cron.Hour})
"#,
            ),
            ErrorCode::InvalidFieldValue,
        ),
        (
            "python",
            FileInput::python(
                "jobs/app.py",
                r#"from encore import cron
J = cron.Job("cleanup", path="/a", every="1m500ms")
"#,
            ),
            ErrorCode::InvalidCronSchedule,
        ),
        (
            "typescript",
            FileInput::typescript(
                "jobs/app.ts",
                r#"import { CronJob } from "@encore.dev/sdk/cron";
const j = new CronJob("cleanup", { path: "/a", every: "1m500ms" });
"#,
            ),
            ErrorCode::InvalidCronSchedule,
        ),
    ] {
        let (meta, diagnostics) = parse_app(vec![
            FileInput::encore_service(
                "jobs/encore.service.json",
                format!(r#"{{"name":"jobs","lang":"{lang}"}}"#),
            ),
            file,
        ]);
        assert_eq!(diagnostics.len(), 1, "{lang}: {diagnostics:#?}");
        assert_eq!(diagnostics[0].code, code, "{lang}");
        assert!(meta.resources.is_empty(), "{lang}");
    }
}
