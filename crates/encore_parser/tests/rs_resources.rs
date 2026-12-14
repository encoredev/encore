//! End-to-end extraction for the Rust frontend, plus the salsa firewall
//! behaviour. Unlike the Go tests these need no external toolchain — `syn` parses
//! in-process.

use encore_parser::db::Database;
use encore_parser::ir::{
    CronJobSchedule, Diagnostic, ErrorCode, Metric, MetricKind, MetricScope, Resource, SecretScope,
};
use encore_parser::queries::{self, FileRole, SourceFile, Workspace};
use encore_parser::testing::{
    assert_query_not_run, assert_query_ran, executed_queries, native_path,
};
use encore_parser::{FileInput, parse_app};
use salsa::Setter;

const TOPIC_APP: &str = r#"use encore::pubsub::OrderedTopic;

struct OrderEvent {
    id: String,
}

/// Orders is the orders topic.
static ORDERS: OrderedTopic<OrderEvent> = OrderedTopic::new("orders").exactly_once();
"#;

#[test]
fn extracts_a_rust_topic() {
    let (metadata, diagnostics) = parse_app(vec![FileInput::rust("orders.rs", TOPIC_APP)]);
    assert!(
        diagnostics.is_empty(),
        "unexpected diagnostics: {diagnostics:#?}"
    );
    assert_eq!(metadata.resources.len(), 1, "{metadata:#?}");

    let info = &metadata.resources[0];
    assert_eq!(info.bind_name.as_deref(), Some("ORDERS"));
    assert_eq!(info.doc.as_deref(), Some("Orders is the orders topic."));
    match &info.resource {
        Resource::PubSubTopic(topic) => {
            assert_eq!(topic.name, "orders");
            assert_eq!(
                topic.delivery_guarantee,
                encore_parser::ir::DeliveryGuarantee::ExactlyOnce
            );
            assert!(topic.ordered);
        }
        other => panic!("expected a topic, got {other:#?}"),
    }
}

/// A Rust file exercising every milestone-1 infrastructure resource.
const ALL_RESOURCES: &str = r#"use std::time::Duration;

use encore::pubsub::{OrderedTopic, Subscription};
use encore::storage::postgres::Database;
use encore::objects::Bucket;
use encore::cron::{Job, Schedule};
use encore::metrics::{Counter, GaugeGroup, Histogram, Labels};
use encore::storage::redis;
use encore::secrets::Secret;

struct OrderEvent {
    id: String,
}

#[derive(Labels)]
struct Request {
    method: String,
}

/// Orders is the orders topic.
static ORDERS: OrderedTopic<OrderEvent> = OrderedTopic::new("orders").exactly_once();

#[encore::pubsub::register]
static ORDERS_SUB: Subscription<OrderEvent> =
    Subscription::new(&ORDERS, "process-orders", process_orders)
        .ack_deadline(Duration::from_secs(30))
        .max_concurrency(5)
        .min_backoff(Duration::from_millis(10 * 1000))
        .max_attempts(10);

static DB: Database = Database::new("orders_db").migrations("./migrations");

static UPLOADS: Bucket = Bucket::new("uploads").versioned();

/// Removes what nobody has asked for in a month.
static CLEANUP: Job =
    Job::new("cleanup", "/internal/cleanup", Schedule::Cron("0 4 * * *")).title("Nightly cleanup");

/// Requests handled.
static REQUESTS: Counter = Counter::new("requests_total").unit("requests");

static LATENCY: GaugeGroup<Request, f64> = GaugeGroup::new("request_latency");

static DURATION: Histogram = Histogram::new("request_duration")
    .unit("seconds")
    .buckets(&[0.1, 1.0, 10.0]);

static SESSIONS: redis::Database = redis::Database::new("sessions");

static LEDGER: redis::Database = redis::Database::new("ledger").persistent();

// Shared, so this service-less fixture stays about extraction breadth; the
// service-scoped default is covered in `extracts_secrets`.
static API_KEY: Secret = Secret::new("ApiKey").shared();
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

