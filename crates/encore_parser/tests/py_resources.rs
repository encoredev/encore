//! End-to-end extraction for the Python frontend, plus the salsa firewall
//! behaviour. Like the Rust tests these need no external toolchain — ruff parses
//! in-process.

use encore_parser::db::Database;
use encore_parser::ir::{
    Diagnostic, ErrorCode, Metric, MetricKind, MetricScope, Resource, SecretScope,
};
use encore_parser::queries::{self, FileRole, SourceFile, Workspace};
use encore_parser::testing::{
    assert_query_not_run, assert_query_ran, executed_queries, native_path,
};
use encore_parser::{FileInput, parse_app};
use salsa::Setter;

const TOPIC_APP: &str = r#"from encore import pubsub

ORDERS = pubsub.Topic(
    "orders",
    exactly_once=True,
)
"#;

#[test]
fn extracts_python_histograms_and_units() {
    let source = r#"from encore import metrics
from encore.metrics import HistogramGroup as Distribution
from typing import TypedDict

class Labels(TypedDict):
    route: str

LATENCY = metrics.Histogram("latency", unit="s")
SIZES = Distribution[Labels]("sizes", unit="By")
VALUES = metrics.Histogram("values")
"#;
    let (found, diagnostics) = metrics(source);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let mut metrics: Vec<_> = found
        .iter()
        .map(|metric| {
            (
                metric.name.as_str(),
                metric.kind.clone(),
                metric.unit.as_deref(),
                metric.labels.len(),
            )
        })
        .collect();
    metrics.sort_by_key(|m| m.0);
    assert_eq!(
        metrics,
        vec![
            (
                "latency",
                MetricKind::Histogram { buckets: vec![] },
                Some("s"),
                0
            ),
            (
                "sizes",
                MetricKind::Histogram { buckets: vec![] },
                Some("By"),
                1
            ),
            ("values", MetricKind::Histogram { buckets: vec![] }, None, 0),
        ]
    );
}

#[test]
fn extracts_python_dataclass_labels() {
    let source = r#"from dataclasses import dataclass
import dataclasses
from typing import ClassVar
from encore import metrics
from encore.metrics import CounterGroup as Group

@dataclass(frozen=True)
class Labels:
    operationName: str
    retried: bool = False
    kind: ClassVar[str] = "labels"

@dataclasses.dataclass
class Region:
    region: str

BY_OPERATION = metrics.CounterGroup[Labels]("requests_by_operation")
ALIASED = Group[Labels]("usage_by_operation")
DEPTH = metrics.GaugeGroup[Region]("depth")
"#;
    let (found, diagnostics) = metrics(source);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let mut found: Vec<_> = found
        .iter()
        .map(|m| {
            (
                m.name.as_str(),
                m.kind.clone(),
                m.labels.iter().map(|l| l.key.as_str()).collect::<Vec<_>>(),
            )
        })
        .collect();
    found.sort_by_key(|m| m.0);
    assert_eq!(
        found,
        vec![
            ("depth", MetricKind::Gauge, vec!["region"]),
            (
                "requests_by_operation",
                MetricKind::Counter,
                vec!["operation_name", "retried"]
            ),
            (
                "usage_by_operation",
                MetricKind::Counter,
                vec!["operation_name", "retried"]
            ),
        ]
    );
}

#[test]
fn python_histograms_reject_dynamic_names_units_and_local_declarations() {
    for (source, message) in [
        (
            "h = metrics.Histogram(name)",
            "metric name must be a string literal",
        ),
        (
            "h = metrics.Histogram(\"latency\", unit=unit)",
            "the unit must be a string literal",
        ),
        (
            "h = metrics.Histogram(\"latency\", unit=42)",
            "the unit must be a string literal",
        ),
        (
            "def f():\n    h = metrics.Histogram(\"latency\")",
            "metrics must be defined as module-level variables",
        ),
    ] {
        let source = format!("from encore import metrics\n{source}\n");
        let (_, diagnostics) = parse_app(vec![FileInput::python("metrics.py", &source)]);
        assert!(
            diagnostics.iter().any(|d| d.message.contains(message)),
            "{diagnostics:#?}"
        );
    }
}

#[test]
fn extracts_a_python_topic() {
    let (metadata, diagnostics) = parse_app(vec![FileInput::python("orders.py", TOPIC_APP)]);
    assert!(
        diagnostics.is_empty(),
        "unexpected diagnostics: {diagnostics:#?}"
    );
    assert_eq!(metadata.resources.len(), 1, "{metadata:#?}");

    let info = &metadata.resources[0];
    assert_eq!(info.bind_name.as_deref(), Some("ORDERS"));
    // Python has no doc-comment-on-assignment convention; docs are not extracted.
    assert_eq!(info.doc.as_deref(), None);
    match &info.resource {
        Resource::PubSubTopic(topic) => {
            assert_eq!(topic.name, "orders");
            assert!(!topic.ordered);
            assert_eq!(
                topic.delivery_guarantee,
                encore_parser::ir::DeliveryGuarantee::ExactlyOnce
            );
        }
        other => panic!("expected a topic, got {other:#?}"),
    }
}

/// A Python file exercising the supported infrastructure resource declarations.
const ALL_RESOURCES: &str = r#"from typing import TypedDict

from encore import pubsub, cron, metrics, secrets
from encore.storage import objects
from encore.storage import postgres
from encore.storage import redis


ORDERS = pubsub.Topic(
    "orders",
    exactly_once=True,
)

ORDERED_ORDERS = pubsub.OrderedTopic(
    "ordered-orders",
    exactly_once=True,
)

ORDERS_SUB = pubsub.Subscription(
    ORDERS,
    "process-orders",
    handler=handle,
    ack_deadline="30s",
    max_concurrency=5,
    min_backoff="10s",
    max_attempts=10,
)

DB = postgres.Database("orders_db", migrations="./migrations")

UPLOADS = objects.Bucket("uploads", versioned=True, public=False)

CLEANUP = cron.Job(
    "cleanup",
    path="/internal/cleanup",
    title="Nightly cleanup",
    every="24h",
)

REQUESTS = metrics.Counter("requests_total")


class Route(TypedDict):
    route: str
    """The route's path."""


LATENCY = metrics.HistogramGroup[Route](
    "request_latency", unit="s", description="Request latency.", buckets=[0.1, 1]
)

REDIS = redis.Database("primary")

# Shared, so this service-less fixture stays about extraction breadth; the
# service-scoped default is covered in `extracts_secrets`.
API_KEY = secrets.Secret[str]("ApiKey", scope="shared")
"#;

/// A real app-root directory containing an empty migrations directory of the
/// given name. The `MissingMigrationsDir` validation reads the real filesystem,
/// so fixtures that configure `migrations` label their (in-memory) file with a
/// path under this root.
fn app_root(migrations_dir: &str) -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join(migrations_dir)).unwrap();
    root
}

/// [`ALL_RESOURCES`] as the `orders` service at `root`: a cron job requests its
/// path of the service that declares it, so it must be declared in one.
fn all_resources(root: &tempfile::TempDir) -> Vec<FileInput> {
    let path = |name: &str| root.path().join(name).to_string_lossy().into_owned();
    vec![
        FileInput::encore_service(
            path("encore.service.json"),
            r#"{ "name": "orders", "lang": "python" }"#,
        ),
        FileInput::python(path("app.py"), ALL_RESOURCES),
    ]
}

#[test]
fn extracts_all_resources() {
    let root = app_root("migrations");
    let (metadata, diagnostics) = parse_app(all_resources(&root));
    assert!(
        diagnostics.is_empty(),
        "unexpected diagnostics: {diagnostics:#?}"
    );
    // `migrations_dir` resolves against the defining file's directory — here the
    // tempdir root — so redact the machine-specific prefix from the snapshot.
    insta::assert_yaml_snapshot!(metadata, {
        ".services[].root_dir" => "[app-root]",
        ".resources[].migrations_dir" => insta::dynamic_redaction(move |value, _| {
            let dir = value.as_str().expect("migrations_dir is a string");
            assert!(
                dir.starts_with(root.path().to_str().unwrap()) && dir.ends_with("migrations"),
                "migrations_dir not resolved against the app root: {dir}"
            );
            "[app-root]/migrations"
        }),
    });
}