#[test]
fn extracts_all_resources() {
    let root = app_root("migrations");
    let app_rs = root.path().join("app.rs").to_string_lossy().into_owned();
    let service = root.path().join("encore.service.json");
    let (metadata, diagnostics) = parse_app(vec![
        // A cron job's path is requested of the service that declares it.
        FileInput::encore_service(
            service.to_string_lossy().into_owned(),
            r#"{ "name": "orders", "lang": "rust" }"#,
        ),
        FileInput::rust(app_rs, ALL_RESOURCES),
    ]);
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
    let src = r#"use encore::pubsub::Topic;

fn init() {
    let _ = Topic::<i32>::new("orders");
}
"#;
    let (_metadata, diagnostics) = parse_app(vec![FileInput::rust("orders.rs", src)]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(
        diagnostics[0].code,
        encore_parser::ir::ErrorCode::InvalidResourceBinding
    );
}

#[test]
fn converts_rust_resources_to_proto() {
    let root = app_root("migrations");
    let app_rs = root.path().join("app.rs").to_string_lossy().into_owned();
    let service = root.path().join("encore.service.json");
    let (metadata, diagnostics) = parse_app(vec![
        // A cron job's path is requested of the service that declares it.
        FileInput::encore_service(
            service.to_string_lossy().into_owned(),
            r#"{ "name": "orders", "lang": "rust" }"#,
        ),
        FileInput::rust(app_rs, ALL_RESOURCES),
    ]);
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
    // A metric's kind, and its description and unit where it has them.
    use encore_lib::metapb::metric::{Kind, Scope};
    // A service's own metrics are named and keyed by their exported name.
    let requests = &r.metrics["orders.requests_total"];
    assert_eq!(requests.name, "orders.requests_total");
    assert!(matches!(requests.kind, Some(Kind::Counter(_))));
    assert!(matches!(&requests.scope, Some(Scope::Service(s)) if s.service == "orders"));
    assert_eq!(
        requests.description.as_deref().map(str::trim),
        Some("Requests handled.")
    );
    assert_eq!(requests.unit.as_deref(), Some("requests"));
    let latency = &r.metrics["orders.request_latency"];
    assert!(matches!(latency.kind, Some(Kind::Gauge(_))));
    assert_eq!(latency.description, None);
    let labels: Vec<&str> = latency.labels.iter().map(|l| l.key.as_str()).collect();
    assert_eq!(labels, ["method"]);
    let duration = &r.metrics["orders.request_duration"];
    assert!(matches!(&duration.kind, Some(Kind::Histogram(h)) if h.buckets == [0.1, 1.0, 10.0]));
    assert_eq!(duration.unit.as_deref(), Some("seconds"));

    // A cron job requests its path of the service that declares it.
    let cleanup = r.cron_jobs["cleanup"].def.as_ref().unwrap();
    assert_eq!(cleanup.schedule, "schedule:0 4 * * *");
    assert_eq!(cleanup.target_service, "orders");
    assert_eq!(cleanup.target_path, "/internal/cleanup");
    assert_eq!(cleanup.title.as_deref(), Some("Nightly cleanup"));
    assert_eq!(
        cleanup.doc.as_deref().map(str::trim),
        Some("Removes what nobody has asked for in a month.")
    );
}

#[test]
fn extracts_secrets() {
    let src = r#"use encore::secrets::{self, Secret};

static API_KEY: Secret = Secret::new("ApiKey");
static DB_URL: Secret<String> = Secret::new("DatabaseUrl");
static SIGNING: Secret = Secret::new("SigningKey").shared();
static LICENSE: secrets::Secret = secrets::Secret::new("License").global();
"#;
    let (metadata, diagnostics) = parse_app(vec![
        FileInput::encore_service(
            "users/encore.service.json",
            r#"{ "name": "users", "lang": "rust" }"#,
        ),
        FileInput::rust("users/secrets.rs", src),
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
            ("License", SecretScope::Global, None),
            ("SigningKey", SecretScope::Shared, None),
        ]
    );
}

#[test]
fn rejects_a_service_scoped_secret_outside_a_service() {
    let src = r#"use encore::secrets::Secret;

static API_KEY: Secret = Secret::new("ApiKey");
"#;
    let (_, diagnostics) = parse_app(vec![FileInput::rust("app/secrets.rs", src)]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(
        diagnostics[0].code,
        encore_parser::ir::ErrorCode::SecretOutsideService
    );
    assert!(
        diagnostics[0]
            .message
            .contains("secrets::Secret::new(…).shared()"),
        "the hint should name Rust's shared form: {diagnostics:#?}"
    );
}

/// A secret's scope is written out in its declaration, once, as its name is.
#[test]
fn a_secret_declaration_that_cannot_be_read_is_rejected() {
    let cases = [
        (
            r#"Secret::new("A").shared().global()"#,
            "the scope is set more than once",
        ),
        (
            r#"Secret::new("A").shared().shared()"#,
            "the scope is set more than once",
        ),
        (
            r#"Secret::new("A").shared(true)"#,
            "`shared` takes no arguments",
        ),
        (
            r#"Secret::new("A").scoped(SHARED)"#,
            "`scoped` is not an option of a secret: its declaration is `Secret::new(…)`, \
             optionally followed by `.shared()` or `.global()`, `.description(…)`, and \
             `.tag(\"key\", \"value\")` for each tag",
        ),
        (
            r#"Secret::new(NAME).shared()"#,
            "secret name must be a string literal",
        ),
    ];
    for (decl, message) in cases {
        let src = format!("use encore::secrets::Secret;\n\nstatic S: Secret = {decl};\n");
        let (metadata, diagnostics) = parse_app(vec![FileInput::rust("app/secrets.rs", &src)]);
        assert!(metadata.resources.is_empty(), "{decl}: {metadata:#?}");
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
fn resolves_constructors_through_module_and_glob_imports() {
    // A module import (`use encore::storage::postgres;` → `postgres::Database::new`)
    // and a glob import (`use encore::objects::*;` → `Bucket::new`) both resolve.
    let src = r#"use encore::storage::postgres;
use encore::objects::*;

static DB: postgres::Database = postgres::Database::new("db").migrations("./m");

static FILES: Bucket = Bucket::new("files").public();
"#;
    let root = app_root("m");
    let app_rs = root.path().join("app.rs").to_string_lossy().into_owned();
    let (metadata, diagnostics) = parse_app(vec![FileInput::rust(app_rs, src)]);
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

/// A database as declared: its name, migrations path and doc comment.
type DatabaseDecl = (String, Option<String>, Option<String>);

/// The databases a file declares, and its diagnostics.
fn databases(src: &str) -> (Vec<DatabaseDecl>, Vec<Diagnostic>) {
    let root = app_root("migrations");
    let app_rs = root.path().join("app.rs").to_string_lossy().into_owned();
    let (metadata, diagnostics) = parse_app(vec![FileInput::rust(app_rs, src)]);
    let databases = metadata
        .resources
        .iter()
        .filter_map(|r| match &r.resource {
            Resource::SqlDatabase(db) => {
                Some((db.name.clone(), db.migrations_path.clone(), r.doc.clone()))
            }
            _ => None,
        })
        .collect();
    (databases, diagnostics)
}

#[test]
fn a_database_takes_its_options_as_chained_methods() {
    // With or without options, by any path to the type.
    let (dbs, diagnostics) = databases(
        r#"use encore::storage::postgres::Database;

static PLAIN: Database = Database::new("plain");
/// The orders database.
static DB: Database = Database::new("orders").migrations("./migrations");
static FULL: encore::storage::postgres::Database =
    encore::storage::postgres::Database::new("full").migrations("migrations");
"#,
    );
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    assert_eq!(
        dbs,
        vec![
            ("plain".to_string(), None, None),
            (
                "orders".to_string(),
                Some("./migrations".to_string()),
                Some("The orders database.".to_string())
            ),
            ("full".to_string(), Some("migrations".to_string()), None),
        ]
    );
}

#[test]
fn a_database_declaration_that_cannot_be_read_is_rejected() {
    let cases = [
        // The options struct the SDK no longer has.
        (
            r#"static DB: Database = Database::new("db", DatabaseConfig { migrations: "./m" });"#,
            ErrorCode::InvalidConstructorArguments,
            "takes the database name alone",
        ),
        (
            r#"static DB: Database = Database::new("db").migrations(PATH);"#,
            ErrorCode::InvalidConstructorArguments,
            "must be a string literal",
        ),
        (
            r#"static DB: Database = Database::new("db").migrations("./a").migrations("./b");"#,
            ErrorCode::InvalidConstructorArguments,
            "set more than once",
        ),
        (
            r#"static DB: Database = Database::new("db").replicas(2);"#,
            ErrorCode::InvalidConstructorArguments,
            "`replicas` is not a database option",
        ),
        // A named database is configured where it is declared.
        (
            r#"static DB: Database = Database::named("db").migrations("./m");"#,
            ErrorCode::InvalidConstructorArguments,
            "`migrations` cannot be set on `Database::named`",
        ),
        // Wrapped in another call, the declaration is not the static's value.
        (
            r#"static DB: Wrapper = wrap(Database::new("db").migrations("./m"));"#,
            ErrorCode::InvalidResourceBinding,
            "package-level statics",
        ),
    ];
    for (decl, code, message) in cases {
        let src = format!("use encore::storage::postgres::Database;\n\n{decl}\n");
        let (dbs, diagnostics) = databases(&src);
        assert_eq!(dbs, Vec::new(), "{decl}");
        assert_eq!(diagnostics.len(), 1, "{decl}: {diagnostics:#?}");
        assert_eq!(diagnostics[0].code, code, "{decl}");
        assert!(
            diagnostics[0].message.contains(message),
            "{decl}: {diagnostics:#?}"
        );
    }
}

/// The buckets a file declares, as (name, versioned, public), and its
/// diagnostics.
fn buckets(src: &str) -> (Vec<(String, bool, bool)>, Vec<Diagnostic>) {
    let (metadata, diagnostics) = parse_app(vec![FileInput::rust("app.rs", src)]);
    let buckets = metadata
        .resources
        .iter()
        .filter_map(|r| match &r.resource {
            Resource::Bucket(b) => Some((b.name.clone(), b.versioned, b.public)),
            _ => None,
        })
        .collect();
    (buckets, diagnostics)
}

#[test]
fn a_bucket_takes_its_options_as_chained_methods() {
    let (found, diagnostics) = buckets(
        r#"use encore::objects::Bucket;

static PLAIN: Bucket = Bucket::new("plain");
static PUBLIC: Bucket = Bucket::new("public").public();
static BOTH: Bucket = Bucket::new("both").versioned().public();
"#,
    );
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    assert_eq!(
        found,
        vec![
            ("plain".to_string(), false, false),
            ("public".to_string(), false, true),
            ("both".to_string(), true, true),
        ]
    );
}

#[test]
fn a_bucket_declaration_that_cannot_be_read_is_rejected() {
    let cases = [
        // The options struct the SDK no longer has.
        (
            r#"static B: Bucket = Bucket::new("b", BucketConfig { versioned: true, public: false });"#,
            "takes the bucket name alone",
        ),
        (
            r#"static B: Bucket = Bucket::new("b").public(true);"#,
            "`public` takes no arguments",
        ),
        (
            r#"static B: Bucket = Bucket::new("b").versioned().versioned();"#,
            "set more than once",
        ),
        (
            r#"static B: Bucket = Bucket::new("b").encrypted();"#,
            "`encrypted` is not a bucket option",
        ),
        // A named bucket is configured where it is declared.
        (
            r#"static B: Bucket = Bucket::named("b").public();"#,
            "`public` cannot be set on `Bucket::named`",
        ),
    ];
    for (decl, message) in cases {
        let src = format!("use encore::objects::Bucket;\n\n{decl}\n");
        let (found, diagnostics) = buckets(&src);
        assert_eq!(found, Vec::new(), "{decl}");
        assert_eq!(diagnostics.len(), 1, "{decl}: {diagnostics:#?}");
        assert_eq!(
            diagnostics[0].code,
            ErrorCode::InvalidConstructorArguments,
            "{decl}"
        );
        assert!(
            diagnostics[0].message.contains(message),
            "{decl}: {diagnostics:#?}"
        );
    }
}

/// The subscriptions a file declares, by bind name, and its diagnostics.
fn subscriptions(
    src: &str,
) -> (
    Vec<(String, encore_parser::ir::Subscription)>,
    Vec<Diagnostic>,
) {
    let (metadata, diagnostics) = parse_app(vec![FileInput::rust("app.rs", src)]);
    let subscriptions = metadata
        .resources
        .iter()
        .filter_map(|r| match &r.resource {
            Resource::PubSubSubscription(s) => Some((r.bind_name.clone()?, s.clone())),
            _ => None,
        })
        .collect();
    (subscriptions, diagnostics)
}

#[test]
fn a_topic_and_subscription_take_their_options_as_chained_methods() {
    let src = r#"use std::time::Duration;
use encore::pubsub::{OrderedTopic, Raw, Subscription, Topic};

static EVENTS: Topic<Event> = Topic::new("events");
static BLOBS: Topic<Vec<u8>, Raw> = Topic::new("blobs").exactly_once();
static CHANGES: OrderedTopic<Event> = OrderedTopic::new("changes");

/// Applies changes.
#[encore::pubsub::register]
static APPLY: Subscription<Event> = Subscription::new(&CHANGES, "apply", apply)
    .ack_deadline(Duration::from_secs(90))
    .message_retention(std::time::Duration::from_secs(24 * 60 * 60))
    .min_backoff(Duration::from_millis(250))
    .max_backoff(Duration::from_secs(5 * 60))
    .max_attempts(3)
    .max_concurrency(8);

static DEFAULTS: Subscription<Event> = Subscription::new(&EVENTS, "defaults", apply);
"#;
    let (metadata, diagnostics) = parse_app(vec![FileInput::rust("app.rs", src)]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let topics: Vec<_> = metadata
        .resources
        .iter()
        .filter_map(|r| match &r.resource {
            Resource::PubSubTopic(t) => Some((t.name.as_str(), t.delivery_guarantee, t.ordered)),
            _ => None,
        })
        .collect();
    use encore_parser::ir::DeliveryGuarantee::{AtLeastOnce, ExactlyOnce};
    assert_eq!(
        topics,
        vec![
            ("events", AtLeastOnce, false),
            ("blobs", ExactlyOnce, false),
            ("changes", AtLeastOnce, true),
        ]
    );

    let (subs, _) = subscriptions(src);
    let apply = &subs.iter().find(|(bind, _)| bind == "APPLY").unwrap().1;
    assert_eq!(apply.name, "apply");
    // The topic, as its Bind resolves.
    assert_eq!(apply.topic.as_deref(), Some("changes"));
    assert_eq!(apply.ack_deadline_ms, 90_000);
    assert_eq!(apply.message_retention_ms, 24 * 60 * 60 * 1000);
    assert_eq!(apply.min_retry_backoff_ms, 250);
    assert_eq!(apply.max_retry_backoff_ms, 5 * 60 * 1000);
    assert_eq!(apply.max_attempts, 3);
    assert_eq!(apply.max_concurrency, Some(8));
    // The doc comment survives the attribute and the chain.
    let doc = metadata
        .resources
        .iter()
        .find(|r| r.bind_name.as_deref() == Some("APPLY"))
        .and_then(|r| r.doc.clone());
    assert_eq!(doc.as_deref(), Some("Applies changes."));

    let defaults = &subs.iter().find(|(bind, _)| bind == "DEFAULTS").unwrap().1;
    assert_eq!(defaults.ack_deadline_ms, 30_000);
    assert_eq!(defaults.max_attempts, 100);
    assert_eq!(defaults.max_concurrency, None);
}

#[test]
fn a_pubsub_declaration_that_cannot_be_read_is_rejected() {
    let cases = [
        (
            r#"static T: Topic<i32> = Topic::new("t", TopicConfig {});"#,
            "takes the topic name alone",
        ),
        (
            r#"static T: Topic<i32> = Topic::new("t").exactly_once().exactly_once();"#,
            "set more than once",
        ),
        (
            r#"static T: Topic<i32> = Topic::new("t").ordered();"#,
            "`ordered` is not a topic option",
        ),
        (
            r#"static T: Topic<i32> = Topic::named("t").exactly_once();"#,
            "`exactly_once` cannot be set on `Topic::named`",
        ),
        (
            r#"static S: Subscription<i32> = Subscription::new(&TOPIC, "s");"#,
            "takes a topic, a subscription name, and a handler",
        ),
        (
            r#"static S: Subscription<i32> = Subscription::new(&TOPIC, "s", h).ack_deadline("30s");"#,
            "`ack_deadline` takes a duration",
        ),
        (
            r#"static S: Subscription<i32> = Subscription::new(&TOPIC, "s", h).ack_deadline(Duration::from_secs(10_000_000_000));"#,
            "`ack_deadline` takes a duration",
        ),
        (
            r#"static S: Subscription<i32> = Subscription::new(&TOPIC, "s", h).ack_deadline(TIMEOUT);"#,
            "`ack_deadline` takes a duration",
        ),
        (
            r#"static S: Subscription<i32> = Subscription::new(&TOPIC, "s", h).max_attempts(0);"#,
            "must be between 1 and 100",
        ),
        (
            r#"static S: Subscription<i32> = Subscription::new(&TOPIC, "s", h).max_attempts(-1);"#,
            "must be between 1 and 100",
        ),
        (
            r#"static S: Subscription<i32> = Subscription::new(&TOPIC, "s", h).max_attempts(101);"#,
            "must be between 1 and 100",
        ),
        (
            r#"static S: Subscription<i32> = Subscription::new(&TOPIC, "s", h).max_attempts(ATTEMPTS);"#,
            "`max_attempts` takes a number",
        ),
        (
            r#"static S: Subscription<i32> = Subscription::new(&TOPIC, "s", h).max_retries(5);"#,
            "replaced by `max_attempts`",
        ),
        (
            r#"static S: Subscription<i32> = Subscription::new(&TOPIC, "s", h).retry_forever();"#,
            "`retry_forever` has been removed",
        ),
        (
            r#"static S: Subscription<i32> = Subscription::new(&TOPIC, "s", h).max_concurrency(-1);"#,
            "`max_concurrency` must be between 1 and",
        ),
        (
            r#"static S: Subscription<i32> = Subscription::new(&TOPIC, "s", h).max_attempts(1).max_attempts(2);"#,
            "set more than once",
        ),
        (
            r#"static S: Subscription<i32> = Subscription::new(&TOPIC, "s", h).priority(1);"#,
            "`priority` is not a subscription option",
        ),
    ];
    for (decl, message) in cases {
        let src = format!("use encore::pubsub::{{Subscription, Topic}};\n\n{decl}\n");
        let (_, diagnostics) = parse_app(vec![FileInput::rust("app.rs", src.as_str())]);
        let found: Vec<_> = diagnostics
            .iter()
            .filter(|d| d.code == ErrorCode::InvalidConstructorArguments)
            .collect();
        assert_eq!(found.len(), 1, "{decl}: {diagnostics:#?}");
        assert!(
            found[0].message.contains(message),
            "{decl}: {diagnostics:#?}"
        );
    }
}

/// Whether a query of the given name ran at all in `events`.
fn ran(db: &Database, events: &[salsa::Event], name: &str) -> bool {
    executed_queries(db, events).iter().any(|q| q == name)
}

/// The salsa firewall for Rust: a cosmetic edit (a blank line) re-runs `parse`
/// and the cheap `module_items` join to refresh positions, but `structure`
/// backdates (its structural fingerprint ignores offsets and comments), so the
/// resolver (`resolved_items`) and per-resource `resource`/`app_metadata` are
/// skipped.
#[test]
fn firewall_skips_resolver_on_whitespace() {
    let mut db = Database::with_event_log();
    let file = SourceFile::new(
        &db,
        "orders.rs".to_string(),
        TOPIC_APP.to_string(),
        FileRole::Rust,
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

/// A doc-comment edit updates the resource's doc (recovered positionally) without
/// re-running the resolver — the comment-ignoring structural fingerprint lets
/// `structure` backdate while `positions` picks up the new text.
#[test]
fn doc_edit_updates_doc_without_rerunning_resolver() {
    let mut db = Database::with_event_log();
    let file = SourceFile::new(
        &db,
        "orders.rs".to_string(),
        TOPIC_APP.to_string(),
        FileRole::Rust,
        0,
    );
    let ws = Workspace::new(&db, vec![file], None);

    let md = queries::app_metadata(&db, ws);
    assert_eq!(
        md.resources[0].doc.as_deref(),
        Some("Orders is the orders topic.")
    );
    let _ = db.take_events();

    file.set_text(&mut db)
        .to(TOPIC_APP.replace("Orders is the orders topic.", "The orders topic."));
    let md = queries::app_metadata(&db, ws);
    let events = db.take_events();

    assert_eq!(md.resources[0].doc.as_deref(), Some("The orders topic."));
    assert!(
        !ran(&db, &events, "resolved_items"),
        "the resolver must be skipped on a comment-only edit: {:?}",
        executed_queries(&db, &events)
    );
}

/// A Redis database as declared: `(name, persistent)`.
type DeclaredRedis = (String, bool);

/// The Redis databases `src` declares, and what the parser said about it.
fn redis_databases(src: &str) -> (Vec<DeclaredRedis>, Vec<String>) {
    let (metadata, diagnostics) = parse_app(vec![FileInput::rust("app.rs", src)]);
    let databases = metadata
        .resources
        .iter()
        .filter_map(|info| match &info.resource {
            Resource::RedisDatabase(db) => Some((db.name.clone(), db.persistent)),
            _ => None,
        })
        .collect();
    (
        databases,
        diagnostics.into_iter().map(|d| d.message).collect(),
    )
}

/// A database is a cache unless it says otherwise.
#[test]
fn a_redis_database_is_declared_with_its_options_chained() {
    let (databases, diagnostics) = redis_databases(
        r#"use encore::storage::redis::Database;

static SESSIONS: Database = Database::new("sessions");
static LEDGER: Database = Database::new("ledger").persistent();
"#,
    );
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    assert_eq!(
        databases,
        [
            ("sessions".to_string(), false),
            ("ledger".to_string(), true),
        ]
    );
}

#[test]
fn a_redis_databases_options_are_checked() {
    for (declaration, expected) in [
        (
            r#"Database::new("a").persistent().persistent()"#,
            "set more than once",
        ),
        // An app can't choose an eviction policy.
        (
            r#"Database::new("a").eviction_policy(EvictionPolicy::AllKeysLru)"#,
            "is not a Redis database option",
        ),
        (
            r#"Database::new("a").replicas(3)"#,
            "is not a Redis database option",
        ),
        (
            r#"Database::new("a", true)"#,
            "takes the database name alone",
        ),
    ] {
        let src = format!(
            "use encore::storage::redis::Database;\n\n\
             static DB: Database = {declaration};\n"
        );
        let (databases, diagnostics) = redis_databases(&src);
        assert!(databases.is_empty(), "{declaration}: {databases:?}");
        assert!(
            diagnostics.iter().any(|d| d.contains(expected)),
            "{declaration}: {diagnostics:#?}"
        );
    }
}

/// The cron jobs `src` declares in the `reports` service, as (name, path,
/// schedule, title, service), with the diagnostics.
#[allow(clippy::type_complexity)]
fn cron_jobs(
    src: &str,
) -> (
    Vec<(
        String,
        String,
        CronJobSchedule,
        Option<String>,
        Option<String>,
    )>,
    Vec<Diagnostic>,
) {
    let (metadata, diagnostics) = parse_app(vec![
        FileInput::encore_service(
            "reports/encore.service.json",
            r#"{ "name": "reports", "lang": "rust" }"#,
        ),
        FileInput::rust("reports/src/main.rs", src),
    ]);
    let jobs = metadata
        .resources
        .iter()
        .filter_map(|r| match &r.resource {
            Resource::CronJob(job) => Some((
                job.name.clone(),
                job.path.clone(),
                job.schedule.clone(),
                job.title.clone(),
                job.service_name.clone(),
            )),
            _ => None,
        })
        .collect();
    (jobs, diagnostics)
}

#[test]
fn a_cron_job_is_declared_with_its_path_and_schedule() {
    let (jobs, diagnostics) = cron_jobs(
        r#"use encore::cron::{self, Job, Schedule};

static DIGEST: Job =
    Job::new("weekly-digest", "/digest", Schedule::Cron("0 9 * * 1")).title("Weekly digest");

static REBUILD: cron::Job =
    cron::Job::new("rebuild-index", "/internal/rebuild", cron::Schedule::Every("1h30m"));
"#,
    );
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let s = |v: &str| Some(v.to_string());
    assert_eq!(
        jobs,
        [
            (
                "weekly-digest".to_string(),
                "/digest".to_string(),
                CronJobSchedule::Cron {
                    expr: "0 9 * * 1".to_string()
                },
                s("Weekly digest"),
                s("reports"),
            ),
            (
                "rebuild-index".to_string(),
                "/internal/rebuild".to_string(),
                CronJobSchedule::Every { minutes: 90 },
                None,
                s("reports"),
            ),
        ]
    );
}

#[test]
fn a_cron_job_declaration_that_cannot_be_read_is_rejected() {
    use encore_parser::ir::ErrorCode::*;
    let cases: &[(&str, encore_parser::ir::ErrorCode, &str)] = &[
        // The schedule is not optional.
        (
            r#"Job::new("a", "/a")"#,
            InvalidConstructorArguments,
            "takes the job's name, the path it requests and its schedule",
        ),
        (
            r#"Job::new("a", PATH, Schedule::Cron("0 4 * * *"))"#,
            InvalidConstructorArguments,
            "path must be a string literal",
        ),
        (
            r#"Job::new("a", "cleanup", Schedule::Cron("0 4 * * *"))"#,
            InvalidConstructorArguments,
            "must start with `/`",
        ),
        (
            r#"Job::new("a", "/a", "0 4 * * *")"#,
            InvalidCronSchedule,
            "must be `Schedule::Cron(\"…\")` or `Schedule::Every(\"…\")`",
        ),
        (
            r#"Job::new("a", "/a", NIGHTLY)"#,
            InvalidCronSchedule,
            "written out where the job is declared",
        ),
        (
            r#"Job::new("a", "/a", Schedule::Cron("@daily"))"#,
            InvalidCronSchedule,
            "must have exactly 5 fields",
        ),
        (
            r#"Job::new("a", "/a", Schedule::Cron(EXPR))"#,
            InvalidCronSchedule,
            "`Schedule::Cron` takes a string literal",
        ),
        (
            r#"Job::new("a", "/a", Schedule::Every("soon"))"#,
            InvalidCronSchedule,
            "takes a duration string",
        ),
        (
            r#"Job::new("a", "/a", Schedule::Every("5m30s"))"#,
            InvalidCronSchedule,
            "positive multiple of a minute",
        ),
        (
            r#"Job::new("a", "/a", Schedule::Every("25h"))"#,
            InvalidCronSchedule,
            "at most 24 hours",
        ),
        (
            r#"Job::new("a", "/a", Schedule::Every("1h")).title("A").title("B")"#,
            InvalidConstructorArguments,
            "`title` is set more than once",
        ),
        (
            r#"Job::new("a", "/a", Schedule::Every("1h")).schedule("0 5 * * *")"#,
            InvalidConstructorArguments,
            "`schedule` is not a cron job option",
        ),
    ];
    for (decl, code, message) in cases {
        let src = format!("use encore::cron::{{Job, Schedule}};\n\nstatic JOB: Job = {decl};\n");
        let (jobs, diagnostics) = cron_jobs(&src);
        assert!(jobs.is_empty(), "{decl}: {jobs:?}");
        assert_eq!(diagnostics.len(), 1, "{decl}: {diagnostics:#?}");
        assert_eq!(diagnostics[0].code, *code, "{decl}");
        assert!(
            diagnostics[0].message.contains(message),
            "{decl}: {}",
            diagnostics[0].message
        );
    }
}

/// The path is requested of the service that declares the job, so there has
/// to be one.
#[test]
fn rejects_a_cron_job_outside_a_service() {
    let src = r#"use encore::cron::{Job, Schedule};

static CLEANUP: Job = Job::new("cleanup", "/cleanup", Schedule::Cron("0 4 * * *"));
"#;
    let (_, diagnostics) = parse_app(vec![FileInput::rust("lib/jobs.rs", src)]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(
        diagnostics[0].code,
        encore_parser::ir::ErrorCode::InvalidResourceBinding
    );
    assert!(
        diagnostics[0]
            .message
            .contains("must be declared inside a service"),
        "{}",
        diagnostics[0].message
    );
}

/// The metrics `src` declares in the service `app`, with the diagnostics.
fn metrics(src: &str) -> (Vec<Metric>, Vec<Diagnostic>) {
    metrics_of(vec![
        FileInput::encore_service(
            "app/encore.service.json",
            r#"{"name": "app", "lang": "rust"}"#,
        ),
        FileInput::rust("app/metrics.rs", src),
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

/// The rule is the validation's, not a language's: a job that runs at an
/// interval is checked the same however it is declared.
#[test]
fn an_interval_must_divide_the_day_in_every_language() {
    let (metadata, diagnostics) = parse_app(vec![
        FileInput::encore_service(
            "reports/encore.service.json",
            r#"{ "name": "reports", "lang": "rust" }"#,
        ),
        // 7 hours leaves a remainder of the day. Of 6 and 8 hours, as near,
        // the longer is suggested; 50 minutes is nearer 48 than 60.
        FileInput::rust(
            "reports/src/main.rs",
            r#"use encore::cron::{Job, Schedule};

static RUST_JOB: Job = Job::new("rust-job", "/a", Schedule::Every("7h"));
static NEARER: Job = Job::new("nearer", "/b", Schedule::Every("50m"));
static FINE: Job = Job::new("fine", "/c", Schedule::Every("1h30m"));
"#,
        ),
        FileInput::go(
            "jobs/jobs.go",
            r#"package jobs

import "sdk.encore.dev/v2/cron"

var GoJob = cron.NewJob("go-job", cron.JobConfig{
	Path:  "/go",
	Every: 7 * cron.Hour,
})
"#,
        ),
        FileInput::typescript(
            "jobs/jobs.ts",
            r#"import { CronJob } from "@encore.dev/sdk/cron";

export const tsJob = new CronJob("ts-job", { path: "/ts", every: "7h" });
"#,
        ),
        FileInput::python(
            "jobs/jobs.py",
            r#"from encore import cron

PY_JOB = cron.Job("py-job", path="/py", every="7h")
"#,
        ),
    ]);
    // The jobs are extracted: what is wrong with them is their schedule.
    let jobs = metadata
        .resources
        .iter()
        .filter(|r| matches!(r.resource, Resource::CronJob(_)))
        .count();
    assert_eq!(jobs, 6);

    let mut found: Vec<&str> = diagnostics
        .iter()
        .filter(|d| d.code == ErrorCode::InvalidCronSchedule)
        .map(|d| d.message.as_str())
        .collect();
    found.sort();
    let uneven = |job: &str| {
        format!("cron job \"{job}\" runs every 7h, which does not evenly divide 24 hours; try 8h")
    };
    assert_eq!(
        found,
        [
            uneven("go-job"),
            "cron job \"nearer\" runs every 50m, which does not evenly divide 24 hours; try 48m"
                .to_string(),
            uneven("py-job"),
            uneven("rust-job"),
            uneven("ts-job"),
        ]
    );
}

#[test]
fn a_cron_job_requests_its_path_of_its_service_in_every_language() {
    let service = |lang: &str| {
        FileInput::encore_service(
            format!("{lang}/encore.service.json"),
            format!(r#"{{ "name": "{lang}-svc", "lang": "{lang}" }}"#),
        )
    };
    let (metadata, diagnostics) = parse_app(vec![
        service("go"),
        FileInput::go(
            "go/jobs.go",
            r#"package jobs

import "sdk.encore.dev/v2/cron"

var GoJob = cron.NewJob("go-job", cron.JobConfig{Path: "/go", Every: cron.Hour})
"#,
        ),
        service("typescript"),
        FileInput::typescript(
            "typescript/jobs.ts",
            r#"import { CronJob } from "@encore.dev/sdk/cron";

export const tsJob = new CronJob("ts-job", { path: "/ts", every: "1h" });
"#,
        ),
        service("python"),
        FileInput::python(
            "python/jobs.py",
            r#"from encore import cron

PY_JOB = cron.Job("py-job", path="/py", every="1h")
"#,
        ),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let mut jobs: Vec<(&str, &str, Option<&str>)> = metadata
        .resources
        .iter()
        .filter_map(|r| match &r.resource {
            Resource::CronJob(job) => Some((
                job.name.as_str(),
                job.path.as_str(),
                job.service_name.as_deref(),
            )),
            _ => None,
        })
        .collect();
    jobs.sort();
    assert_eq!(
        jobs,
        [
            ("go-job", "/go", Some("go-svc")),
            ("py-job", "/py", Some("python-svc")),
            ("ts-job", "/ts", Some("typescript-svc")),
        ]
    );
}

#[test]
fn a_cron_jobs_path_is_checked_in_every_language() {
    let (_, diagnostics) = parse_app(vec![
        FileInput::go(
            "jobs/jobs.go",
            r#"package jobs

import "sdk.encore.dev/v2/cron"

var Missing = cron.NewJob("go-missing", cron.JobConfig{Every: cron.Hour})
var Relative = cron.NewJob("go-relative", cron.JobConfig{Path: "go", Every: cron.Hour})
"#,
        ),
        FileInput::typescript(
            "jobs/jobs.ts",
            r#"import { CronJob } from "@encore.dev/sdk/cron";

export const missing = new CronJob("ts-missing", { every: "1h" });
export const relative = new CronJob("ts-relative", { path: "ts", every: "1h" });
"#,
        ),
        FileInput::python(
            "jobs/jobs.py",
            r#"from encore import cron

MISSING = cron.Job("py-missing", every="1h")
RELATIVE = cron.Job("py-relative", path="py", every="1h")
"#,
        ),
    ]);
    let mut found: Vec<&str> = diagnostics.iter().map(|d| d.message.as_str()).collect();
    found.sort();
    assert_eq!(
        found,
        [
            "a cron job must set `Path`, the path it requests of its service, \
             as in `Path: \"/internal/cleanup\"`",
            "a cron job must set `path`, the path it requests of its service, \
             as in `path=\"/internal/cleanup\"`",
            "a cron job's path must start with `/`: \"/go\"",
            "a cron job's path must start with `/`: \"/py\"",
            "a cron job's path must start with `/`: \"/ts\"",
            "field path is required but is missing",
        ]
    );
}

#[test]
fn a_metrics_scope_is_chained_on() {
    let src = r#"use encore::metrics::{Counter, GaugeGroup, HistogramGroup, Labels};

#[derive(Labels)]
struct Region {
    region: &'static str,
}

static LOGINS: Counter = Counter::new("logins");
static SIGNUPS: Counter<f64> = Counter::new("signups").shared().unit("{user}");
static OPEN: GaugeGroup<Region> = GaugeGroup::new("connections_open").shared();
// In any order among the other options.
static LATENCY: HistogramGroup<Region> =
    HistogramGroup::new("request_latency").buckets(&[0.1, 1.0]).global();
"#;
    let (found, diagnostics) = metrics_of(vec![
        FileInput::encore_service(
            "users/encore.service.json",
            r#"{ "name": "users", "lang": "rust" }"#,
        ),
        FileInput::rust("users/metrics.rs", src),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let mut found: Vec<(&str, MetricKind, MetricScope, Option<&str>)> = found
        .iter()
        .map(|m| {
            (
                m.name.as_str(),
                m.kind.clone(),
                m.scope,
                m.service_name.as_deref(),
            )
        })
        .collect();
    found.sort_by_key(|m| m.0);
    assert_eq!(
        found,
        [
            (
                "connections_open",
                MetricKind::Gauge,
                MetricScope::Shared,
                None
            ),
            (
                "logins",
                MetricKind::Counter,
                MetricScope::Service,
                Some("users")
            ),
            (
                "request_latency",
                MetricKind::Histogram {
                    buckets: vec![0.1, 1.0]
                },
                MetricScope::Global,
                None
            ),
            ("signups", MetricKind::Counter, MetricScope::Shared, None),
        ]
    );
}

#[test]
fn every_kind_comes_in_every_scope_and_as_a_group() {
    let kinds = [
        ("Counter", MetricKind::Counter),
        ("UpDownCounter", MetricKind::UpDownCounter),
        ("Gauge", MetricKind::Gauge),
        ("Histogram", MetricKind::Histogram { buckets: vec![] }),
    ];
    let scopes = [
        ("", MetricScope::Service),
        ("shared", MetricScope::Shared),
        ("global", MetricScope::Global),
    ];
    let mut src = String::from(
        "use encore::metrics::*;\n\n#[derive(Labels)]\nstruct Outcome {\n    status: u16,\n}\n\n",
    );
    let mut expected = Vec::new();
    for (kind_name, kind) in kinds {
        for (scope_name, scope) in scopes {
            let ty = kind_name;
            let name = format!("{scope_name}{}", kind_name.to_lowercase());
            let scoped = match scope_name {
                "" => String::new(),
                _ => format!(".{scope_name}()"),
            };
            src += &format!("static A_{name}: {ty} = {ty}::new(\"{name}\"){scoped};\n");
            src += &format!(
                "static B_{name}: {ty}Group<Outcome> = \
                 {ty}Group::new(\"{name}_by_outcome\"){scoped};\n"
            );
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
fn a_metric_takes_its_options_as_chained_methods() {
    let (found, diagnostics) = metrics(
        r#"use encore::metrics::{self, Counter, Histogram, HistogramGroup, Labels, UpDownCounter};

#[derive(Labels)]
struct Outcome {
    status: u16,
}

static ORDERS: Counter = Counter::new("orders_placed");
static SPENT: Counter<f64> = Counter::new("amount_spent")
    .unit("USD")
    .description("Money spent.");
static QUEUED: metrics::UpDownCounter = metrics::UpDownCounter::new("jobs_queued").unit("{job}");
static LATENCY: Histogram = Histogram::new("order_latency")
    .unit("s")
    .buckets(&[0.005, 0.5, 5]);
static OFFSETS: HistogramGroup<Outcome> =
    HistogramGroup::new("clock_offset").buckets(&[-1.0, 0.0, 1.0]);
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
                histogram_buckets(m),
            )
        })
        .collect();
    assert_eq!(
        found,
        [
            ("orders_placed", None, None, vec![]),
            ("amount_spent", Some("USD"), Some("Money spent."), vec![]),
            ("jobs_queued", Some("{job}"), None, vec![]),
            ("order_latency", Some("s"), None, vec![0.005, 0.5, 5.0]),
            ("clock_offset", None, None, vec![-1.0, 0.0, 1.0]),
        ]
    );
}

/// The doc comment is a metric's description; a `description` option is, in
/// its absence.
#[test]
fn a_metrics_description_is_its_doc_comment() {
    let parsed = encore_parser::parse_app_with_usage(vec![
        FileInput::encore_service(
            "app/encore.service.json",
            r#"{"name": "app", "lang": "rust"}"#,
        ),
        FileInput::rust(
            "app/metrics.rs",
            r#"use encore::metrics::Counter;

/// Orders placed.
static ORDERS: Counter = Counter::new("orders").description("Ignored.");
static REFUNDS: Counter = Counter::new("refunds").description("Refunds made.");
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

/// A group's labels are the fields of its `#[derive(Labels)]` type, keyed as
/// the derive keys them, each described by its doc comment.
#[test]
fn a_groups_labels_are_its_label_types_fields() {
    let (found, diagnostics) = metrics(
        r#"use encore::metrics::{self, CounterGroup, GaugeGroup};

#[derive(Debug, metrics::Labels)]
struct Outcome<'a> {
    /// The request's method.
    method: &'static str,
    status: u16,
    r#type: &'a str,
}

static REQUESTS: CounterGroup<Outcome<'static>> = CounterGroup::new("requests");
static OPEN: GaugeGroup<self::Outcome<'static>, f64> = GaugeGroup::new("open");
"#,
    );
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let [requests, open] = &found[..] else {
        panic!("two metrics: {found:#?}");
    };
    assert_eq!(keys(requests), ["method", "status", "type"]);
    assert_eq!(
        requests.labels[0].description.as_deref(),
        Some("The request's method.")
    );
    assert_eq!(requests.labels[1].description, None);
    assert_eq!(keys(open), keys(requests));
}

/// A label type is found wherever its crate declares it: by `use`, by a path
/// through the module tree, by glob, re-exported, or in a dependency.
#[test]
fn a_label_type_resolves_across_the_crate() {
    let package = |name: &str, deps: &str| {
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n\n[dependencies]\n{deps}")
    };
    let (found, diagnostics) = metrics_of(vec![
        FileInput::new(
            native_path("shared/Cargo.toml"),
            package("shared", ""),
            FileRole::CargoToml,
        ),
        FileInput::rust(
            native_path("shared/src/lib.rs"),
            "#[derive(encore::metrics::Labels)]\npub struct Region {\n    pub region: String,\n}\n",
        ),
        FileInput::encore_service(
            native_path("app/encore.service.json"),
            r#"{"name": "app", "lang": "rust"}"#,
        ),
        FileInput::new(
            native_path("app/Cargo.toml"),
            package("app", "shared = { path = \"../shared\" }\n"),
            FileRole::CargoToml,
        ),
        FileInput::rust(
            native_path("app/src/main.rs"),
            "mod labels;\nmod metrics;\n\npub use labels::Outcome as Result;\n",
        ),
        FileInput::rust(
            native_path("app/src/labels.rs"),
            "use encore::metrics::Labels;\n\n\
             #[derive(Labels)]\npub struct Outcome {\n    pub status: u16,\n}\n\n\
             #[derive(Labels)]\npub struct Plan {\n    pub paid: bool,\n}\n",
        ),
        FileInput::rust(
            native_path("app/src/metrics.rs"),
            r#"use encore::metrics::{CounterGroup, GaugeGroup, HistogramGroup, UpDownCounterGroup};

use crate::labels::Outcome;
use super::labels::*;

static REQUESTS: CounterGroup<Outcome> = CounterGroup::new("requests");
static SIGNUPS: GaugeGroup<Plan> = GaugeGroup::new("signups");
static LATENCY: HistogramGroup<crate::Result> = HistogramGroup::new("latency");
static OPEN: UpDownCounterGroup<shared::Region> = UpDownCounterGroup::new("open");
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
            ("open", vec!["region"]),
        ]
    );
}

/// A label type may be declared in an inline module, and a group's static
/// typed by an alias of its type.
#[test]
fn a_label_type_resolves_through_inline_modules_and_aliases() {
    let package = |name: &str| {
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n\n[dependencies]\n")
    };
    let (found, diagnostics) = metrics_of(vec![
        FileInput::encore_service(
            native_path("app/encore.service.json"),
            r#"{"name": "app", "lang": "rust"}"#,
        ),
        FileInput::new(
            native_path("app/Cargo.toml"),
            package("app"),
            FileRole::CargoToml,
        ),
        FileInput::rust(
            native_path("app/src/main.rs"),
            "mod labels;\nmod metrics;\n",
        ),
        FileInput::rust(
            native_path("app/src/labels.rs"),
            "pub mod inner {\n    #[derive(encore::metrics::Labels)]\n    \
             pub struct Region {\n        pub region: String,\n    }\n}\n",
        ),
        FileInput::rust(
            native_path("app/src/metrics.rs"),
            r#"use encore::metrics::{CounterGroup, GaugeGroup, Labels};

mod labels {
    use encore::metrics::Labels;

    #[derive(Labels)]
    pub struct Outcome {
        pub status: u16,
    }
}

type Requests = CounterGroup<labels::Outcome>;

static REQUESTS: Requests = CounterGroup::new("requests");
static REGIONS: GaugeGroup<crate::labels::inner::Region> = GaugeGroup::new("regions");
static LOCAL: GaugeGroup<self::labels::Outcome> = GaugeGroup::new("local");
"#,
        ),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let found: Vec<_> = found.iter().map(|m| (m.name.as_str(), keys(m))).collect();
    assert_eq!(
        found,
        [
            ("requests", vec!["status"]),
            ("regions", vec!["region"]),
            ("local", vec!["status"]),
        ]
    );
}

/// A metric constructed through an alias of its type is not read: Encore
/// says to name the type.
#[test]
fn a_metric_constructed_through_an_alias_is_rejected() {
    let (found, diagnostics) = metrics(
        r#"use encore::metrics::{Counter, CounterGroup, Labels};

#[derive(Labels)]
struct Outcome {
    status: u16,
}

type Requests = CounterGroup<Outcome>;
type Plain = Counter;

static REQUESTS: Requests = Requests::new("requests");
static PLAIN: Plain = Plain::new("plain").unit("s");
"#,
    );
    assert!(found.is_empty(), "{found:#?}");
    let messages: Vec<(ErrorCode, &str)> = diagnostics
        .iter()
        .map(|d| (d.code, d.message.as_str()))
        .collect();
    assert_eq!(
        messages,
        [
            (
                ErrorCode::InvalidConstructorArguments,
                "`Requests::new` constructs a metric through a type alias; use `CounterGroup::new` directly"
            ),
            (
                ErrorCode::InvalidConstructorArguments,
                "`Plain::new` constructs a metric through a type alias; use `Counter::new` directly"
            ),
        ]
    );
}

/// A hand-written `impl Labels` has labels its code alone knows: Encore
/// says to derive it.
#[test]
fn a_label_type_implemented_by_hand_is_rejected() {
    let (_, diagnostics) = metrics(
        r#"use encore::metrics::{CounterGroup, KeyValue, Labels};

struct Outcome {
    status: u16,
}

impl Labels for Outcome {
    fn attributes(&self) -> Vec<KeyValue> {
        vec![KeyValue::new("status", self.status as i64)]
    }
}

static REQUESTS: CounterGroup<Outcome> = CounterGroup::new("requests");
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
            "label type `Outcome` for metric \"requests\" implements `Labels` manually in \
             app/metrics.rs; use `#[derive(Labels)]` so Encore can inspect its fields"
        )]
    );
}

/// A label type that names no `#[derive(Labels)]` struct in scope is rejected,
/// pointing at one of its name declared elsewhere.
#[test]
fn a_label_type_that_names_no_labels_struct_is_rejected() {
    let (found, diagnostics) = metrics_of(vec![
        FileInput::encore_service(
            "app/encore.service.json",
            r#"{"name": "app", "lang": "rust"}"#,
        ),
        FileInput::rust(
            "app/metrics.rs",
            r#"use encore::metrics::{CounterGroup, Gauge, GaugeGroup};

struct Plain {
    status: u16,
}

static REQUESTS: CounterGroup<Outcome> = CounterGroup::new("requests");
static PLAIN: GaugeGroup<Plain> = GaugeGroup::new("plain");
static UNNAMED: GaugeGroup<(u16, bool)> = GaugeGroup::new("unnamed");
static OPEN: Gauge = Gauge::new("open");
"#,
        ),
        FileInput::rust(
            "app/labels.rs",
            "#[derive(encore::metrics::Labels)]\nstruct Outcome {\n    status: u16,\n}\n",
        ),
    ]);
    let names: Vec<&str> = found.iter().map(|m| m.name.as_str()).collect();
    assert_eq!(names, ["requests", "plain", "open"]);
    let mut messages: Vec<(ErrorCode, &str)> = diagnostics
        .iter()
        .map(|d| (d.code, d.message.as_str()))
        .collect();
    messages.sort_by_key(|m| m.1);
    assert_eq!(messages.len(), 3, "{messages:#?}");
    assert!(
        messages
            .iter()
            .all(|(code, _)| *code == ErrorCode::InvalidConstructorArguments)
    );
    assert!(
        messages[0]
            .1
            .contains("a GaugeGroup's label type must be named in its static's type"),
        "{messages:#?}"
    );
    assert!(
        messages[1].1.contains(
            "label type `Outcome` for metric \"requests\" is not a `#[derive(Labels)]` struct"
        ) && messages[1].1.contains("is declared in app/labels.rs"),
        "{messages:#?}"
    );
    assert!(
        messages[2]
            .1
            .contains("declare `Plain` as a struct with `#[derive(Labels)]`"),
        "{messages:#?}"
    );
}

/// Editing a label type in another file, its doc comments too, changes the
/// labels of the groups naming it.
#[test]
fn editing_a_label_type_updates_its_groups_labels() {
    let mut db = Database::new();
    let labels = |field: &str| {
        format!("#[derive(encore::metrics::Labels)]\npub struct Outcome {{\n    {field}\n}}\n")
    };
    let files = vec![
        SourceFile::new(
            &db,
            native_path("app/Cargo.toml"),
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n".to_string(),
            FileRole::CargoToml,
            0,
        ),
        SourceFile::new(
            &db,
            native_path("app/src/main.rs"),
            "mod labels;\n\nuse encore::metrics::CounterGroup;\n\n\
             static REQUESTS: CounterGroup<labels::Outcome> = CounterGroup::new(\"requests\");\n"
                .to_string(),
            FileRole::Rust,
            1,
        ),
        SourceFile::new(
            &db,
            native_path("app/src/labels.rs"),
            labels("pub status: u16,"),
            FileRole::Rust,
            2,
        ),
    ];
    let label_file = files[2];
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
        "/// The response's status.\n    pub status: u16,\n    pub cached: bool,",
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
fn a_histograms_buckets_are_strictly_increasing() {
    let (found, diagnostics) = metrics(
        r#"use encore::metrics::Histogram;

static A: Histogram = Histogram::new("a").buckets(&[1.0, 1.0]);
static C: Histogram = Histogram::new("c").buckets(&[]);
"#,
    );
    assert_eq!(found.len(), 2);
    let messages: Vec<(ErrorCode, &str)> = diagnostics
        .iter()
        .map(|d| (d.code, d.message.as_str()))
        .collect();
    assert_eq!(messages.len(), 1, "{messages:#?}");
    assert_eq!(messages[0].0, ErrorCode::InvalidFieldValue);
    assert!(
        messages[0]
            .1
            .starts_with("invalid buckets for metric \"a\"")
    );
}

#[test]
fn a_metric_declaration_that_cannot_be_read_is_rejected() {
    let cases = [
        // The options struct the SDK no longer has.
        (
            r#"Counter::new("a", CounterConfig {})"#,
            "Counter::new takes the metric name alone",
        ),
        (
            r#"Counter::new(NAME)"#,
            "metric name must be a string literal",
        ),
        (
            r#"Counter::new("a").unit(UNIT)"#,
            "the unit must be a string literal",
        ),
        (
            r#"Counter::new("a").description(format!("x"))"#,
            "the description must be a string literal",
        ),
        (
            r#"Counter::new("a").unit("x").unit("y")"#,
            "`unit` is set more than once",
        ),
        (
            r#"Counter::new("a").max_buckets(10)"#,
            "`max_buckets` is not an option of a Counter",
        ),
        (
            r#"Counter::new("a").shared().unit("x").global()"#,
            "the scope is set more than once",
        ),
        (
            r#"Counter::new("a").global(GLOBAL)"#,
            "`global` takes no arguments",
        ),
        (
            r#"Counter::new("a").buckets(&[1.0])"#,
            "`buckets` is not an option of a Counter",
        ),
        (
            r#"Histogram::new("a").bucket_factor(1.1)"#,
            "`bucket_factor` is not an option of a Histogram",
        ),
        (
            r#"Histogram::new("a").buckets(&BOUNDS)"#,
            "buckets must be literal numbers",
        ),
        (
            r#"Histogram::new("a").buckets(&[1.0, LIMIT])"#,
            "buckets must be literal numbers",
        ),
        (
            r#"Histogram::new("a").buckets()"#,
            "`buckets` takes the buckets' upper bounds",
        ),
    ];
    for (decl, message) in cases {
        let src =
            format!("use encore::metrics::{{Counter, Histogram}};\n\nstatic M: Metric = {decl};\n");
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

/// A metric's name is its OTel instrument's: a letter, then letters, digits,
/// `_`, `.`, `-` and `/`, up to 255 characters.
#[test]
fn a_metric_name_is_an_instrument_name() {
    let long = "a".repeat(256);
    let cases = [
        ("requests", true),
        ("HTTP.server/request-duration_ms", true),
        ("e_requests", true),
        ("1st_requests", false),
        ("_requests", false),
        ("requests total", false),
        ("requêtes", false),
        ("", false),
        (long.as_str(), false),
    ];
    for (name, valid) in cases {
        let src = format!(
            "use encore::metrics::Counter;\n\nstatic M: Counter = Counter::new({name:?});\n"
        );
        let (found, diagnostics) = metrics(&src);
        assert_eq!(found.len(), 1, "{name}");
        let codes: Vec<ErrorCode> = diagnostics.iter().map(|d| d.code).collect();
        let expected: &[ErrorCode] = if valid {
            &[]
        } else {
            &[ErrorCode::InvalidResourceName]
        };
        assert_eq!(codes, expected, "{name}: {diagnostics:#?}");
    }
}

#[test]
fn a_service_metric_name_is_unique_within_its_service() {
    let service = |name: &str| format!(r#"{{ "name": "{name}", "lang": "rust" }}"#);
    let (_, diagnostics) = parse_app(vec![
        FileInput::encore_service("users/encore.service.json", service("users")),
        FileInput::rust(
            "users/a.rs",
            "use encore::metrics::Counter;\n\nstatic A: Counter = Counter::new(\"logins\");\n",
        ),
        FileInput::rust(
            "users/b.rs",
            "use encore::metrics::Gauge;\n\nstatic B: Gauge = Gauge::new(\"logins\");\n",
        ),
        // Another service's metric of the same name is its own.
        FileInput::encore_service("billing/encore.service.json", service("billing")),
        FileInput::rust(
            "billing/a.rs",
            "use encore::metrics::Counter;\n\nstatic A: Counter = Counter::new(\"logins\");\n",
        ),
    ]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].code, ErrorCode::DuplicateResource);
    assert!(
        diagnostics[0]
            .message
            .contains("\"logins\" is already defined in service \"users\""),
        "{}",
        diagnostics[0].message
    );
}

/// A shared or global metric is declared once in the app, as a shared secret
/// is: other code imports the declaration.
#[test]
fn a_shared_or_global_metric_is_declared_once() {
    let (_, diagnostics) = parse_app(vec![
        FileInput::rust(
            "a/metrics.rs",
            "use encore::metrics::Counter;\n\n\
             static A: Counter = Counter::new(\"signups\").shared();\n",
        ),
        FileInput::rust(
            "b/metrics.rs",
            "use encore::metrics::Gauge;\n\n\
             static B: Gauge = Gauge::new(\"signups\").global();\n",
        ),
    ]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].code, ErrorCode::DuplicateResource);
    assert_eq!(
        diagnostics[0].message,
        "metric \"signups\" is already defined as a shared or global metric"
    );
    let notes: Vec<&str> = diagnostics[0]
        .related
        .iter()
        .map(|r| r.message.as_str())
        .collect();
    assert_eq!(notes, ["previously defined here"]);
}

/// A service's metric is exported as `<service>.<name>`: a shared or global
/// metric of that name would be the same metric.
#[test]
fn a_shared_or_global_metric_cannot_take_a_service_metrics_exported_name() {
    let (_, diagnostics) = parse_app(vec![
        FileInput::encore_service(
            "users/encore.service.json",
            r#"{ "name": "users", "lang": "rust" }"#,
        ),
        FileInput::rust(
            "users/metrics.rs",
            "use encore::metrics::Counter;\n\n\
             static LOGINS: Counter = Counter::new(\"logins\");\n\
             static SIGNUPS: Counter = Counter::new(\"signups\");\n",
        ),
        FileInput::rust(
            "lib/metrics.rs",
            "use encore::metrics::{Counter, Gauge};\n\n\
             static A: Counter = Counter::new(\"users.logins\").shared();\n\
             static B: Gauge = Gauge::new(\"users.signups\").global();\n\
             // No service has a metric of this exported name.\n\
             static C: Counter = Counter::new(\"billing.logins\").shared();\n",
        ),
    ]);
    let mut found: Vec<_> = diagnostics
        .iter()
        .map(|d| {
            (
                d.code,
                d.message.as_str(),
                d.related
                    .iter()
                    .map(|r| r.message.as_str())
                    .collect::<Vec<_>>(),
            )
        })
        .collect();
    found.sort_by_key(|(_, message, _)| *message);
    assert_eq!(
        found,
        [
            (
                ErrorCode::DuplicateResource,
                "global metric \"users.signups\" conflicts with the exported name of metric \
                 \"signups\" in service \"users\" (service metrics are exported as \"<service>.<name>\")",
                vec!["service \"users\"'s metric \"signups\" is declared here"],
            ),
            (
                ErrorCode::DuplicateResource,
                "shared metric \"users.logins\" conflicts with the exported name of metric \
                 \"logins\" in service \"users\" (service metrics are exported as \"<service>.<name>\")",
                vec!["service \"users\"'s metric \"logins\" is declared here"],
            ),
        ]
    );
}

/// A histogram's buckets; empty for every other kind.
fn histogram_buckets(metric: &Metric) -> Vec<f64> {
    match &metric.kind {
        MetricKind::Histogram { buckets } => buckets.clone(),
        _ => Vec::new(),
    }
}

/// The bucket a Rust file declaring one bucket gets, its diagnostics and the
/// file's source.
fn bucket_of(decl: &str) -> (Option<encore_parser::ir::Bucket>, Vec<Diagnostic>, String) {
    let src = format!(
        "use encore::objects::{{self, Bucket, LifecycleRule, Retention, StorageClass}};\n\n\
         const DAYS: i64 = 1;\n\n{decl}\n"
    );
    let (metadata, diagnostics) = parse_app(vec![FileInput::rust("app.rs", &src)]);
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
        r#"static UPLOADS: Bucket = Bucket::new("uploads")
    .versioned()
    .storage_class(StorageClass::Infrequent)
    .lifecycle(&[
        LifecycleRule::new().prefix("tmp/").delete_after_days(1),
        objects::LifecycleRule::new()
            .prefix("logs/")
            .move_to_infrequent_after_days(30)
            .move_to_cold_after_days(90)
            .delete_after_days(365),
        LifecycleRule::new().delete_noncurrent_after_days(30).keep_noncurrent_versions(5),
    ])
    .retention(Retention::days(1))
    .object_retention();"#,
    );
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let bucket = bucket.expect("a bucket");
    assert!(bucket.versioned);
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
        r#"static MEDIA: Bucket = Bucket::new("media").storage_class(objects::StorageClass::Auto).lifecycle(&[]);"#,
    );
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    assert_eq!(bucket.expect("a bucket").storage_class, StorageClass::Auto);
}

/// Each bucket rule's diagnostic, worded for Rust, with the text it
/// underlines.
#[test]
fn a_buckets_lifecycle_and_retention_are_checked() {
    use ErrorCode::*;

    let cases: &[(&str, ErrorCode, &str, &str)] = &[
        (
            r#".lifecycle(&[LifecycleRule::new().prefix("a/")])"#,
            InvalidBucketLifecycle,
            "a lifecycle rule needs an action: one or more of `move_to_infrequent_after_days`",
            r#"LifecycleRule::new().prefix("a/")"#,
        ),
        (
            ".lifecycle(&[LifecycleRule::new().move_to_infrequent_after_days(60).delete_after_days(45)])",
            InvalidBucketLifecycle,
            "`delete_after_days` (45) must be later than the rule's \
             `move_to_infrequent_after_days` (60)",
            "45",
        ),
        (
            ".lifecycle(&[LifecycleRule::new().delete_noncurrent_after_days(1)])",
            InvalidBucketLifecycle,
            "`delete_noncurrent_after_days` has no effect: bucket \"b\" is not versioned, so it \
             keeps no noncurrent versions. Declare it with `.versioned()`",
            "1",
        ),
        (
            ".storage_class(StorageClass::Auto).lifecycle(&[LifecycleRule::new().move_to_cold_after_days(90)])",
            InvalidBucketLifecycle,
            "`move_to_cold_after_days` can't be used in bucket \"b\": its storage class is \
             `StorageClass::Auto`",
            "90",
        ),
        (
            ".retention(Retention::days(0))",
            InvalidBucketLifecycle,
            "a bucket's retention is a whole number of days from 1 to 36500 (got 0)",
            "0",
        ),
        (
            ".storage_class(StorageClass::Glacier)",
            InvalidConstructorArguments,
            "`storage_class` takes `StorageClass::Standard`",
            ".storage_class(StorageClass::Glacier)",
        ),
        (
            ".lifecycle(&[LifecycleRule::new().delete_after_days(DAYS)])",
            InvalidConstructorArguments,
            "`delete_after_days` takes a number, written out",
            ".lifecycle(&[LifecycleRule::new().delete_after_days(DAYS)])",
        ),
        (
            ".lifecycle(RULES)",
            InvalidConstructorArguments,
            "`lifecycle` takes the rules written out",
            ".lifecycle(RULES)",
        ),
        (
            ".lifecycle(&[LifecycleRule::new().delete_after_days(1).delete_after_days(2)])",
            InvalidConstructorArguments,
            "`delete_after_days` is set more than once in a lifecycle rule",
            ".lifecycle(&[LifecycleRule::new().delete_after_days(1).delete_after_days(2)])",
        ),
    ];
    for (options, code, message, underlined) in cases {
        let (_, diagnostics, src) =
            bucket_of(&format!("static B: Bucket = Bucket::new(\"b\"){options};"));
        assert_eq!(diagnostics.len(), 1, "{options}: {diagnostics:#?}");
        let d = &diagnostics[0];
        assert_eq!(d.code, *code, "{options}: {d:#?}");
        assert!(
            d.message.starts_with(message),
            "{options}: {:?} does not start with {message:?}",
            d.message
        );
        let range = d.range.expect("has a range");
        let got = &src[range.lo as usize..range.hi as usize];
        assert!(
            got.ends_with(underlined),
            "{options}: underlines {got:?}, not {underlined:?}"
        );
    }
}

/// Every kind of declaration, tagged: a service's, so its own secrets,
/// configs, metrics and cron jobs have a home.
const TAGGED: &str = r#"use std::time::Duration;

use encore::config::{Config, ConfigType};
use encore::cron::{Job, Schedule};
use encore::metrics::Counter;
use encore::objects::Bucket;
use encore::pubsub::{Subscription, Topic};
use encore::reqctx::Field;
use encore::secrets::Secret;
use encore::storage::postgres::Database;
use encore::storage::redis;
use serde::Deserialize;

#[derive(Deserialize, ConfigType)]
struct Checkout {
    max_items: u32,
}

static ORDERS: Topic<String> = Topic::new("orders").tag("data", "pii").tag("tier", "core");
static ORDERS_SUB: Subscription<String> = Subscription::new(&ORDERS, "process-orders", handle)
    .ack_deadline(Duration::from_secs(30))
    .tag("team", "fulfillment");
static DB: Database = Database::new("orders_db").tag("data", "pci");
static UPLOADS: Bucket = Bucket::new("uploads").versioned().tag("data", "pii");
static CLEANUP: Job = Job::new("cleanup", "/cleanup", Schedule::Every("1h")).tag("team", "ops");
static API_KEY: Secret = Secret::new("ApiKey").tag("data", "pci").shared();
static REQUESTS: Counter = Counter::new("requests_total").tag("team", "ops");
static CACHE: redis::Database = redis::Database::new("cache").persistent().tag("data", "");
static CHECKOUT: Config<Checkout> = Config::new("checkout").tag("team", "payments");
static TENANT: Field<String> = Field::new("tenant").trace().tag("data", "pii");
"#;

/// Each resource's kind and its tags, as `(key, value)` pairs.
type KindTags = Vec<(String, Vec<(String, String)>)>;

/// The tags of each resource `src` declares in a Rust service, by kind and
/// name, and the diagnostics.
fn tags_of(src: &str) -> (KindTags, Vec<Diagnostic>) {
    let (metadata, diagnostics) = parse_app(vec![
        FileInput::encore_service(
            native_path("/app/orders/encore.service.json"),
            r#"{ "name": "orders", "lang": "rust" }"#,
        ),
        FileInput::rust(native_path("/app/orders/src/main.rs"), src),
    ]);
    let mut tags: KindTags = metadata
        .resources
        .iter()
        .map(|info| {
            let kind = serde_json::to_value(info.resource.kind()).unwrap();
            (
                kind.as_str().unwrap().to_string(),
                info.resource
                    .tags()
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect(),
            )
        })
        .collect();
    tags.sort();
    (tags, diagnostics)
}

#[test]
fn every_kind_of_declaration_takes_tags() {
    let (tags, diagnostics) = tags_of(TAGGED);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let pair = |k: &str, v: &str| (k.to_string(), v.to_string());
    let expected: Vec<(String, Vec<(String, String)>)> = vec![
        ("bucket".into(), vec![pair("data", "pii")]),
        ("config".into(), vec![pair("team", "payments")]),
        ("context_field".into(), vec![pair("data", "pii")]),
        ("cron_job".into(), vec![pair("team", "ops")]),
        ("metric".into(), vec![pair("team", "ops")]),
        (
            "pub_sub_subscription".into(),
            vec![pair("team", "fulfillment")],
        ),
        (
            "pub_sub_topic".into(),
            vec![pair("data", "pii"), pair("tier", "core")],
        ),
        ("redis_database".into(), vec![pair("data", "")]),
        ("secret".into(), vec![pair("data", "pci")]),
        ("sql_database".into(), vec![pair("data", "pci")]),
    ];
    assert_eq!(tags, expected);
}

#[test]
fn a_tag_is_written_out_once() {
    for (decl, message) in [
        (
            r#"static T: Topic<String> = Topic::new("t").tag(KEY, "pii");"#,
            "a tag's key and value must be string literals: Encore reads them from the source",
        ),
        (
            r#"static T: Topic<String> = Topic::new("t").tag("data");"#,
            "`tag` takes the tag's key and its value: `.tag(\"data\", \"pci\")`",
        ),
        (
            r#"static T: Topic<String> = Topic::new("t").tag("data", "pii").tag("data", "pci");"#,
            "the tag `data` is set more than once",
        ),
        (
            r#"static S: Secret = Secret::new("Key").tag("data", VALUE);"#,
            "a tag's key and value must be string literals: Encore reads them from the source",
        ),
    ] {
        let src = format!(
            "use encore::pubsub::Topic;\nuse encore::secrets::Secret;\nconst KEY: &str = \"data\";\n\
             const VALUE: &str = \"pci\";\n{decl}\n"
        );
        let (tags, diagnostics) = tags_of(&src);
        assert_eq!(diagnostics.len(), 1, "{decl}: {diagnostics:#?}");
        assert_eq!(
            diagnostics[0].code,
            ErrorCode::InvalidConstructorArguments,
            "{decl}"
        );
        assert_eq!(diagnostics[0].message, message, "{decl}");
        assert!(tags.is_empty(), "{decl}: {tags:?}");
    }
}

#[test]
fn a_tag_breaking_the_rules_is_reported_as_invalid_tags() {
    let (tags, diagnostics) = tags_of(
        "use encore::storage::postgres::Database;\n\
         static DB: Database = Database::new(\"orders_db\").tag(\"Data\", \"pci\");\n",
    );
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].code, ErrorCode::InvalidTags);
    assert!(
        diagnostics[0].message.contains("invalid tag key \"Data\""),
        "{diagnostics:#?}"
    );
    // Read as written: the rules are checked, not applied.
    assert_eq!(tags.len(), 1);
}

/// The ClickHouse databases a file declares, as (name, migrations path, tags),
/// and its diagnostics, in an app that enables them.
fn clickhouse_databases(src: &str) -> (Vec<DatabaseDecl>, Vec<Diagnostic>) {
    let root = app_root("migrations");
    let app_rs = root.path().join("app.rs").to_string_lossy().into_owned();
    let (metadata, diagnostics) = parse_app(vec![
        FileInput::rust(app_rs, src),
        FileInput::app_manifest(root.path().join("encore.app.json").to_string_lossy(), "{}"),
    ]);
    let databases = metadata
        .resources
        .iter()
        .filter_map(|r| match &r.resource {
            Resource::ClickHouseDatabase(db) => Some((
                db.name.clone(),
                db.migrations_path.clone(),
                db.tags.get("data").cloned(),
            )),
            _ => None,
        })
        .collect();
    (databases, diagnostics)
}

#[test]
fn a_clickhouse_database_takes_its_options_as_chained_methods() {
    let (dbs, diagnostics) = clickhouse_databases(
        r#"use encore::storage::clickhouse::Database;

static PLAIN: Database = Database::new("plain");
static EVENTS: Database = Database::new("events")
    .migrations("./migrations")
    .tag("data", "analytics");
static NAMED: Database = Database::named("events");
"#,
    );
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    assert_eq!(
        dbs,
        vec![
            ("plain".to_string(), None, None),
            (
                "events".to_string(),
                Some("./migrations".to_string()),
                Some("analytics".to_string())
            ),
        ]
    );
}

#[test]
fn a_clickhouse_database_declaration_that_cannot_be_read_is_rejected() {
    let cases = [
        (
            r#"static DB: Database = Database::new("db").migrations(PATH);"#,
            ErrorCode::InvalidConstructorArguments,
            "must be a string literal",
        ),
        (
            r#"static DB: Database = Database::new("db").source("drizzle");"#,
            ErrorCode::InvalidConstructorArguments,
            "`source` is not a ClickHouse database option",
        ),
        (
            r#"static DB: Database = Database::named("db").migrations("./m");"#,
            ErrorCode::InvalidConstructorArguments,
            "`migrations` cannot be set on `Database::named`",
        ),
        (
            r#"static DB: Wrapper = wrap(Database::new("db"));"#,
            ErrorCode::InvalidResourceBinding,
            "package-level statics",
        ),
    ];
    for (decl, code, message) in cases {
        let src = format!("use encore::storage::clickhouse::Database;\n\n{decl}\n");
        let (dbs, diagnostics) = clickhouse_databases(&src);
        assert_eq!(dbs, Vec::new(), "{decl}");
        assert_eq!(diagnostics.len(), 1, "{decl}: {diagnostics:#?}");
        assert_eq!(diagnostics[0].code, code, "{decl}");
        assert!(
            diagnostics[0].message.contains(message),
            "{decl}: {diagnostics:#?}"
        );
    }
}