#[test]
fn reports_resource_defined_inside_a_function() {
    let src = r#"from encore import pubsub


def init():
    t = pubsub.Topic(
        "orders",
        exactly_once=False,
    )
"#;
    let (_metadata, diagnostics) = parse_app(vec![FileInput::python("orders.py", src)]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(
        diagnostics[0].code,
        encore_parser::ir::ErrorCode::InvalidResourceBinding
    );
}

#[test]
fn converts_python_resources_to_proto() {
    let root = app_root("migrations");
    let (metadata, diagnostics) = parse_app(all_resources(&root));
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let r = encore_parser::app_metadata_to_proto(&metadata, &[], &[], &[], &Default::default())
        .data
        .resources
        .expect("resources");

    assert!(r.pubsub_topics.contains_key("orders"));
    // Subscriptions are keyed "<topic>.<name>", where the topic is the one the
    // binding (`ORDERS`) holds. Durations convert ms → ns.
    let sub = &r.pubsub_subscriptions["orders.process-orders"];
    assert_eq!(sub.topic, "orders");
    assert_eq!(sub.ack_deadline, 30_000 * 1_000_000);
    // Cron schedule uses the "every:<minutes>" convention (24h → 1440), and
    // the job requests its path of the service that declares it.
    let cleanup = r.cron_jobs["cleanup"].def.as_ref().unwrap();
    assert_eq!(cleanup.schedule, "every:1440");
    assert_eq!(cleanup.target_service, "orders");
    assert_eq!(cleanup.target_path, "/internal/cleanup");
}

#[test]
fn extracts_secrets() {
    let src = r#"from encore import secrets

API_KEY = secrets.Secret[str]("ApiKey")
DB_URL = secrets.Secret[str]("DatabaseUrl", scope="service")
SIGNING = secrets.Secret[str]("SigningKey", scope="shared")
"#;
    let (metadata, diagnostics) = parse_app(vec![
        FileInput::encore_service(
            "users/encore.service.json",
            r#"{ "name": "users", "lang": "python" }"#,
        ),
        FileInput::python("users/secrets.py", src),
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
            ("DatabaseUrl", SecretScope::Service, Some("users")),
            ("SigningKey", SecretScope::Shared, None),
        ]
    );
}

#[test]
fn rejects_a_service_scoped_secret_outside_a_service() {
    let src = r#"from encore import secrets

API_KEY = secrets.Secret[str]("ApiKey")
"#;
    let (_, diagnostics) = parse_app(vec![FileInput::python("app/secrets.py", src)]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(
        diagnostics[0].code,
        encore_parser::ir::ErrorCode::SecretOutsideService
    );
    assert!(
        diagnostics[0]
            .message
            .contains("secrets.Secret[str](name, scope=\"shared\")"),
        "the hint should name Python's shared form: {diagnostics:#?}"
    );
}

#[test]
fn resolves_constructors_through_import_forms() {
    // A `from encore.X import Type` import, a fully-qualified `import encore.X`, and
    // a glob `from encore.storage.objects import *` all resolve.
    let src = r#"import encore.storage.postgres
from encore.storage.objects import *

DB = encore.storage.postgres.Database("db", migrations="./m")

FILES = Bucket("files", versioned=False, public=True)
"#;
    let root = app_root("m");
    let app_py = root.path().join("app.py").to_string_lossy().into_owned();
    let (metadata, diagnostics) = parse_app(vec![FileInput::python(app_py, src)]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let mut kinds: Vec<_> = metadata
        .resources
        .iter()
        .map(|r| r.resource.kind())
        .collect();
    kinds.sort_unstable_by_key(|k| format!("{k:?}"));
    assert_eq!(
        kinds,
        vec![
            encore_parser::ir::ResourceKind::Bucket,
            encore_parser::ir::ResourceKind::SqlDatabase,
        ]
    );
}

#[test]
fn max_concurrency_is_at_least_1() {
    let parse = |n: &str| {
        let src = format!(
            r#"from encore import pubsub

T = pubsub.Topic("orders")

S = pubsub.Subscription(T, "s", handler=handle, max_concurrency={n})
"#
        );
        parse_app(vec![FileInput::python("app.py", src.as_str())]).1
    };
    for n in ["1", "2147483647", "None"] {
        let diagnostics = parse(n);
        assert!(diagnostics.is_empty(), "{n}: {diagnostics:#?}");
    }
    for n in ["0", "-1", "2147483648", "N"] {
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
            r#"from encore import pubsub

T = pubsub.Topic("orders")

S = pubsub.Subscription(T, "s", handler=handle, {option})
"#
        );
        let (metadata, diagnostics) = parse_app(vec![FileInput::python("app.py", src.as_str())]);
        let attempts = metadata.resources.iter().find_map(|r| match &r.resource {
            Resource::PubSubSubscription(s) => Some(s.max_attempts),
            _ => None,
        });
        (attempts, diagnostics)
    };
    for (option, want) in [
        ("max_attempts=1", 1),
        ("max_attempts=100", 100),
        ("min_backoff='1s'", 100),
    ] {
        let (attempts, diagnostics) = parse(option);
        assert!(diagnostics.is_empty(), "{option}: {diagnostics:#?}");
        assert_eq!(attempts, Some(want), "{option}");
    }
    for (option, message) in [
        ("max_attempts=0", "between 1 and 100"),
        ("max_attempts=-1", "between 1 and 100"),
        ("max_attempts=101", "between 1 and 100"),
        ("max_attempts=ATTEMPTS", "between 1 and 100"),
        // What it replaced.
        ("max_retries=5", "`max_attempts=5`"),
        ("max_retries=pubsub.INFINITE_RETRIES", "`max_attempts=5`"),
    ] {
        let (_, diagnostics) = parse(option);
        let [d] = diagnostics.as_slice() else {
            panic!("{option}: {diagnostics:#?}");
        };
        assert_eq!(
            d.code,
            encore_parser::ir::ErrorCode::InvalidFieldValue,
            "{option}"
        );
        assert!(d.message.contains(message), "{option}: {}", d.message);
    }
}

/// Whether a query of the given name ran at all in `events`.
fn ran(db: &Database, events: &[salsa::Event], name: &str) -> bool {
    executed_queries(db, events).iter().any(|q| q == name)
}

/// The salsa firewall for Python: a cosmetic edit (a blank line) re-runs `parse`
/// and the cheap `module_items` join to refresh positions, but `structure`
/// backdates (ruff's `ComparableStmt` ignores offsets and trivia), so the resolver
/// (`resolved_items`) and per-resource `resource`/`app_metadata` are skipped.
#[test]
fn firewall_skips_resolver_on_whitespace() {
    let mut db = Database::with_event_log();
    let file = SourceFile::new(
        &db,
        "orders.py".to_string(),
        TOPIC_APP.to_string(),
        FileRole::Python,
        0,
    );
    let ws = Workspace::new(&db, vec![file], None);

    let _ = queries::app_metadata(&db, ws);
    let _ = db.take_events();

    // Insert a blank line at the top: every offset shifts, no structure changes.
    file.set_text(&mut db).to(format!("\n{TOPIC_APP}"));
    let _ = queries::app_metadata(&db, ws);
    let events = db.take_events();

    let item = queries::module_items(&db, ws, file)[0];
    assert_query_ran(&db, queries::parse, file, &events);
    assert!(
        ran(&db, &events, "module_items"),
        "the join re-runs to refresh positions: {:?}",
        executed_queries(&db, &events)
    );
    assert!(
        !ran(&db, &events, "resolved_items"),
        "the resolver must be skipped (structure backdated): {:?}",
        executed_queries(&db, &events)
    );
    assert_query_not_run(&db, queries::resource, item, &events);
    assert_query_not_run(&db, queries::app_metadata, ws, &events);
}

#[test]
fn global_secret_exports_global_scope() {
    use encore_parser::metapb::secret::Scope;

    let (metadata, diagnostics) = parse_app(vec![FileInput::python(
        "lib/keys.py",
        "from encore.secrets import Secret\nKEY = Secret[str](\"ApiKey\", scope=\"global\")\n",
    )]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let resources =
        encore_parser::app_metadata_to_proto(&metadata, &[], &[], &[], &Default::default())
            .data
            .resources
            .unwrap();
    assert_eq!(resources.secrets.len(), 1);
    assert!(matches!(
        &resources.secrets["ApiKey"].scope,
        Some(Scope::Global(_))
    ));
}

#[test]
fn global_and_shared_secrets_share_a_namespace() {
    for (first, second) in [("shared", "global"), ("global", "shared")] {
        let src = format!(
            "from encore import secrets\nFIRST = secrets.Secret[str](\"ApiKey\", scope=\"{first}\")\nSECOND = secrets.Secret[str](\"ApiKey\", scope=\"{second}\")\n"
        );
        let (_, diagnostics) = parse_app(vec![FileInput::python("lib/keys.py", src)]);
        assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
        assert_eq!(
            diagnostics[0].code,
            encore_parser::ir::ErrorCode::DuplicateResource
        );
        // A global secret is not bound by name, so there is nothing to suggest.
        assert_eq!(
            diagnostics[0].message,
            "secret \"ApiKey\" is already defined as a shared secret"
        );
    }
}

/// A Python service cannot import another's declaration, so a second
/// declaration of a shared secret is pointed at the reference form.
#[test]
fn a_duplicate_shared_secret_suggests_named() {
    let (_, diagnostics) = parse_app(vec![
        FileInput::python(
            "users/keys.py",
            "from encore.secrets import Secret\nKEY = Secret[str](\"ApiKey\", scope=\"shared\")\n",
        ),
        FileInput::python(
            "billing/keys.py",
            "from encore.secrets import Secret\nKEY = Secret[str](\"ApiKey\", scope=\"shared\")\n",
        ),
    ]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(
        diagnostics[0].message,
        "secret \"ApiKey\" is already defined as a shared secret; declare it once, and bind it \
         elsewhere with `Secret[str].named(\"ApiKey\")`"
    );
}

/// A secret holds a `str`, says so, and states its scope as a string literal,
/// its one option.
#[test]
fn a_python_secret_declaration_that_cannot_be_read_is_rejected() {
    let cases = [
        (
            r#"Secret[bytes]("Key")"#,
            "a secret holds a `str`: declare it as `Secret[str](\"Key\")`",
        ),
        (
            r#"Secret[Payload]("Key")"#,
            "a secret holds a `str`: declare it as `Secret[str](\"Key\")`",
        ),
        (
            r#"Secret("Key")"#,
            "a secret must name the type of its value: `Secret[str](\"Key\")`",
        ),
        (
            r#"Secret[bytes].named("Key")"#,
            "a secret holds a `str`: declare it as `Secret[str].named(\"Key\")`",
        ),
        (
            r#"Secret.named("Key")"#,
            "a secret must name the type of its value: `Secret[str].named(\"Key\")`",
        ),
        (
            r#"Secret[str]("Key", scope=SCOPE)"#,
            "the scope must be a string literal: \"service\", \"shared\" or \"global\"",
        ),
        (
            r#"Secret[str]("Key", scope="app")"#,
            "unknown scope \"app\": the scope is \"service\", \"shared\" or \"global\"",
        ),
        (
            r#"Secret[str]("Key", shared=True)"#,
            "`shared` is not an option of a secret: its options are `scope`, `description` and \
             `tags`",
        ),
        (
            r#"Secret[str]("Key", **OPTIONS)"#,
            "a Secret's options cannot be unpacked: Encore reads them when the app is built, so \
             write each out as a keyword argument",
        ),
        (
            r#"Secret[str]("Key", scope="shared", description=TEXT)"#,
            "the description must be a string literal",
        ),
    ];
    for (decl, message) in cases {
        let src = format!("from encore.secrets import Secret\n\nKEY = {decl}\n");
        let (metadata, diagnostics) = parse_app(vec![FileInput::python("lib/keys.py", src)]);
        assert!(
            !metadata
                .resources
                .iter()
                .any(|r| matches!(r.resource, Resource::Secret(_))),
            "{decl}"
        );
        assert_eq!(diagnostics.len(), 1, "{decl}: {diagnostics:#?}");
        assert_eq!(
            diagnostics[0].code,
            ErrorCode::InvalidConstructorArguments,
            "{decl}"
        );
        assert_eq!(diagnostics[0].message, message, "{decl}");
    }
}

/// A duplicate resource of a kind the language binds by name is pointed at
/// that language's `named` form; one without, at nothing.
#[test]
fn a_duplicate_resource_suggests_the_languages_named_form() {
    let cases = [
        (
            "from encore.pubsub import Topic\nA = Topic(\"signups\")\nB = Topic(\"signups\")\n",
            "PubSub topic \"signups\" is already defined; declare it once, and bind it elsewhere \
             with `Topic.named(\"signups\")`",
        ),
        (
            "from encore.pubsub import OrderedTopic\nA = OrderedTopic(\"signups\")\nB = OrderedTopic(\"signups\")\n",
            "PubSub topic \"signups\" is already defined; declare it once, and bind it elsewhere \
             with `OrderedTopic.named(\"signups\")`",
        ),
        (
            "from encore.storage.objects import Bucket\nA = Bucket(\"files\")\nB = Bucket(\"files\")\n",
            "bucket \"files\" is already defined; declare it once, and bind it elsewhere with \
             `Bucket.named(\"files\")`",
        ),
    ];
    for (src, expected) in cases {
        let (_, diagnostics) = parse_app(vec![FileInput::python("lib/res.py", src)]);
        let messages: Vec<&str> = diagnostics.iter().map(|d| d.message.as_str()).collect();
        assert_eq!(messages, [expected], "{src}");
    }
}

#[test]
fn python_topic_delivery_defaults_and_false() {
    for option in ["", ", exactly_once=False"] {
        let source = format!("from encore.pubsub import Topic\nT = Topic(\"orders\"{option})\n");
        let (metadata, diagnostics) = parse_app(vec![FileInput::python("orders.py", source)]);
        assert!(diagnostics.is_empty(), "{diagnostics:#?}");
        let Resource::PubSubTopic(topic) = &metadata.resources[0].resource else {
            panic!("expected a topic");
        };
        assert_eq!(
            topic.delivery_guarantee,
            encore_parser::ir::DeliveryGuarantee::AtLeastOnce
        );
    }
}

#[test]
fn python_topic_rejects_nonliteral_delivery_guarantee() {
    for value in ["1", "\"true\"", "None", "enabled"] {
        let source = format!(
            "from encore.pubsub import Topic\nT = Topic(\"orders\", exactly_once={value})\n"
        );
        let (_, diagnostics) = parse_app(vec![FileInput::python("orders.py", source)]);
        assert!(
            diagnostics
                .iter()
                .any(|d| d.code == encore_parser::ir::ErrorCode::InvalidFieldValue),
            "{diagnostics:#?}"
        );
    }
}

#[test]
fn extracts_generic_ordered_topics_through_import_aliases() {
    let source = r#"from encore.pubsub import OrderedTopic as Ordered
T = Ordered[dict[str, int]]("ordered-orders", exactly_once=True)
"#;
    let (metadata, diagnostics) = parse_app(vec![FileInput::python("orders.py", source)]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let Resource::PubSubTopic(topic) = &metadata.resources[0].resource else {
        panic!("expected a topic");
    };
    assert!(topic.ordered);
    assert_eq!(
        topic.delivery_guarantee,
        encore_parser::ir::DeliveryGuarantee::ExactlyOnce
    );
}

#[test]
fn rejects_removed_ordering_attribute_keyword() {
    for constructor in ["Topic", "OrderedTopic"] {
        let source = format!(
            "from encore.pubsub import {constructor}\nT = {constructor}(\"orders\", ordering_attribute=\"id\")\n"
        );
        let (metadata, diagnostics) = parse_app(vec![FileInput::python("orders.py", source)]);
        assert!(metadata.resources.is_empty());
        assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
        assert_eq!(
            diagnostics[0].code,
            encore_parser::ir::ErrorCode::InvalidConstructorArguments
        );
        assert!(
            diagnostics[0]
                .message
                .contains("declare an OrderedTopic and pass ordering_key")
        );
    }
}

#[test]
fn redis_database_accepts_positional_and_keyword_names() {
    for argument in [r#""sessions""#, r#"name="sessions""#] {
        let source =
            format!("from encore.storage.redis import Database\nsessions = Database({argument})\n");
        let (metadata, diagnostics) = parse_app(vec![FileInput::python("resources.py", &source)]);
        assert!(diagnostics.is_empty(), "{argument}: {diagnostics:#?}");
        assert_eq!(metadata.resources.len(), 1);
        let info = &metadata.resources[0];
        assert_eq!(info.bind_name.as_deref(), Some("sessions"));
        let Resource::RedisDatabase(database) = &info.resource else {
            panic!("expected a Redis database: {info:#?}");
        };
        assert_eq!(database.name, "sessions");
        assert!(!database.persistent);
    }
}

#[test]
fn redis_database_rejects_missing_nonliteral_and_duplicate_names() {
    for (argument, message) in [
        ("", "requires a database name"),
        ("name=123", "must be a string literal"),
        ("name=dynamic_name", "must be a string literal"),
        (r#""sessions", name="other""#, "must be supplied only once"),
    ] {
        let source =
            format!("from encore.storage.redis import Database\nsessions = Database({argument})\n");
        let (metadata, diagnostics) = parse_app(vec![FileInput::python("resources.py", &source)]);
        assert!(metadata.resources.is_empty(), "{argument}: {metadata:#?}");
        assert_eq!(diagnostics.len(), 1, "{argument}: {diagnostics:#?}");
        assert_eq!(
            diagnostics[0].code,
            encore_parser::ir::ErrorCode::InvalidConstructorArguments
        );
        assert!(diagnostics[0].message.contains(message), "{diagnostics:#?}");
    }
}

#[test]
fn postgres_rejects_invalid_constructor_arguments() {
    for args in [
        "name='db'",
        "'db', './migrations'",
        "'db', options={}",
        "'db', **options",
        "'db', migrations=path",
        "'db', migrations='../migrations'",
        "'db', migrations='/migrations'",
        "'db', migrations='.'",
        "'db', migrations=''",
        r"'db', migrations=r'.\migrations'",
    ] {
        let root = app_root("migrations");
        let app_py = root.path().join("app.py").to_string_lossy().into_owned();
        let src = format!("from encore.storage.postgres import Database\nDB = Database({args})\n");
        let (_, diagnostics) = parse_app(vec![FileInput::python(app_py, src)]);
        assert!(
            diagnostics
                .iter()
                .any(|d| d.code == encore_parser::ir::ErrorCode::InvalidConstructorArguments),
            "{args}: {diagnostics:#?}"
        );
    }
}

#[test]
fn postgres_accepts_optional_migrations() {
    for args in [
        "'db'",
        "'db', migrations=None",
        "'db', migrations='./migrations'",
    ] {
        let root = app_root("migrations");
        let app_py = root.path().join("app.py").to_string_lossy().into_owned();
        let src = format!("from encore.storage.postgres import Database\nDB = Database({args})\n");
        let (metadata, diagnostics) = parse_app(vec![FileInput::python(app_py, src)]);
        assert!(diagnostics.is_empty(), "{args}: {diagnostics:#?}");
        assert_eq!(metadata.resources.len(), 1);
    }
}

#[test]
fn postgres_import_variants_extract_once() {
    for (import, constructor) in [
        ("import encore", "encore.storage.postgres.Database"),
        ("import encore as e", "e.storage.postgres.Database"),
        ("from encore import storage", "storage.postgres.Database"),
        ("from encore import storage as s", "s.postgres.Database"),
        ("import encore.storage as s", "s.postgres.Database"),
        ("from encore.storage import postgres", "postgres.Database"),
        ("import encore.storage.postgres as pg", "pg.Database"),
        ("from encore.storage.postgres import Database", "Database"),
        ("from encore.storage.postgres import Database as DB", "DB"),
        ("from encore.storage.postgres import *", "Database"),
        (
            "import encore\nfrom encore import storage\nfrom encore.storage import postgres",
            "postgres.Database",
        ),
    ] {
        let source = format!("{import}\ndb = {constructor}(\"orders\")\n");
        let (metadata, diagnostics) = parse_app(vec![FileInput::python("db.py", &source)]);
        assert!(diagnostics.is_empty(), "{import}: {diagnostics:#?}");
        assert_eq!(metadata.resources.len(), 1, "{import}");
        assert!(
            matches!(&metadata.resources[0].resource, Resource::SqlDatabase(db) if db.name == "orders"),
            "{import}"
        );
    }
}

#[test]
fn clickhouse_rejects_invalid_constructor_arguments() {
    for args in [
        "name='events'",
        "'events', './migrations'",
        "'events', source='drizzle'",
        "'events', migrations=path",
        "'events', migrations='../migrations'",
        "'events', migrations='/migrations'",
        "'events', migrations='.'",
    ] {
        let root = app_root("migrations");
        let app_py = root.path().join("app.py").to_string_lossy().into_owned();
        let src =
            format!("from encore.storage.clickhouse import Database\nDB = Database({args})\n");
        let (metadata, diagnostics) = parse_app(vec![FileInput::python(app_py, src)]);
        assert!(metadata.resources.is_empty(), "{args}: {metadata:#?}");
        assert!(
            diagnostics
                .iter()
                .any(|d| d.code == encore_parser::ir::ErrorCode::InvalidConstructorArguments),
            "{args}: {diagnostics:#?}"
        );
    }
}

#[test]
fn clickhouse_accepts_optional_migrations_and_tags() {
    for args in [
        "'events'",
        "'events', migrations=None",
        "'events', migrations='./migrations', tags={'data': 'analytics'}",
    ] {
        let root = app_root("migrations");
        let app_py = root.path().join("app.py").to_string_lossy().into_owned();
        let src = format!(
            "from encore.storage import clickhouse\nEVENTS = clickhouse.Database({args})\n"
        );
        let (metadata, diagnostics) = parse_app(vec![
            FileInput::python(app_py, src),
            FileInput::app_manifest(root.path().join("encore.app.json").to_string_lossy(), "{}"),
        ]);
        assert!(diagnostics.is_empty(), "{args}: {diagnostics:#?}");
        assert_eq!(metadata.resources.len(), 1);
        assert!(
            matches!(&metadata.resources[0].resource, Resource::ClickHouseDatabase(db) if db.name == "events"),
            "{args}"
        );
    }
}

#[test]
fn object_storage_import_variants_extract_once() {
    for (import, constructor) in [
        ("import encore", "encore.storage.objects.Bucket"),
        ("import encore as e", "e.storage.objects.Bucket"),
        ("from encore import storage", "storage.objects.Bucket"),
        ("from encore import storage as s", "s.objects.Bucket"),
        ("import encore.storage as s", "s.objects.Bucket"),
        ("from encore.storage import objects", "objects.Bucket"),
        ("import encore.storage.objects as obj", "obj.Bucket"),
        ("from encore.storage.objects import Bucket", "Bucket"),
        ("from encore.storage.objects import Bucket as B", "B"),
        ("from encore.storage.objects import *", "Bucket"),
    ] {
        let source = format!("{import}\nbucket = {constructor}(\"uploads\")\n");
        let (metadata, diagnostics) = parse_app(vec![FileInput::python("storage.py", &source)]);
        assert!(diagnostics.is_empty(), "{import}: {diagnostics:#?}");
        assert_eq!(metadata.resources.len(), 1, "{import}");
        assert!(
            matches!(&metadata.resources[0].resource, Resource::Bucket(bucket) if bucket.name == "uploads"),
            "{import}"
        );
    }
}

/// The metrics `src` declares in the service `app`, with the diagnostics.
fn metrics(src: &str) -> (Vec<Metric>, Vec<Diagnostic>) {
    metrics_of(vec![
        FileInput::encore_service(
            "app/encore.service.json",
            r#"{"name": "app", "lang": "python"}"#,
        ),
        FileInput::python("app/metrics.py", src),
    ])
}

/// The metrics `files` declare, with the diagnostics.
fn metrics_of(files: Vec<FileInput>) -> (Vec<Metric>, Vec<Diagnostic>) {
    let (metadata, diagnostics) = parse_app(files);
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

/// A metric's labels' keys.
fn keys(metric: &Metric) -> Vec<&str> {
    metric.labels.iter().map(|l| l.key.as_str()).collect()
}

#[test]
fn every_python_metric_kind_comes_in_every_scope_and_as_a_group() {
    let kinds = [
        ("Counter", MetricKind::Counter),
        ("UpDownCounter", MetricKind::UpDownCounter),
        ("Gauge", MetricKind::Gauge),
        ("Histogram", MetricKind::Histogram { buckets: vec![] }),
    ];
    // No `scope` is the service's own, as `scope="service"` is.
    let scopes = [
        ("", "", MetricScope::Service),
        ("service", ", scope=\"service\"", MetricScope::Service),
        ("shared", ", scope=\"shared\"", MetricScope::Shared),
        ("global", ", scope=\"global\"", MetricScope::Global),
    ];
    let mut src = String::from(
        "from typing import TypedDict\n\nfrom encore import metrics\nfrom encore.metrics import *\n\n\n\
         class Outcome(TypedDict):\n    status: int\n\n\n",
    );
    let mut expected = Vec::new();
    for (kind_name, kind) in kinds {
        for (scope_name, option, scope) in scopes {
            let name = format!("{scope_name}{}", kind_name.to_lowercase());
            src += &format!("A_{name} = metrics.{kind_name}(\"{name}\"{option})\n");
            src +=
                &format!("B_{name} = {kind_name}Group[Outcome](\"{name}_by_outcome\"{option})\n");
            expected.push((name.clone(), kind.clone(), scope, Vec::<&str>::new()));
            expected.push((
                format!("{name}_by_outcome"),
                kind.clone(),
                scope,
                vec!["status"],
            ));
        }
    }
    let (found, diagnostics) = metrics(&src);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let found: Vec<_> = found
        .iter()
        .map(|m| (m.name.clone(), m.kind.clone(), m.scope, keys(m)))
        .collect();
    assert_eq!(found, expected);
}

#[test]
fn a_python_metric_takes_its_options_as_keyword_arguments() {
    let (found, diagnostics) = metrics(
        r#"from encore import metrics

ORDERS = metrics.Counter("orders", unit="{order}", description="Orders placed.")
LATENCY = metrics.Histogram("latency", unit="s", buckets=[-2.5, 0.1, 1])
SIZES = metrics.Histogram("sizes", buckets=(1, 2))
"#,
    );
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let found: Vec<_> = found
        .iter()
        .map(|m| {
            (
                m.name.as_str(),
                m.unit.as_deref(),
                m.description.as_deref(),
                buckets(m),
            )
        })
        .collect();
    assert_eq!(
        found,
        [
            ("orders", Some("{order}"), Some("Orders placed."), vec![]),
            ("latency", Some("s"), None, vec![-2.5, 0.1, 1.0]),
            ("sizes", None, None, vec![1.0, 2.0]),
        ]
    );
}

#[test]
fn a_python_groups_labels_are_its_typed_dicts_fields() {
    let (found, diagnostics) = metrics(
        r#"import typing

from encore import metrics


class Base(typing.TypedDict):
    method: str
    """The request's method."""


class Outcome(Base, total=False):
    """Not a label's description."""

    statusCode: int
    HTTPVersion: str


REQUESTS = metrics.CounterGroup[Outcome]("requests")
OPEN = metrics.GaugeGroup["Outcome"]("open")
"#,
    );
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let [requests, open] = &found[..] else {
        panic!("two metrics: {found:#?}");
    };
    assert_eq!(keys(requests), ["method", "status_code", "http_version"]);
    assert_eq!(
        requests.labels[0].description.as_deref(),
        Some("The request's method.")
    );
    assert_eq!(requests.labels[1].description, None);
    assert_eq!(keys(open), keys(requests));
}

/// A label type is found in any module the metric's imports reach: by name,
/// through a module, or re-imported by a package.
#[test]
fn a_python_label_type_resolves_across_modules() {
    let (found, diagnostics) = metrics_of(vec![
        FileInput::encore_service(
            native_path("app/encore.service.json"),
            r#"{"name": "app", "lang": "python"}"#,
        ),
        FileInput::python(
            native_path("app/labels.py"),
            "from typing import TypedDict\n\n\nclass Outcome(TypedDict):\n    status: int\n\n\n\
             class Plan(TypedDict):\n    paid: bool\n",
        ),
        FileInput::python(
            native_path("app/shared/__init__.py"),
            "from ..labels import Outcome as Result\n",
        ),
        FileInput::python(
            native_path("app/metrics.py"),
            r#"from encore import metrics

from . import labels
from .labels import Outcome
from .shared import Result

REQUESTS = metrics.CounterGroup[Outcome]("requests")
SIGNUPS = metrics.GaugeGroup[labels.Plan]("signups")
LATENCY = metrics.HistogramGroup[Result]("latency")
"#,
        ),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let found: Vec<_> = found.iter().map(|m| (m.name.as_str(), keys(m))).collect();
    assert_eq!(
        found,
        [
            ("requests", vec!["status"]),
            ("signups", vec!["paid"]),
            ("latency", vec!["status"]),
        ]
    );
}

/// A label type inherits the fields of a base another module declares.
#[test]
fn a_python_label_type_inherits_a_base_of_another_module() {
    let (found, diagnostics) = metrics_of(vec![
        FileInput::encore_service(
            native_path("app/encore.service.json"),
            r#"{"name": "app", "lang": "python"}"#,
        ),
        FileInput::python(
            native_path("app/base.py"),
            "from dataclasses import dataclass\nfrom typing import TypedDict\n\n\n\
             @dataclass\nclass Base:\n    region: str\n\n\n\
             class Dict(TypedDict):\n    plan: str\n",
        ),
        FileInput::python(
            native_path("app/metrics.py"),
            r#"from dataclasses import dataclass

from encore import metrics

from . import base
from .base import Base


@dataclass
class Outcome(Base):
    status: int


class Plan(base.Dict):
    paid: bool


REQUESTS = metrics.CounterGroup[Outcome]("requests")
SIGNUPS = metrics.GaugeGroup[Plan]("signups")
"#,
        ),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let found: Vec<_> = found.iter().map(|m| (m.name.as_str(), keys(m))).collect();
    assert_eq!(
        found,
        [
            ("requests", vec!["region", "status"]),
            ("signups", vec!["plan", "paid"]),
        ]
    );
}

/// Two fields keyed alike in snake_case are one label twice.
#[test]
fn a_python_label_type_with_two_fields_keyed_alike_is_rejected() {
    let (_, diagnostics) = metrics(
        r#"from typing import TypedDict

from encore import metrics


class Base(TypedDict):
    statusCode: str


class Dup(Base):
    status_code: str


DUP = metrics.CounterGroup[Dup]("dup")
"#,
    );
    let messages: Vec<(ErrorCode, &str)> = diagnostics
        .iter()
        .map(|d| (d.code, d.message.as_str()))
        .collect();
    assert_eq!(
        messages,
        [(
            ErrorCode::InvalidConstructorArguments,
            "invalid label type for metric \"dup\": two labels of `Dup` are named `status_code`"
        )]
    );
}

#[test]
fn a_python_label_type_that_names_no_typed_dict_is_rejected() {
    let (found, diagnostics) = metrics_of(vec![
        FileInput::encore_service(
            "app/encore.service.json",
            r#"{"name": "app", "lang": "python"}"#,
        ),
        FileInput::python(
            "app/metrics.py",
            r#"from encore import metrics


class Plain:
    status: int


REQUESTS = metrics.CounterGroup[Outcome]("requests")
PLAIN = metrics.GaugeGroup[Plain]("plain")
UNNAMED = metrics.GaugeGroup[dict[str, int]]("unnamed")
BARE = metrics.GaugeGroup("bare")
OPEN = metrics.Gauge("open")
"#,
        ),
        FileInput::python(
            "app/labels.py",
            "from typing import TypedDict\n\n\nclass Outcome(TypedDict):\n    status: int\n",
        ),
    ]);
    let names: Vec<&str> = found.iter().map(|m| m.name.as_str()).collect();
    assert_eq!(names, ["requests", "plain", "open"]);
    let mut messages: Vec<(ErrorCode, &str)> = diagnostics
        .iter()
        .map(|d| (d.code, d.message.as_str()))
        .collect();
    messages.sort_by_key(|m| m.1);
    assert_eq!(messages.len(), 4, "{messages:#?}");
    assert!(
        messages
            .iter()
            .all(|(code, _)| *code == ErrorCode::InvalidConstructorArguments)
    );
    assert!(
        messages[0].1.contains(
            "a GaugeGroup's label type must be a TypedDict or a dataclass named by its subscript"
        ),
        "{messages:#?}"
    );
    assert!(
        messages[1]
            .1
            .contains("a GaugeGroup's label type must be named by its subscript"),
        "{messages:#?}"
    );
    assert!(
        messages[2].1.contains(
            "label type `Outcome` for metric \"requests\" is not a TypedDict or dataclass"
        ) && messages[2].1.contains("is declared in app/labels.py"),
        "{messages:#?}"
    );
    assert!(
        messages[3]
            .1
            .contains("declare `Plain` as a class deriving from `TypedDict`"),
        "{messages:#?}"
    );
}

/// Editing a label type in another module, its docstrings too, changes the
/// labels of the groups naming it.
#[test]
fn editing_a_python_label_type_updates_its_groups_labels() {
    let mut db = Database::new();
    let labels = |fields: &str| {
        format!("from typing import TypedDict\n\n\nclass Outcome(TypedDict):\n{fields}")
    };
    let files = vec![
        SourceFile::new(
            &db,
            native_path("app/metrics.py"),
            "from encore import metrics\n\nfrom .labels import Outcome\n\n\
             REQUESTS = metrics.CounterGroup[Outcome](\"requests\")\n"
                .to_string(),
            FileRole::Python,
            0,
        ),
        SourceFile::new(
            &db,
            native_path("app/labels.py"),
            labels("    status: int\n"),
            FileRole::Python,
            1,
        ),
    ];
    let label_file = files[1];
    let ws = Workspace::new(&db, files, None);
    let labels_of = |db: &Database| -> Vec<(String, Option<String>)> {
        let md = queries::app_metadata(db, ws);
        let Resource::Metric(m) = &md.resources[0].resource else {
            panic!("a metric: {md:#?}");
        };
        m.labels
            .iter()
            .map(|l| (l.key.clone(), l.description.clone()))
            .collect()
    };
    assert_eq!(labels_of(&db), [("status".to_string(), None)]);

    label_file.set_text(&mut db).to(labels(
        "    status: int\n    \"\"\"The response's status.\"\"\"\n    cached: bool\n",
    ));
    assert_eq!(
        labels_of(&db),
        [
            (
                "status".to_string(),
                Some("The response's status.".to_string())
            ),
            ("cached".to_string(), None),
        ]
    );
}

#[test]
fn a_python_metric_declaration_that_cannot_be_read_is_rejected() {
    let cases = [
        (
            r#"metrics.Counter("a", "s")"#,
            "Counter takes the metric name alone",
        ),
        (
            r#"metrics.Counter(NAME)"#,
            "metric name must be a string literal",
        ),
        (
            r#"metrics.Counter("a", unit=UNIT)"#,
            "the unit must be a string literal",
        ),
        (
            r#"metrics.Counter("a", description=f"x")"#,
            "the description must be a string literal",
        ),
        (
            r#"metrics.Counter("a", buckets=[1])"#,
            "`buckets` is not an option of a Counter: its options are `scope`, `unit`, \
             `description` and `tags`",
        ),
        (
            r#"metrics.Counter("a", scope=SCOPE)"#,
            "the scope must be a string literal",
        ),
        (
            r#"metrics.CounterGroup[dict]("a", scope="app")"#,
            "unknown scope \"app\": the scope is \"service\", \"shared\" or \"global\"",
        ),
        (
            r#"metrics.Histogram("a", max_buckets=10)"#,
            "`max_buckets` is not an option of a Histogram",
        ),
        (
            r#"metrics.Histogram("a", **OPTIONS)"#,
            "a Histogram's options cannot be unpacked: Encore reads them",
        ),
        (
            r#"metrics.Histogram("a", buckets=BOUNDS)"#,
            "buckets must be literal numbers",
        ),
        (
            r#"metrics.Histogram("a", buckets=[1.0, LIMIT])"#,
            "buckets must be literal numbers",
        ),
    ];
    for (decl, message) in cases {
        let src = format!("from encore import metrics\n\nM = {decl}\n");
        let (found, diagnostics) = metrics(&src);
        assert!(found.is_empty(), "{decl}: {found:?}");
        assert_eq!(diagnostics.len(), 1, "{decl}: {diagnostics:#?}");
        assert_eq!(
            diagnostics[0].code,
            ErrorCode::InvalidConstructorArguments,
            "{decl}"
        );
        assert!(
            diagnostics[0].message.contains(message),
            "{decl}: {}",
            diagnostics[0].message
        );
    }
}

#[test]
fn a_python_service_metric_must_be_declared_in_a_service() {
    let (found, diagnostics) = metrics_of(vec![FileInput::python(
        "lib/metrics.py",
        "from encore import metrics\n\n\
         A = metrics.Counter(\"a\")\nB = metrics.Counter(\"b\", scope=\"shared\")\nC = metrics.Counter(\"c\", scope=\"global\")\n",
    )]);
    assert_eq!(found.len(), 3);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert!(
        diagnostics[0]
            .message
            .contains("metric \"a\" must be declared inside a service"),
        "{}",
        diagnostics[0].message
    );
}

/// A histogram's buckets; empty for every other kind.
fn buckets(metric: &Metric) -> Vec<f64> {
    match &metric.kind {
        MetricKind::Histogram { buckets } => buckets.clone(),
        _ => Vec::new(),
    }
}

#[test]
fn redis_database_reads_whether_it_is_persistent() {
    for (argument, persistent) in [
        (r#""ledger", persistent=True"#, true),
        (r#""cache", persistent=False"#, false),
    ] {
        let source =
            format!("from encore.storage.redis import Database\ndb = Database({argument})\n");
        let (metadata, diagnostics) = parse_app(vec![FileInput::python("resources.py", &source)]);
        assert!(diagnostics.is_empty(), "{argument}: {diagnostics:#?}");
        let Resource::RedisDatabase(database) = &metadata.resources[0].resource else {
            panic!("expected a Redis database");
        };
        assert_eq!(database.persistent, persistent, "{argument}");
    }

    let source = "from encore.storage.redis import Database\nflag = True\ndb = Database(\"x\", persistent=flag)\n";
    let (_, diagnostics) = parse_app(vec![FileInput::python("resources.py", source)]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(
        diagnostics[0].code,
        encore_parser::ir::ErrorCode::InvalidFieldValue
    );
}

/// The bucket a Python module declaring one bucket gets, its diagnostics and
/// the module's source.
fn bucket_of(decl: &str) -> (Option<encore_parser::ir::Bucket>, Vec<Diagnostic>, String) {
    let src = format!(
        "from encore.storage import objects\nfrom encore.storage.objects import LifecycleRule as Rule\n\ndays = 1\n\n{decl}\n"
    );
    let (metadata, diagnostics) = parse_app(vec![FileInput::python("app.py", &src)]);
    let bucket = metadata.resources.iter().find_map(|r| match &r.resource {
        Resource::Bucket(b) => Some(b.clone()),
        _ => None,
    });
    (bucket, diagnostics, src)
}

#[test]
fn a_buckets_storage_class_lifecycle_and_retention_are_read() {
    use encore_parser::ir::{LifecycleRule, StorageClass};

    let (bucket, diagnostics, _) = bucket_of(
        r#"uploads = objects.Bucket(
    "uploads",
    versioned=True,
    storage_class="infrequent",
    lifecycle=[
        objects.LifecycleRule(prefix="tmp/", delete_after_days=1),
        Rule(prefix="logs/", move_to_infrequent_after_days=30,
             move_to_cold_after_days=90, delete_after_days=365),
        objects.LifecycleRule(delete_noncurrent_after_days=30, keep_noncurrent_versions=5,
                              prefix=None),
    ],
    retention=objects.Retention(days=1),
    object_retention=True,
)"#,
    );
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let bucket = bucket.expect("a bucket");
    assert_eq!(bucket.storage_class, StorageClass::Infrequent);
    assert_eq!(
        bucket.lifecycle,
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
    assert_eq!(bucket.retention_days, Some(1));
    assert!(bucket.object_retention);

    let (bucket, diagnostics, _) = bucket_of(
        r#"media = objects.Bucket("media", storage_class="auto", retention=objects.Retention(2555), lifecycle=())"#,
    );
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let bucket = bucket.expect("a bucket");
    assert_eq!(bucket.storage_class, StorageClass::Auto);
    assert_eq!(bucket.retention_days, Some(2555));
}

/// Each bucket rule's diagnostic, worded for Python, with the text it
/// underlines.
#[test]
fn a_buckets_lifecycle_and_retention_are_checked() {
    use ErrorCode::*;

    let cases: &[(&str, ErrorCode, &str, &str)] = &[
        (
            r#"lifecycle=[objects.LifecycleRule(prefix="a/")]"#,
            InvalidBucketLifecycle,
            "a lifecycle rule needs an action: one or more of `move_to_infrequent_after_days`",
            r#"objects.LifecycleRule(prefix="a/")"#,
        ),
        (
            "lifecycle=[objects.LifecycleRule(move_to_infrequent_after_days=30, move_to_cold_after_days=59)]",
            InvalidBucketLifecycle,
            "`move_to_cold_after_days` is at least 30 days after `move_to_infrequent_after_days` \
             (30), so at least 60 (got 59)",
            "59",
        ),
        (
            "lifecycle=[objects.LifecycleRule(keep_noncurrent_versions=2)]",
            InvalidBucketLifecycle,
            "`keep_noncurrent_versions` has no effect: bucket \"b\" is not versioned, so it keeps \
             no noncurrent versions. Declare it with `versioned=True`",
            "2",
        ),
        (
            "retention=objects.Retention(days=10), lifecycle=[objects.LifecycleRule(delete_after_days=5)]",
            InvalidBucketLifecycle,
            "`delete_after_days` (5) is shorter than the bucket's retention (10 days)",
            "5",
        ),
        (
            r#"storage_class="archive""#,
            InvalidFieldValue,
            "storage_class must be \"standard\", \"infrequent\", \"cold\" or \"auto\"",
            r#""archive""#,
        ),
        (
            "lifecycle=[objects.LifecycleRule(delete_after_days=days)]",
            InvalidConfig,
            "delete_after_days must be an integer literal",
            "days",
        ),
        (
            "lifecycle=[dict(delete_after_days=1)]",
            InvalidConfig,
            "a lifecycle rule must be objects.LifecycleRule(...)",
            "dict(delete_after_days=1)",
        ),
        (
            "retention=7",
            InvalidConfig,
            "retention must be objects.Retention(days=…)",
            "7",
        ),
        (
            "lifecycle=[objects.LifecycleRule(**rule)]",
            InvalidConfig,
            "lifecycle rule arguments must be written directly, not unpacked",
            "rule",
        ),
        (
            "versioned=days > 0",
            InvalidFieldValue,
            "versioned must be a boolean literal",
            "days > 0",
        ),
        (
            "object_retention=days",
            InvalidFieldValue,
            "object_retention must be a boolean literal",
            "days",
        ),
    ];
    for (config, code, message, underlined) in cases {
        let (_, diagnostics, src) = bucket_of(&format!("b = objects.Bucket(\"b\", {config})"));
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

/// Arguments Encore can't read when the app is built, `**kwargs` or `*args`,
/// are refused for every resource rather than taken as the defaults.
#[test]
fn a_resources_arguments_cant_be_unpacked() {
    let cases: &[(&str, &str, &str)] = &[
        ("B = objects.Bucket(\"b\", **opts)", "Bucket", "opts"),
        ("T = pubsub.Topic(\"t\", **opts)", "Topic", "opts"),
        ("DB = postgres.Database(\"db\", **opts)", "Database", "opts"),
        ("R = redis.Database(\"r\", **opts)", "Database", "opts"),
        ("E = clickhouse.Database(\"e\", **opts)", "Database", "opts"),
        ("J = cron.Job(\"j\", **opts)", "Job", "opts"),
        ("B = objects.Bucket(*args)", "Bucket", "*args"),
        ("F = reqctx.Field[str](\"f\", **opts)", "Field", "opts"),
        ("C = config.Config[str](\"c\", **opts)", "Config", "opts"),
        ("K = secrets.Secret[str](\"K\", **opts)", "Secret", "opts"),
        ("M = metrics.Counter(\"m\", **opts)", "Counter", "opts"),
    ];
    for (decl, callee, underlined) in cases {
        let src = format!(
            "from encore import pubsub, cron, reqctx, config, secrets, metrics\nfrom encore.storage import clickhouse, objects, postgres, redis\n\nopts = {{}}\nargs = []\n\n{decl}\n"
        );
        let (metadata, diagnostics) = parse_app(vec![FileInput::python("app.py", &src)]);
        assert!(
            metadata.resources.is_empty(),
            "{decl}: {:#?}",
            metadata.resources
        );
        assert_eq!(diagnostics.len(), 1, "{decl}: {diagnostics:#?}");
        let d = &diagnostics[0];
        assert_eq!(d.code, ErrorCode::InvalidConstructorArguments, "{decl}");
        assert!(
            d.message.starts_with(&format!("a {callee}'s "))
                && d.message.contains("cannot be unpacked"),
            "{decl}: {}",
            d.message
        );
        let range = d.range.expect("has a range");
        assert_eq!(
            &src[range.lo as usize..range.hi as usize],
            *underlined,
            "{decl}"
        );
    }
}

/// Every kind of resource, each tagged, in the `orders` service.
const TAGGED: &str = r#"from dataclasses import dataclass

from encore import cron, metrics, pubsub, reqctx, secrets
from encore.config import Config
from encore.storage import clickhouse, objects, postgres, redis


@dataclass
class Checkout:
    currency: str


ORDERS = pubsub.Topic("orders", tags={"data": "pii"})
ORDERS_SUB = pubsub.Subscription(ORDERS, "process-orders", handler=handle, tags={"data": "pii"})
DB = postgres.Database("orders_db", tags={"data": "pci", "tier": "core"})
UPLOADS = objects.Bucket("uploads", versioned=True, tags={"data": "pii"})
CLEANUP = cron.Job("cleanup", path="/cleanup", every="24h", tags={"owner": "ops"})
REQUESTS = metrics.Counter("requests_total", tags={"owner": "ops"})
REDIS = redis.Database("primary", tags={"tier": "cache"})
EVENTS = clickhouse.Database("events", tags={"data": "analytics"})
API_KEY = secrets.Secret[str]("ApiKey", tags={"data": "secret"})
CHECKOUT = Config[Checkout]("checkout", tags={"owner": "billing"})
TENANT = reqctx.Field[str]("tenant-id", trace=True, tags={"data": "pii"})
PLAIN = pubsub.Topic("plain", tags=None)
"#;

/// Parses `src` as the `orders` service's.
fn tagged(src: &str) -> (encore_parser::AppMetadata, Vec<Diagnostic>) {
    parse_app(vec![
        FileInput::app_manifest(native_path("/app/encore.app.json"), "{}"),
        FileInput::new(
            native_path("/app/pyproject.toml"),
            "[project]\nname = \"app\"\n",
            FileRole::PyProject,
        ),
        FileInput::encore_service(
            native_path("/app/orders/encore.service.json"),
            r#"{ "name": "orders", "lang": "python" }"#,
        ),
        FileInput::python(native_path("/app/orders/main.py"), src),
    ])
}

#[test]
fn every_python_resource_kind_declares_tags() {
    let (metadata, diagnostics) = tagged(TAGGED);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let mut tags: Vec<(String, Vec<(String, String)>)> = metadata
        .resources
        .iter()
        .map(|info| {
            let name = match &info.resource {
                Resource::PubSubTopic(r) => &r.name,
                Resource::PubSubSubscription(r) => &r.name,
                Resource::SqlDatabase(r) => &r.name,
                Resource::Bucket(r) => &r.name,
                Resource::CronJob(r) => &r.name,
                Resource::Secret(r) => &r.name,
                Resource::Metric(r) => &r.name,
                Resource::RedisDatabase(r) => &r.name,
                Resource::Config(r) => &r.name,
                Resource::ContextField(r) => &r.name,
                Resource::ClickHouseDatabase(r) => &r.name,
            };
            let tags = info
                .resource
                .tags()
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            (name.clone(), tags)
        })
        .collect();
    tags.sort();
    let pair = |k: &str, v: &str| (k.to_string(), v.to_string());
    assert_eq!(
        tags,
        vec![
            ("ApiKey".to_string(), vec![pair("data", "secret")]),
            ("checkout".to_string(), vec![pair("owner", "billing")]),
            ("cleanup".to_string(), vec![pair("owner", "ops")]),
            ("events".to_string(), vec![pair("data", "analytics")]),
            ("orders".to_string(), vec![pair("data", "pii")]),
            (
                "orders_db".to_string(),
                vec![pair("data", "pci"), pair("tier", "core")]
            ),
            ("plain".to_string(), vec![]),
            ("primary".to_string(), vec![pair("tier", "cache")]),
            ("process-orders".to_string(), vec![pair("data", "pii")]),
            ("requests_total".to_string(), vec![pair("owner", "ops")]),
            ("tenant-id".to_string(), vec![pair("data", "pii")]),
            ("uploads".to_string(), vec![pair("data", "pii")]),
        ]
    );
}

#[test]
fn python_tags_must_be_written_out() {
    for (tags, message) in [
        ("TAGS", "tags must be a dict of string literals"),
        (
            "dict(data=\"pci\")",
            "tags must be a dict of string literals",
        ),
        ("{**TAGS}", "tags must be a dict of string literals"),
        (
            "{\"data\": f\"{X}\"}",
            "tags must be a dict of string literals",
        ),
        ("{\"data\": 1}", "tags must be a dict of string literals"),
        ("{KEY: \"pci\"}", "tags must be a dict of string literals"),
        (
            "{\"data\": \"pci\", \"data\": \"pii\"}",
            "tag \"data\" is written twice",
        ),
    ] {
        for decl in [
            format!("pubsub.Topic(\"orders\", tags={tags})"),
            format!("secrets.Secret[str](\"ApiKey\", tags={tags})"),
            format!("metrics.Counter(\"requests_total\", tags={tags})"),
            format!("Config[Checkout](\"checkout\", tags={tags})"),
        ] {
            let src = format!(
                "from dataclasses import dataclass\n\
                 from encore import metrics, pubsub, secrets\n\
                 from encore.config import Config\n\n\
                 @dataclass\nclass Checkout:\n    currency: str\n\n\
                 X = 1\nTAGS = {{}}\nKEY = \"data\"\nR = {decl}\n"
            );
            let (metadata, diagnostics) = tagged(&src);
            assert!(metadata.resources.is_empty(), "{decl}: {metadata:#?}");
            assert_eq!(diagnostics.len(), 1, "{decl}: {diagnostics:#?}");
            assert!(
                diagnostics[0].message.contains(message),
                "{decl}: {diagnostics:#?}"
            );
        }
    }
}

#[test]
fn python_tags_follow_the_tag_rules() {
    let (metadata, diagnostics) = tagged(
        "from encore import pubsub\nORDERS = pubsub.Topic(\"orders\", tags={\"Data\": \"pci\"})\n",
    );
    assert_eq!(metadata.resources.len(), 1);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].code, ErrorCode::InvalidTags);
    assert!(
        diagnostics[0].message.contains("invalid tag key \"Data\""),
        "{diagnostics:#?}"
    );
}

#[test]
fn subscription_durations_are_read_or_reported_at_the_value() {
    for (field, value) in [
        ("ack_deadline", "ACK"),
        ("ack_deadline", "'1.5m'"),
        ("message_retention", "'2months'"),
        ("min_backoff", "30"),
        ("max_backoff", "''"),
        ("max_backoff", "'18446744073709551615ms'"),
    ] {
        let src = format!(
            "{TOPIC_APP}\nACK = '60s'\nS = pubsub.Subscription(ORDERS, 's', handler=h, {field}={value})\n"
        );
        let (metadata, diagnostics) = parse_app(vec![FileInput::python("app.py", &src)]);
        assert_eq!(metadata.resources.len(), 1, "{src}");
        assert_eq!(diagnostics.len(), 1, "{src}: {diagnostics:#?}");
        let d = &diagnostics[0];
        assert_eq!(d.code, ErrorCode::InvalidFieldValue);
        assert!(d.message.contains(field), "{d:?}");
        let range = d.range.unwrap();
        assert_eq!(&src[range.lo as usize..range.hi as usize], value);
    }
}

#[test]
fn subscription_duration_literals_and_defaults_reach_the_proto() {
    let src = r#"from encore import pubsub
T = pubsub.Topic("orders")
S = pubsub.Subscription(T, "custom", handler=h, ack_deadline="60s",
    message_retention="2w", min_backoff="250ms", max_backoff="1h30m")
D = pubsub.Subscription(T, "defaults", handler=h)
N = pubsub.Subscription(T, "none", handler=h, ack_deadline=None,
    message_retention=None, min_backoff=None, max_backoff=None,
    max_attempts=None, max_concurrency=None, filter=None, worker=None)
"#;
    let app = encore_parser::parse_app_with_usage(vec![FileInput::python("app.py", src)]);
    assert!(app.diagnostics.is_empty(), "{:#?}", app.diagnostics);
    let subs = app.to_proto().data.resources.unwrap().pubsub_subscriptions;
    let durations = |name: &str| {
        let sub = &subs[name];
        let retry = sub.retry_policy.as_ref().unwrap();
        [
            sub.ack_deadline,
            sub.message_retention,
            retry.min_backoff,
            retry.max_backoff,
        ]
    };
    assert_eq!(
        durations("orders.custom"),
        [60_000, 1_209_600_000, 250, 5_400_000].map(|ms| ms * 1_000_000)
    );
    let defaults = [30_000, 604_800_000, 10_000, 600_000].map(|ms| ms * 1_000_000);
    assert_eq!(durations("orders.defaults"), defaults);
    assert_eq!(durations("orders.none"), defaults);
}

#[test]
fn constructors_reject_ignored_arguments_and_missing_handlers() {
    for (call, message) in [
        ("pubsub.Topic('t', exactly_onc=True)", "exactly_onc"),
        (
            "pubsub.Topic.named('t', exactly_once=True)",
            "only the resource name",
        ),
        ("config.Config[str]('x', 'global')", "positional"),
        ("pubsub.OrderedTopic('t', True)", "positional"),
        (
            "pubsub.Subscription(T, 's', handler=h, ack_deadine='60s')",
            "ack_deadine",
        ),
        ("pubsub.Subscription(T, 's')", "handler"),
        ("pubsub.Subscription(T, 's', handler=None)", "handler"),
        ("pubsub.Subscription(T, 's', h)", "positional"),
        ("redis.Database('db', persistant=True)", "persistant"),
        ("redis.Database('db', True)", "positional"),
        ("objects.Bucket('b', versioning=True)", "versioning"),
        ("objects.Bucket('b', True)", "positional"),
        (
            "objects.Bucket('b', lifecycle=[objects.LifecycleRule(prefx='tmp/', delete_after_days=1)])",
            "prefx",
        ),
        (
            "cron.Job('j', path='/j', every='1h', run_inn={})",
            "run_inn",
        ),
    ] {
        let src = format!(
            "from encore import pubsub, cron, config\nfrom encore.storage import objects, redis\nR = {call}\n"
        );
        let (metadata, diagnostics) = parse_app(vec![FileInput::python("app.py", src)]);
        assert!(metadata.resources.is_empty(), "{call}");
        assert_eq!(diagnostics.len(), 1, "{call}: {diagnostics:#?}");
        let d = &diagnostics[0];
        assert_eq!(d.code, ErrorCode::InvalidConstructorArguments);
        assert!(d.message.contains(message), "{call}: {d:?}");
        assert!(d.range.is_some());
    }
}
