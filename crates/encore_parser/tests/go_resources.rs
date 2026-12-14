//! End-to-end extraction for the Go frontend, plus the salsa firewall behaviour
//! (the Go counterpart of `incremental.rs`). These tests shell out to the
//! `encore_goparser` oracle (`go run ...`), so they need Go on `PATH`.

use encore_parser::db::Database;
use encore_parser::ir::{Resource, SecretScope};
use encore_parser::queries::{self, FileRole, SourceFile, Workspace};
use encore_parser::testing::{assert_query_not_run, assert_query_ran, executed_queries};
use encore_parser::{FileInput, parse_app};
use salsa::Setter;

const TOPIC_APP: &str = r#"package orders

import "sdk.encore.dev/v2/pubsub"

type OrderEvent struct{ ID string }

// Orders is the orders topic.
var Orders = pubsub.NewOrderedTopic[OrderEvent]("orders", pubsub.TopicConfig{
	ExactlyOnce: true,
})
"#;

#[test]
fn extracts_a_go_topic() {
    let (metadata, diagnostics) = parse_app(vec![FileInput::go("orders.go", TOPIC_APP)]);
    assert!(
        diagnostics.is_empty(),
        "unexpected diagnostics: {diagnostics:#?}"
    );
    assert_eq!(metadata.resources.len(), 1, "{metadata:#?}");

    let info = &metadata.resources[0];
    assert_eq!(info.bind_name.as_deref(), Some("Orders"));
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

/// A Go package exercising every milestone-1 infrastructure resource (Secret
/// aside — it is covered on its own below).
const ALL_RESOURCES: &str = r#"package app

import (
	"time"

	"sdk.encore.dev/v2/cron"
	"sdk.encore.dev/v2/metrics"
	"sdk.encore.dev/v2/pubsub"
	"sdk.encore.dev/v2/storage/objects"
	"sdk.encore.dev/v2/storage/redis"
	"sdk.encore.dev/v2/storage/postgres"
)

type OrderEvent struct{ ID string }

// Orders is the orders topic.
var Orders = pubsub.NewOrderedTopic[OrderEvent]("orders", pubsub.TopicConfig{
	ExactlyOnce: true,
})

var OrdersSub = pubsub.NewSubscription(Orders, "process-orders", pubsub.SubscriptionConfig[OrderEvent]{
	Handler:        processOrder,
	MaxConcurrency: 5,
	AckDeadline:    30 * time.Second,
	MinBackoff:     10 * time.Second,
	MaxAttempts:    10,
})

var DB = postgres.NewDatabase("orders_db", postgres.DatabaseConfig{
	Migrations: "./migrations",
})

var Uploads = objects.NewBucket("uploads", objects.BucketConfig{Versioned: true})

var Cleanup = cron.NewJob("cleanup", cron.JobConfig{
	Title: "Nightly cleanup",
	Path:  "/internal/cleanup",
	Every: 24 * cron.Hour,
})

var Requests = metrics.NewCounter[uint64]("requests_total", metrics.CounterConfig{})

type Labels struct{ Method string }

var Latency = metrics.NewGaugeGroup[Labels, float64]("request_latency", metrics.GaugeConfig{})

var Sessions = redis.NewDatabase("sessions", redis.DatabaseConfig{})

var Ledger = redis.NewDatabase("ledger", redis.DatabaseConfig{Persistent: true})

func processOrder() {}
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
            r#"{ "name": "orders", "lang": "go" }"#,
        ),
        FileInput::go(path("app.go"), ALL_RESOURCES),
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
fn reports_topic_defined_inside_a_function() {
    let src = r#"package orders

import "sdk.encore.dev/v2/pubsub"

func init() {
	_ = pubsub.NewTopic[int]("orders", pubsub.TopicConfig{})
}
"#;
    let (_metadata, diagnostics) = parse_app(vec![FileInput::go("orders.go", src)]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(
        diagnostics[0].code,
        encore_parser::ir::ErrorCode::InvalidResourceBinding
    );
}

/// The diagnostics a Go file declaring Redis databases gets.
fn redis_diagnostics(decls: &str) -> Vec<encore_parser::ir::Diagnostic> {
    let src = format!("package app\n\nimport \"sdk.encore.dev/v2/storage/redis\"\n\n{decls}");
    parse_app(vec![FileInput::go("app.go", &src)]).1
}

#[test]
fn rejects_redis_configuration_it_cannot_read() {
    use encore_parser::ir::ErrorCode::*;
    let cases = [
        // A value Encore cannot read is not taken as the default.
        (
            r#"var on = true
var DB = redis.NewDatabase("db", redis.DatabaseConfig{Persistent: on})"#,
            InvalidFieldValue,
        ),
        (
            r#"var cfg = redis.DatabaseConfig{}
var DB = redis.NewDatabase("db", cfg)"#,
            InvalidConstructorArguments,
        ),
        (
            r#"func init() { _ = redis.NewDatabase("db", redis.DatabaseConfig{}) }"#,
            InvalidResourceBinding,
        ),
    ];
    for (decls, code) in cases {
        let diagnostics = redis_diagnostics(decls);
        assert_eq!(
            diagnostics.iter().map(|d| d.code).collect::<Vec<_>>(),
            vec![code],
            "{decls}: {diagnostics:#?}"
        );
    }
}

#[test]
fn a_named_redis_database_names_a_declared_one() {
    let declared = r#"package app

import "sdk.encore.dev/v2/storage/redis"

var Sessions = redis.NewDatabase("sessions", redis.DatabaseConfig{})
"#;
    let named = r#"package other

import "sdk.encore.dev/v2/storage/redis"

var Sessions = redis.Named("sessions")

var Missing = redis.Named("missing")
"#;
    let (metadata, diagnostics) = parse_app(vec![
        FileInput::go("app/app.go", declared),
        FileInput::go("other/other.go", named),
    ]);
    // A reference declares nothing, and must name a database that is.
    assert_eq!(metadata.resources.len(), 1, "{metadata:#?}");
    assert_eq!(
        diagnostics.iter().map(|d| d.code).collect::<Vec<_>>(),
        vec![encore_parser::ir::ErrorCode::UnknownNamedResource],
        "{diagnostics:#?}"
    );
    assert!(
        diagnostics[0].message.contains("missing"),
        "{diagnostics:#?}"
    );
}

/// `Named` takes a plain `string`, so Go accepts any expression there; the
/// parser is what holds the name to a literal.
#[test]
fn a_named_reference_needs_a_literal_name() {
    use encore_parser::ir::ErrorCode::InvalidConstructorArguments;
    let calls = [
        ("sdk.encore.dev/v2/storage/objects", "objects.Named(name)"),
        ("sdk.encore.dev/v2/storage/postgres", "postgres.Named(name)"),
        ("sdk.encore.dev/v2/storage/redis", "redis.Named(name)"),
        (
            "sdk.encore.dev/v2/storage/redis",
            "redis.Named(prefix + \"s\")",
        ),
        ("sdk.encore.dev/v2/pubsub", "pubsub.Named[Event](name)"),
        (
            "sdk.encore.dev/v2/pubsub",
            "pubsub.NamedOrdered[Event](name)",
        ),
    ];
    for (import, call) in calls {
        let src = format!(
            "package app\n\nimport \"{import}\"\n\ntype Event struct{{}}\n\n\
             const name = \"things\"\n\nvar prefix = \"app-\"\n\nvar Ref = {call}\n"
        );
        let (metadata, diagnostics) = parse_app(vec![FileInput::go("app.go", &src)]);
        assert_eq!(
            diagnostics.iter().map(|d| d.code).collect::<Vec<_>>(),
            vec![InvalidConstructorArguments],
            "{call}: {diagnostics:#?}"
        );
        assert!(
            diagnostics[0].message.contains("string literal"),
            "{call}: {diagnostics:#?}"
        );
        assert!(metadata.resources.is_empty(), "{call}: {metadata:#?}");
    }
}

#[test]
fn converts_go_resources_to_proto() {
    let root = app_root("migrations");
    let (metadata, diagnostics) = parse_app(all_resources(&root));
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let r = encore_parser::app_metadata_to_proto(&metadata, &[], &[], &[], &Default::default())
        .data
        .resources
        .expect("resources");

    assert!(r.pubsub_topics.contains_key("orders"));
    // Subscriptions are keyed "<topic>.<name>", where the topic is the (still
    // unresolved) variable identifier — `Orders` in Go. Durations convert ms → ns.
    let sub = &r.pubsub_subscriptions["Orders.process-orders"];
    assert_eq!(sub.topic, "Orders");
    assert_eq!(sub.ack_deadline, 30_000 * 1_000_000);
    // Cron schedule uses the legacy "every:<minutes>" convention, and the job
    // requests its path of the service that declares it.
    let cleanup = r.cron_jobs["cleanup"].def.as_ref().unwrap();
    assert_eq!(cleanup.schedule, "every:1440");
    assert_eq!(cleanup.target_service, "orders");
    assert_eq!(cleanup.target_path, "/internal/cleanup");
}

/// An `encore.service.json` for a Go service rooted at `dir`.
fn go_service(dir: &str, name: &str) -> FileInput {
    FileInput::encore_service(
        format!("{dir}/encore.service.json"),
        format!(r#"{{ "name": "{name}", "lang": "go" }}"#),
    )
}

#[test]
fn extracts_service_scoped_secrets() {
    let src = r#"package users

import "sdk.encore.dev/v2/secrets"

// APIKey authenticates us upstream.
var APIKey = secrets.New[string]("APIKey")

var DatabaseURL = secrets.New[string]("DatabaseURL")
"#;
    let (metadata, diagnostics) = parse_app(vec![
        go_service("users", "users"),
        FileInput::go("users/secrets.go", src),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");

    let mut found: Vec<(&str, Option<&str>, SecretScope, Option<&str>)> = metadata
        .resources
        .iter()
        .filter_map(|r| match &r.resource {
            Resource::Secret(s) => Some((
                s.name.as_str(),
                r.bind_name.as_deref(),
                s.scope,
                s.service_name.as_deref(),
            )),
            _ => None,
        })
        .collect();
    found.sort_unstable_by_key(|f| f.0);
    assert_eq!(
        found,
        [
            (
                "APIKey",
                Some("APIKey"),
                SecretScope::Service,
                Some("users")
            ),
            (
                "DatabaseURL",
                Some("DatabaseURL"),
                SecretScope::Service,
                Some("users")
            ),
        ]
    );

    let doc = metadata
        .resources
        .iter()
        .find(|r| matches!(&r.resource, Resource::Secret(s) if s.name == "APIKey"))
        .and_then(|r| r.doc.as_deref());
    assert_eq!(doc, Some("APIKey authenticates us upstream."));
}

#[test]
fn a_secret_name_is_not_held_to_metric_name_rules() {
    let name = "A".repeat(252);
    let src = format!(
        "package users\n\nimport \"sdk.encore.dev/v2/secrets\"\n\nvar Key = secrets.New[string](\"{name}\")\n"
    );
    let (_, diagnostics) = parse_app(vec![
        go_service("users", "users"),
        FileInput::go("users/secrets.go", &src),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
}

#[test]
fn shared_secrets_need_no_service() {
    let src = r#"package shared

import "sdk.encore.dev/v2/secrets"

var Signing = secrets.New[string]("SigningKey", secrets.Config{Scope: secrets.Shared})
"#;
    let (metadata, diagnostics) = parse_app(vec![FileInput::go("shared/secrets.go", src)]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");

    let found: Vec<_> = metadata
        .resources
        .iter()
        .filter_map(|r| match &r.resource {
            Resource::Secret(s) => Some((s.name.as_str(), s.scope, s.service_name.as_deref())),
            _ => None,
        })
        .collect();
    assert_eq!(found, [("SigningKey", SecretScope::Shared, None)]);
}

#[test]
fn rejects_a_service_scoped_secret_outside_a_service() {
    let src = r#"package app

import "sdk.encore.dev/v2/secrets"

var APIKey = secrets.New[string]("APIKey")
"#;
    let (_, diagnostics) = parse_app(vec![FileInput::go("app/secrets.go", src)]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(
        diagnostics[0].code,
        encore_parser::ir::ErrorCode::SecretOutsideService
    );
    assert!(
        diagnostics[0].message.contains("secrets.Shared"),
        "the error should point at the shared alternative: {diagnostics:#?}"
    );
}

#[test]
fn a_secrets_scope_is_its_configs() {
    // The config is optional, and read under whatever name the file imports
    // the package by; its Scope and Description are read together.
    let src = r#"package users

import (
	"sdk.encore.dev/v2/secrets"
	s "sdk.encore.dev/v2/secrets"
)

var Own = secrets.New[string]("Own")

var Plain = secrets.New[string]("Plain", secrets.Config{})

var Signing = secrets.New[string]("Signing", secrets.Config{
	Scope:       secrets.Shared,
	Description: "Issued by Acme Pay.",
})

var Token = s.New[string]("Token", s.Config{Scope: s.Global})

var Explicit = secrets.New[string]("Explicit", secrets.Config{Scope: secrets.Service})
"#;
    let (metadata, diagnostics) = parse_app(vec![
        go_service("users", "users"),
        FileInput::go("users/secrets.go", src),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let found: Vec<_> = metadata
        .resources
        .iter()
        .filter_map(|info| match &info.resource {
            Resource::Secret(s) => Some((s.name.as_str(), s.scope, s.description.as_deref())),
            _ => None,
        })
        .collect();
    assert_eq!(
        found,
        [
            ("Own", SecretScope::Service, None),
            ("Plain", SecretScope::Service, None),
            ("Signing", SecretScope::Shared, Some("Issued by Acme Pay.")),
            ("Token", SecretScope::Global, None),
            ("Explicit", SecretScope::Service, None),
        ]
    );
}

#[test]
fn rejects_a_secret_config_not_written_out() {
    // A scope from a variable, another package's `Shared`, a config from a
    // variable, and a second config: the parser reads them from the source,
    // so each is an error where it is written.
    let src = r#"package users

import (
	"sdk.encore.dev/v2/config"
	"sdk.encore.dev/v2/secrets"
)

var scope = secrets.Shared

var cfg = secrets.Config{Scope: secrets.Shared}

var A = secrets.New[string]("A", secrets.Config{Scope: scope})

var B = secrets.New[string]("B", secrets.Config{Scope: config.Shared})

var C = secrets.New[string]("C", cfg)

var D = secrets.New[string]("D", secrets.Config{}, secrets.Config{Scope: secrets.Global})
"#;
    let (metadata, diagnostics) = parse_app(vec![
        go_service("users", "users"),
        FileInput::go("users/secrets.go", src),
    ]);
    let messages: Vec<_> = diagnostics.iter().map(|d| d.message.as_str()).collect();
    let unwritten = "the scope must be written out as secrets.Service, secrets.Shared or \
                     secrets.Global: Encore reads it from the source";
    assert_eq!(
        messages,
        [
            unwritten,
            unwritten,
            "the config must be a secrets.Config literal",
            "secrets.New takes at most one secrets.Config",
        ],
        "{diagnostics:#?}"
    );
    assert!(
        diagnostics
            .iter()
            .all(|d| d.code == encore_parser::ir::ErrorCode::InvalidConstructorArguments)
    );
    assert!(
        !metadata
            .resources
            .iter()
            .any(|r| matches!(r.resource, Resource::Secret(_))),
        "{:#?}",
        metadata.resources
    );
}

#[test]
fn rejects_a_secret_declared_inside_a_function() {
    let src = r#"package users

import "sdk.encore.dev/v2/secrets"

func load() {
	_ = secrets.New[string]("APIKey")
}
"#;
    let (_, diagnostics) = parse_app(vec![
        go_service("users", "users"),
        FileInput::go("users/secrets.go", src),
    ]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert!(
        diagnostics[0].message.contains("package-level"),
        "{diagnostics:#?}"
    );
}

#[test]
fn rejects_a_non_literal_secret_name() {
    let src = r#"package users

import "sdk.encore.dev/v2/secrets"

const name = "APIKey"

var APIKey = secrets.New[string](name)
"#;
    let (_, diagnostics) = parse_app(vec![
        go_service("users", "users"),
        FileInput::go("users/secrets.go", src),
    ]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert!(
        diagnostics[0].message.contains("string literal"),
        "{diagnostics:#?}"
    );
}

#[test]
fn raw_string_literal_is_taken_verbatim() {
    // A backquoted raw string keeps `\n` as the two literal characters; the
    // interpreted double-quoted form decodes the escape to a newline.
    let src = r#"package app

import "sdk.encore.dev/v2/metrics"

var Raw = metrics.NewCounter[uint64]("raw", metrics.CounterConfig{
	Unit:  `a\nb`,
	Scope: metrics.Global,
})

var Interpreted = metrics.NewCounter[uint64]("interpreted", metrics.CounterConfig{
	Unit:  "a\nb",
	Scope: metrics.Global,
})
"#;
    let (metadata, diagnostics) = parse_app(vec![FileInput::go("app.go", src)]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");

    let unit = |bind: &str| -> Option<String> {
        metadata.resources.iter().find_map(|r| match &r.resource {
            Resource::Metric(m) if r.bind_name.as_deref() == Some(bind) => m.unit.clone(),
            _ => None,
        })
    };
    assert_eq!(unit("Raw").as_deref(), Some(r"a\nb"));
    assert_eq!(unit("Interpreted").as_deref(), Some("a\nb"));
}

#[test]
fn parses_hex_and_underscore_integer_literals() {
    // `1_000` (digit separator) and `0x10` (radix prefix) are both legal Go int
    // literals that the scanner preserves verbatim.
    let src = r#"package app

import "sdk.encore.dev/v2/pubsub"

type E struct{}

var T = pubsub.NewTopic[E]("orders", pubsub.TopicConfig{})

var S = pubsub.NewSubscription(T, "worker", pubsub.SubscriptionConfig{
	Handler:        h,
	MaxConcurrency: 1_000,
	MaxAttempts:    0x10,
})

func h() {}
"#;
    let (metadata, diagnostics) = parse_app(vec![FileInput::go("app.go", src)]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let sub = metadata
        .resources
        .iter()
        .find_map(|r| match &r.resource {
            Resource::PubSubSubscription(s) => Some(s),
            _ => None,
        })
        .expect("subscription");
    assert_eq!(sub.max_concurrency, Some(1_000));
    assert_eq!(sub.max_attempts, 16);
}

/// Whether a query of the given name ran at all in `events`.
fn ran(db: &Database, events: &[salsa::Event], name: &str) -> bool {
    executed_queries(db, events).iter().any(|q| q == name)
}

/// The salsa firewall for Go: a cosmetic edit (a blank line) re-runs `parse` and
/// the cheap `module_items` join to refresh positions, but `structure` backdates
/// (its `eq_ignore_pos` ignores offsets and comments), so the resolver
/// (`resolved_items`) and per-resource `resource`/`app_metadata` are skipped.
#[test]
fn firewall_skips_resolver_on_whitespace() {
    let mut db = Database::with_event_log();
    let file = SourceFile::new(
        &db,
        "orders.go".to_string(),
        TOPIC_APP.to_string(),
        FileRole::Go,
        0,
    );
    let ws = Workspace::new(&db, vec![file], None);

    // Prime the cache, then start observing.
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
/// re-running the resolver — the comment-ignoring `eq_ignore_pos` lets `structure`
/// backdate while `positions` picks up the new text.
#[test]
fn doc_edit_updates_doc_without_rerunning_resolver() {
    let mut db = Database::with_event_log();
    let file = SourceFile::new(
        &db,
        "orders.go".to_string(),
        TOPIC_APP.to_string(),
        FileRole::Go,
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

// ---------------------------------------------------------------------------
// Package-aware discovery: the soundness cases textual matching got wrong.
// Each of these needs package context, so the fixtures carry a `go.mod`.
// ---------------------------------------------------------------------------

/// A `go.mod`-rooted app with one package, for the resolution tests.
fn pkg_app(
    files: &[(&str, &str)],
) -> (
    encore_parser::AppMetadata,
    Vec<encore_parser::ir::Diagnostic>,
) {
    let mut inputs = vec![FileInput::new(
        "go.mod",
        "module example.com/app\n\ngo 1.25.0\n",
        FileRole::GoMod,
    )];
    inputs.extend(files.iter().map(|(path, text)| FileInput::go(*path, *text)));
    parse_app(inputs)
}

#[test]
fn a_package_scope_name_shadowing_the_import_stops_the_match() {
    // `var postgres = …` makes `postgres.NewDatabase` a field access on the
    // variable, in every file of the package. Textual matching declared a
    // database here.
    let (metadata, _) = pkg_app(&[
        (
            "svc/shadow.go",
            "package svc\n\nvar postgres = struct{ NewDatabase func(string, int) int }{}\n",
        ),
        (
            "svc/svc.go",
            "package svc\n\nvar db = postgres.NewDatabase(\"mydb\", 1)\n",
        ),
    ]);
    assert_eq!(
        metadata.resources.len(),
        0,
        "a shadowed alias must not declare a resource: {:#?}",
        metadata.resources
    );
}

#[test]
fn a_body_local_shadow_stops_the_match_at_that_occurrence() {
    let (metadata, _) = pkg_app(&[(
        "svc/svc.go",
        concat!(
            "package svc\n\n",
            "import \"sdk.encore.dev/v2/storage/postgres\"\n\n",
            // The real declaration matches…
            "var db = postgres.NewDatabase(\"real\", postgres.DatabaseConfig{})\n\n",
            "func helper() {\n",
            "\tpostgres := fake{}\n",
            // …the shadowed call does not (it is not even a constructor).
            "\t_ = postgres.NewDatabase(\"bogus\", 0)\n",
            "}\n\n",
            "type fake struct{}\n\n",
            "func (fake) NewDatabase(name string, x int) int { return x }\n",
        ),
    )]);
    let names: Vec<&str> = metadata
        .resources
        .iter()
        .filter_map(|r| match &r.resource {
            Resource::SqlDatabase(db) => Some(db.name.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        names,
        ["real"],
        "only the unshadowed occurrence declares a database"
    );
}

#[test]
fn an_import_matches_under_its_package_clause_not_its_path_segment() {
    // The alias of an un-aliased import is its package *clause*. A local
    // package re-exporting the SDK under a different clause is contrived, so
    // pin the plain case: the clause and the last segment differ for the
    // *user's own* package, and a constructor tracked under the segment name
    // must not match through it.
    let (metadata, _) = pkg_app(&[
        (
            "lib/postgres/util.go",
            // The directory says postgres; the clause says helpers.
            "package helpers\n\nfunc NewDatabase(name string, x int) int { return x }\n",
        ),
        (
            "svc/svc.go",
            // Un-aliased import: this file refers to it as `helpers`, so the
            // path-segment spelling `postgres.NewDatabase` resolves to nothing.
            "package svc\n\nimport \"example.com/app/lib/postgres\"\n\nvar _ = helpers.NewDatabase(\"x\", 1)\n",
        ),
    ]);
    assert_eq!(
        metadata.resources.len(),
        0,
        "a user package named after the SDK must not declare resources: {:#?}",
        metadata.resources
    );
}

#[test]
fn discovery_backdates_on_a_body_edit() {
    // The package-aware walk re-runs on a body edit (occurrence
    // classification is body-dependent), but its output is span-free: an
    // unchanged summary backdates, and nothing downstream re-runs.
    let mut db = Database::with_event_log();
    let go_mod = SourceFile::new(
        &db,
        "go.mod".to_string(),
        "module example.com/app\n\ngo 1.25.0\n".to_string(),
        FileRole::GoMod,
        0,
    );
    let src = concat!(
        "package svc\n\n",
        "import \"sdk.encore.dev/v2/storage/postgres\"\n\n",
        "var db = postgres.NewDatabase(\"mydb\", postgres.DatabaseConfig{})\n\n",
        "func helper() int {\n\treturn 1\n}\n",
    );
    let file = SourceFile::new(
        &db,
        "svc/svc.go".to_string(),
        src.to_string(),
        FileRole::Go,
        1,
    );
    let files = vec![go_mod, file];
    let go = encore_parser::go_workspace::GoMirror::new(&mut db, &files, Default::default());
    let ws = Workspace::new(&db, files, Some(go.ws));

    let _ = queries::app_metadata(&db, ws);
    let _ = db.take_events();

    // Edit the helper's body.
    let mut mirror = go;
    mirror.set_text(&mut db, "svc/svc.go", &src.replace("return 1", "return 2"));
    file.set_text(&mut db)
        .to(src.replace("return 1", "return 2"));

    let _ = queries::app_metadata(&db, ws);
    let events = db.take_events();
    let ran = executed_queries(&db, &events);

    // The walk re-ran…
    assert!(
        ran.iter().any(|q| q == "go_resolved_items"),
        "the walk re-runs on a body edit: {ran:?}"
    );
    // …but its output backdated, so per-resource work did not.
    assert!(
        !ran.iter().any(|q| q == "resource"),
        "an unchanged summary must backdate: {ran:?}"
    );
}

#[test]
fn a_cross_package_topic_reference_resolves_to_the_topic() {
    // `pubsub.NewSubscription(other.Orders, …)` — a topic declared in another
    // package. The old walk recorded raw identifier text and could not even
    // represent a qualified reference; the subscription's topic came out
    // empty, and validation scoped uniqueness on that spelling.
    let (metadata, diagnostics) = pkg_app(&[
        (
            "other/topic.go",
            concat!(
                "package other\n\n",
                "import \"sdk.encore.dev/v2/pubsub\"\n\n",
                "type Event struct{ ID string }\n\n",
                "var Orders = pubsub.NewTopic[Event](\"orders\", pubsub.TopicConfig{\n",
                "\tDeliveryGuarantee: pubsub.AtLeastOnce,\n",
                "})\n",
            ),
        ),
        (
            "svc/svc.go",
            concat!(
                "package svc\n\n",
                "import (\n",
                "\t\"sdk.encore.dev/v2/pubsub\"\n\n",
                "\t\"example.com/app/other\"\n",
                ")\n\n",
                "var _ = pubsub.NewSubscription(other.Orders, \"handle-orders\", pubsub.SubscriptionConfig[other.Event]{})\n",
            ),
        ),
    ]);
    assert!(
        diagnostics.is_empty(),
        "unexpected diagnostics: {diagnostics:#?}"
    );

    let sub = metadata
        .resources
        .iter()
        .find_map(|r| match &r.resource {
            Resource::PubSubSubscription(s) => Some(s),
            _ => None,
        })
        .expect("the subscription was extracted");

    // The reference resolved to the declaring package and variable…
    let target = sub.topic_target.as_ref().expect("the reference resolved");
    assert_eq!(target.package, "example.com/app/other");
    assert_eq!(target.name, "Orders");
    // …and the subscription names the *topic*, not the variable's spelling.
    assert_eq!(sub.topic.as_deref(), Some("orders"));
}

#[test]
fn same_named_subscriptions_on_one_topic_collide_across_spellings() {
    // Two subscriptions named "dup" on the SAME topic, reached through two
    // different spellings (bare and qualified). Uniqueness used to key on the
    // spelling, so they never collided.
    let (_, diagnostics) = pkg_app(&[
        (
            "other/topic.go",
            concat!(
                "package other\n\n",
                "import \"sdk.encore.dev/v2/pubsub\"\n\n",
                "type Event struct{ ID string }\n\n",
                "var Orders = pubsub.NewTopic[Event](\"orders\", pubsub.TopicConfig{\n",
                "\tDeliveryGuarantee: pubsub.AtLeastOnce,\n",
                "})\n\n",
                "var _ = pubsub.NewSubscription(Orders, \"dup\", pubsub.SubscriptionConfig[Event]{})\n",
            ),
        ),
        (
            "svc/svc.go",
            concat!(
                "package svc\n\n",
                "import (\n",
                "\t\"sdk.encore.dev/v2/pubsub\"\n\n",
                "\t\"example.com/app/other\"\n",
                ")\n\n",
                "var _ = pubsub.NewSubscription(other.Orders, \"dup\", pubsub.SubscriptionConfig[other.Event]{})\n",
            ),
        ),
    ]);
    assert!(
        diagnostics
            .iter()
            .any(|d| d.message.contains("already defined on this topic")),
        "two spellings of one topic must collide: {diagnostics:#?}"
    );
}

#[test]
fn referencing_a_constructor_without_calling_it_is_an_error() {
    // `var newDB = postgres.NewDatabase` aliases the constructor; nothing is
    // declared, and the app then uses a database Encore never provisions.
    // This used to be silence.
    let (metadata, diagnostics) = pkg_app(&[(
        "svc/svc.go",
        concat!(
            "package svc\n\n",
            "import \"sdk.encore.dev/v2/storage/postgres\"\n\n",
            "var newDB = postgres.NewDatabase\n",
        ),
    )]);
    assert_eq!(metadata.resources.len(), 0);
    assert!(
        diagnostics
            .iter()
            .any(|d| d.message.contains("must be called")),
        "the aliased constructor is reported: {diagnostics:#?}"
    );
}

#[test]
fn a_called_constructor_is_not_flagged_as_a_reference() {
    // The check must not misfire on ordinary declarations — including the
    // generic form, whose callee sits behind an index expression.
    let (metadata, diagnostics) = pkg_app(&[(
        "svc/svc.go",
        concat!(
            "package svc\n\n",
            "import (\n",
            "\t\"sdk.encore.dev/v2/pubsub\"\n",
            "\t\"sdk.encore.dev/v2/storage/postgres\"\n",
            ")\n\n",
            "type Event struct{ ID string }\n\n",
            "var db = postgres.NewDatabase(\"mydb\", postgres.DatabaseConfig{})\n\n",
            "var Orders = pubsub.NewTopic[Event](\"orders\", pubsub.TopicConfig{\n",
            "\tDeliveryGuarantee: pubsub.AtLeastOnce,\n",
            "})\n",
        ),
    )]);
    assert!(
        diagnostics.is_empty(),
        "no false positives: {diagnostics:#?}"
    );
    assert_eq!(metadata.resources.len(), 2);
}

/// The bucket a Go file declaring one bucket gets, and its diagnostics.
fn bucket_of(
    decl: &str,
) -> (
    Option<encore_parser::ir::Bucket>,
    Vec<encore_parser::ir::Diagnostic>,
    String,
) {
    let src = format!(
        "package app\n\nimport \"sdk.encore.dev/v2/storage/objects\"\n\nvar days = 1\n\n{decl}\n"
    );
    let (metadata, diagnostics) = parse_app(vec![FileInput::go("app.go", &src)]);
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
        r#"var Uploads = objects.NewBucket("uploads", objects.BucketConfig{
	Versioned:    true,
	StorageClass: objects.StorageCold,
	Lifecycle: []objects.LifecycleRule{
		{Prefix: "tmp/", DeleteAfterDays: 1},
		objects.LifecycleRule{Prefix: "logs/", MoveToInfrequentAfterDays: 30, MoveToColdAfterDays: 90, DeleteAfterDays: 365},
		{DeleteNoncurrentAfterDays: 30, KeepNoncurrentVersions: 5, MoveToColdAfterDays: 0},
		{"", 0, 0, 7, 0, 0},
	},
	Retention:       objects.Retention{Days: 1},
	ObjectRetention: true,
})"#,
    );
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let bucket = bucket.expect("a bucket");
    assert_eq!(bucket.storage_class, StorageClass::Cold);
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
            // A zero value is not set.
            LifecycleRule {
                delete_noncurrent_after_days: Some(30),
                keep_noncurrent_versions: Some(5),
                ..Default::default()
            },
            LifecycleRule {
                delete_after_days: Some(7),
                ..Default::default()
            },
        ]
    );
    assert_eq!(bucket.retention_days, Some(1));
    assert!(bucket.object_retention);

    // The constants' values, written out, are the constants.
    let (bucket, diagnostics, _) = bucket_of(
        r#"var Media = objects.NewBucket("media", objects.BucketConfig{StorageClass: "auto", Retention: objects.Retention{}})"#,
    );
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let bucket = bucket.expect("a bucket");
    assert_eq!(bucket.storage_class, StorageClass::Auto);
    assert_eq!(bucket.retention_days, None);
}

/// An unkeyed config is read by the fields' order in the SDK, as Go assigns
/// them; one with more elements than fields is refused.
#[test]
fn an_unkeyed_bucket_config_is_read_in_field_order() {
    use encore_parser::ir::StorageClass;

    let (bucket, diagnostics, _) = bucket_of(
        "var B = objects.NewBucket(\"b\", objects.BucketConfig{false, true, objects.StorageCold, \
         []objects.LifecycleRule{{\"tmp/\", 0, 0, 40, 0, 0}}, objects.Retention{30}, true})",
    );
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let bucket = bucket.expect("a bucket");
    assert!(bucket.versioned);
    assert!(!bucket.public);
    assert_eq!(bucket.storage_class, StorageClass::Cold);
    assert_eq!(bucket.lifecycle.len(), 1);
    assert_eq!(bucket.lifecycle[0].prefix.as_deref(), Some("tmp/"));
    assert_eq!(bucket.lifecycle[0].delete_after_days, Some(40));
    assert_eq!(bucket.retention_days, Some(30));
    assert!(bucket.object_retention);

    for (decl, message, underlined) in [
        (
            "objects.BucketConfig{false, true, \"\", nil, objects.Retention{}, false, nil, true}",
            "an objects.BucketConfig has 7 fields",
            "true}",
        ),
        (
            "objects.BucketConfig{Retention: objects.Retention{30, 40}}",
            "an objects.Retention has 1 field",
            "40",
        ),
        (
            "objects.BucketConfig{Lifecycle: []objects.LifecycleRule{{\"a/\", 0, 0, 1, 0, 0, 7}}}",
            "an objects.LifecycleRule has 6 fields",
            "7",
        ),
    ] {
        let (bucket, diagnostics, src) =
            bucket_of(&format!("var B = objects.NewBucket(\"b\", {decl})"));
        assert!(bucket.is_none(), "{decl}");
        assert_eq!(diagnostics.len(), 1, "{decl}: {diagnostics:#?}");
        assert_eq!(diagnostics[0].message, message, "{decl}");
        let range = diagnostics[0].range.expect("has a range");
        assert!(
            underlined.starts_with(&src[range.lo as usize..range.hi as usize]),
            "{decl}: {:?}",
            &src[range.lo as usize..range.hi as usize]
        );
    }
}

/// A bucket config Encore can't read is refused, not taken as the default:
/// that would quietly drop versioning, retention or lifecycle rules.
#[test]
fn a_bucket_config_that_is_not_a_literal_is_refused() {
    let (bucket, diagnostics, src) = bucket_of(
        "var cfg = objects.BucketConfig{Versioned: true}\n\nvar B = objects.NewBucket(\"b\", cfg)",
    );
    assert!(bucket.is_none());
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    let d = &diagnostics[0];
    assert_eq!(
        d.code,
        encore_parser::ir::ErrorCode::InvalidConstructorArguments
    );
    assert_eq!(
        d.message,
        "the configuration must be an objects.BucketConfig literal"
    );
    let range = d.range.expect("has a range");
    assert_eq!(&src[range.lo as usize..range.hi as usize], "cfg");
}

/// Each bucket rule's diagnostic, worded for Go, with the text it underlines.
#[test]
fn a_buckets_lifecycle_and_retention_are_checked() {
    use encore_parser::ir::ErrorCode::{self, *};

    let cases: &[(&str, ErrorCode, &str, &str)] = &[
        (
            r#"Lifecycle: []objects.LifecycleRule{{Prefix: "a/"}}"#,
            InvalidBucketLifecycle,
            "a lifecycle rule needs an action: one or more of `MoveToInfrequentAfterDays`",
            r#"{Prefix: "a/"}"#,
        ),
        (
            "Lifecycle: []objects.LifecycleRule{{DeleteAfterDays: -1}}",
            InvalidBucketLifecycle,
            "`DeleteAfterDays` is a whole number of days from 1 to 36500 (got -1)",
            "-1",
        ),
        (
            "Lifecycle: []objects.LifecycleRule{{MoveToInfrequentAfterDays: 29}}",
            InvalidBucketLifecycle,
            "`MoveToInfrequentAfterDays` is at least 30 (got 29)",
            "29",
        ),
        (
            "Lifecycle: []objects.LifecycleRule{{DeleteNoncurrentAfterDays: 3}}",
            InvalidBucketLifecycle,
            "`DeleteNoncurrentAfterDays` has no effect: bucket \"b\" is not versioned, so it keeps \
             no noncurrent versions. Declare it with `Versioned: true`",
            "3",
        ),
        (
            "StorageClass: objects.StorageAuto, Lifecycle: []objects.LifecycleRule{{MoveToInfrequentAfterDays: 30}}",
            InvalidBucketLifecycle,
            "`MoveToInfrequentAfterDays` can't be used in bucket \"b\": its storage class is \
             `objects.StorageAuto`",
            "30",
        ),
        (
            "Retention: objects.Retention{Days: 40000}",
            InvalidBucketLifecycle,
            "a bucket's retention is a whole number of days from 1 to 36500 (got 40000)",
            "40000",
        ),
        (
            "StorageClass: objects.StorageGlacier",
            InvalidFieldValue,
            "StorageClass must be written out as objects.StorageStandard",
            "objects.StorageGlacier",
        ),
        (
            "Lifecycle: rules",
            InvalidConfig,
            "Lifecycle must be a []objects.LifecycleRule composite literal",
            "rules",
        ),
        (
            "Lifecycle: []objects.LifecycleRule{{DeleteAfterDays: days}}",
            InvalidConfig,
            "DeleteAfterDays must be an integer literal",
            "days",
        ),
        (
            "Versioned: on",
            InvalidFieldValue,
            "Versioned must be true or false",
            "on",
        ),
        (
            "ObjectRetention: on",
            InvalidFieldValue,
            "ObjectRetention must be true or false",
            "on",
        ),
    ];
    for (config, code, message, underlined) in cases {
        let (_, diagnostics, src) = bucket_of(&format!(
            "var rules []objects.LifecycleRule\n\nvar on = true\n\nvar B = objects.NewBucket(\"b\", objects.BucketConfig{{{config}}})"
        ));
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

/// Every kind of Go resource, each declared with the same tags.
const TAGGED: &str = r#"package app

import (
	"sdk.encore.dev/v2/config"
	"sdk.encore.dev/v2/cron"
	"sdk.encore.dev/v2/metrics"
	"sdk.encore.dev/v2/pubsub"
	"sdk.encore.dev/v2/reqctx"
	"sdk.encore.dev/v2/secrets"
	"sdk.encore.dev/v2/storage/objects"
	"sdk.encore.dev/v2/storage/postgres"
	"sdk.encore.dev/v2/storage/redis"
)

type Event struct{ ID string }

var Orders = pubsub.NewTopic[Event]("orders", pubsub.TopicConfig{
	Tags: map[string]string{"data": "pci", "tier": "core"},
})

var OrdersSub = pubsub.NewSubscription(Orders, "process-orders", pubsub.SubscriptionConfig[Event]{
	Handler: handle,
	Tags:    map[string]string{"data": "pci", "tier": "core"},
})

var DB = postgres.NewDatabase("orders_db", postgres.DatabaseConfig{
	Tags: map[string]string{"data": "pci", "tier": "core"},
})

var Uploads = objects.NewBucket("uploads", objects.BucketConfig{
	Tags: map[string]string{"data": "pci", "tier": "core"},
})

var Cleanup = cron.NewJob("cleanup", cron.JobConfig{
	Path:  "/internal/cleanup",
	Every: 24 * cron.Hour,
	Tags:  map[string]string{"data": "pci", "tier": "core"},
})

var APIKey = secrets.New[string]("APIKey", secrets.Config{
	Tags: map[string]string{"data": "pci", "tier": "core"},
})

var Requests = metrics.NewCounter[uint64]("requests_total", metrics.CounterConfig{
	Tags: map[string]string{"data": "pci", "tier": "core"},
})

var Latency = metrics.NewHistogram("latency", metrics.HistogramConfig{
	Tags: map[string]string{"data": "pci", "tier": "core"},
})

var Sessions = redis.NewDatabase("sessions", redis.DatabaseConfig{
	Tags: map[string]string{"data": "pci", "tier": "core"},
})

var Limit = config.New[string]("limit", config.Options{
	Tags: map[string]string{"data": "pci", "tier": "core"},
})

var Tenant = reqctx.NewField[string]("tenant-id", reqctx.FieldConfig{
	Trace: true,
	Tags:  map[string]string{"data": "pci", "tier": "core"},
})

func handle() {}
"#;

#[test]
fn every_resource_kind_takes_tags() {
    let (metadata, diagnostics) = parse_app(vec![
        go_service("app", "app"),
        FileInput::go("app/app.go", TAGGED),
    ]);
    let tag_problems: Vec<_> = diagnostics
        .iter()
        .filter(|d| {
            matches!(
                d.code,
                encore_parser::ir::ErrorCode::InvalidFieldValue
                    | encore_parser::ir::ErrorCode::InvalidTags
                    | encore_parser::ir::ErrorCode::InvalidConstructorArguments
            )
        })
        .collect();
    assert!(tag_problems.is_empty(), "{tag_problems:#?}");

    let want: encore_parser::ir::Tags = [("data", "pci"), ("tier", "core")]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let mut kinds: Vec<encore_parser::ir::ResourceKind> = metadata
        .resources
        .iter()
        .map(|r| {
            assert_eq!(r.resource.tags(), &want, "{:#?}", r.resource);
            r.resource.kind()
        })
        .collect();
    kinds.sort();
    kinds.dedup();
    assert_eq!(kinds.len(), 10, "{kinds:?}");
}

/// The diagnostics a Go file declaring a topic with `tags` gets.
fn topic_tags_diagnostics(tags: &str) -> Vec<encore_parser::ir::Diagnostic> {
    let src = format!(
        "package app\n\nimport \"sdk.encore.dev/v2/pubsub\"\n\nvar tags = map[string]string{{}}\n\n\
         var Orders = pubsub.NewTopic[int](\"orders\", pubsub.TopicConfig{{Tags: {tags}}})\n"
    );
    parse_app(vec![FileInput::go("app.go", &src)]).1
}

#[test]
fn tags_are_written_out() {
    for (tags, message) in [
        ("tags", "Tags must be a map[string]string literal"),
        (
            "map[string]string{\"data\": strings.ToLower(\"PCI\")}",
            "string literals",
        ),
        (
            "map[string]string{\"data\": \"pci\", \"data\": \"phi\"}",
            "written twice",
        ),
    ] {
        let diagnostics = topic_tags_diagnostics(tags);
        assert_eq!(diagnostics.len(), 1, "{tags}: {diagnostics:#?}");
        assert_eq!(
            diagnostics[0].code,
            encore_parser::ir::ErrorCode::InvalidFieldValue,
            "{tags}"
        );
        assert!(
            diagnostics[0].message.contains(message),
            "{tags}: {}",
            diagnostics[0].message
        );
    }
}

#[test]
fn tags_follow_the_rules() {
    let diagnostics = topic_tags_diagnostics("map[string]string{\"Data\": \"pci\"}");
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(
        diagnostics[0].code,
        encore_parser::ir::ErrorCode::InvalidTags
    );
    assert!(diagnostics[0].message.contains("\"Data\""));
}

#[test]
fn extracts_a_go_clickhouse_database() {
    let declared = r#"package app

import "sdk.encore.dev/v2/storage/clickhouse"

// Events holds the app's analytics events.
var Events = clickhouse.NewDatabase("events", clickhouse.DatabaseConfig{
	Migrations: "./migrations",
	Tags:       map[string]string{"data": "analytics"},
})
"#;
    let named = r#"package other

import "sdk.encore.dev/v2/storage/clickhouse"

var Events = clickhouse.Named("events")

var Missing = clickhouse.Named("missing")
"#;
    let (metadata, diagnostics) = parse_app(vec![
        FileInput::go("app/app.go", declared),
        FileInput::go("other/other.go", named),
    ]);
    // A reference declares nothing, and must name a database that is.
    assert_eq!(metadata.resources.len(), 1, "{metadata:#?}");
    assert_eq!(
        diagnostics.iter().map(|d| d.code).collect::<Vec<_>>(),
        vec![encore_parser::ir::ErrorCode::UnknownNamedResource],
        "{diagnostics:#?}"
    );
    let info = &metadata.resources[0];
    assert_eq!(info.bind_name.as_deref(), Some("Events"));
    assert_eq!(
        info.doc.as_deref(),
        Some("Events holds the app's analytics events.")
    );
    let Resource::ClickHouseDatabase(db) = &info.resource else {
        panic!("expected a ClickHouse database, got {:#?}", info.resource);
    };
    assert_eq!(db.name, "events");
    assert_eq!(db.migrations_path.as_deref(), Some("./migrations"));
    assert_eq!(db.tags.get("data").map(String::as_str), Some("analytics"));
}

#[test]
fn a_go_clickhouse_database_is_declared_at_package_level() {
    let src = r#"package app

import "sdk.encore.dev/v2/storage/clickhouse"

func init() {
	_ = clickhouse.NewDatabase("events", clickhouse.DatabaseConfig{})
}
"#;
    let (_metadata, diagnostics) = parse_app(vec![FileInput::go("app.go", src)]);
    assert_eq!(
        diagnostics.iter().map(|d| d.code).collect::<Vec<_>>(),
        vec![encore_parser::ir::ErrorCode::InvalidResourceBinding],
        "{diagnostics:#?}"
    );
}

/// ClickHouse names are unique among ClickHouse databases alone: one may
/// share a Postgres database's name, but not another ClickHouse one's.
#[test]
fn clickhouse_database_names_are_their_own() {
    let src = r#"package app

import (
	"sdk.encore.dev/v2/storage/clickhouse"
	"sdk.encore.dev/v2/storage/postgres"
)

var Orders = postgres.NewDatabase("orders", postgres.DatabaseConfig{})

var OrderEvents = clickhouse.NewDatabase("orders", clickhouse.DatabaseConfig{})

var Again = clickhouse.NewDatabase("orders", clickhouse.DatabaseConfig{})

var Reserved = clickhouse.NewDatabase("encore_events", clickhouse.DatabaseConfig{})
"#;
    let (metadata, diagnostics) = parse_app(vec![FileInput::go("app.go", src)]);
    assert_eq!(metadata.resources.len(), 4, "{metadata:#?}");
    use encore_parser::ir::ErrorCode::{DuplicateResource, InvalidResourceName};
    assert_eq!(diagnostics.len(), 2, "{diagnostics:#?}");
    let message = |code| {
        diagnostics
            .iter()
            .find(|d| d.code == code)
            .map(|d| d.message.as_str())
            .unwrap_or_else(|| panic!("no {code:?}: {diagnostics:#?}"))
    };
    let duplicate = message(DuplicateResource);
    assert!(
        duplicate.contains("ClickHouse database \"orders\" is already defined")
            && duplicate.contains("clickhouse.Named(\"orders\")"),
        "{duplicate}"
    );
    let invalid = message(InvalidResourceName);
    assert!(
        invalid.contains("invalid ClickHouse database name 'encore_events'"),
        "{invalid}"
    );
}

#[test]
fn databases_reject_unreadable_configs_and_migrations() {
    use encore_parser::ir::ErrorCode::*;
    for pkg in ["postgres", "clickhouse"] {
        for (config, code, value) in [
            ("cfg".to_string(), InvalidConstructorArguments, "cfg"),
            (
                format!("{pkg}.DatabaseConfig{{Migrations: dir}}"),
                InvalidFieldValue,
                "dir",
            ),
            (
                format!("{pkg}.DatabaseConfig{{dir, nil}}"),
                InvalidFieldValue,
                "dir",
            ),
        ] {
            let src = format!(
                r#"package app
import "sdk.encore.dev/v2/storage/{pkg}"
const dir = "migrations"
var cfg = {pkg}.DatabaseConfig{{Migrations: "migrations", Tags: map[string]string{{"data": "pci"}}}}
var DB = {pkg}.NewDatabase("db", {config})
"#
            );
            let (metadata, diagnostics) = parse_app(vec![FileInput::go("app.go", &src)]);
            assert!(metadata.resources.is_empty(), "{src}");
            assert_eq!(diagnostics.len(), 1, "{src}: {diagnostics:#?}");
            assert_eq!(diagnostics[0].code, code);
            let range = diagnostics[0].range.unwrap();
            assert_eq!(&src[range.lo as usize..range.hi as usize], value);
        }
    }
}

#[test]
fn unkeyed_options_are_read_in_sdk_order() {
    let root = app_root("migrations");
    let src = r#"package app
import (
    "time"
    "sdk.encore.dev/v2/pubsub"
    "sdk.encore.dev/v2/storage/postgres"
    "sdk.encore.dev/v2/storage/clickhouse"
    "sdk.encore.dev/v2/storage/redis"
)
var DB = postgres.NewDatabase("db", postgres.DatabaseConfig{"migrations", map[string]string{"data":"pci"}})
var Logs = clickhouse.NewDatabase("logs", clickhouse.DatabaseConfig{"migrations", nil})
var Cache = redis.NewDatabase("cache", redis.DatabaseConfig{true, nil})
var Orders = pubsub.NewTopic[string]("orders", pubsub.TopicConfig{true, nil})
var Sub = pubsub.NewSubscription(Orders, "sub", pubsub.SubscriptionConfig[string]{
    handle, time.Minute, 24*time.Hour, time.Second, 5*time.Minute, 8, 3, "", "", nil,
})
"#;
    let path = root.path().join("app.go");
    let (metadata, diagnostics) = parse_app(vec![FileInput::go(path.to_string_lossy(), src)]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    assert_eq!(metadata.resources.len(), 5);
    for r in metadata.resources {
        match r.resource {
            Resource::SqlDatabase(db) => {
                assert_eq!(db.migrations_path.as_deref(), Some("migrations"));
                assert_eq!(db.tags["data"], "pci");
            }
            Resource::ClickHouseDatabase(db) => {
                assert_eq!(db.migrations_path.as_deref(), Some("migrations"))
            }
            Resource::RedisDatabase(db) => assert!(db.persistent),
            Resource::PubSubTopic(t) => assert_eq!(
                t.delivery_guarantee,
                encore_parser::ir::DeliveryGuarantee::ExactlyOnce
            ),
            Resource::PubSubSubscription(s) => {
                assert_eq!(s.ack_deadline_ms, 60_000);
                assert_eq!(s.message_retention_ms, 86_400_000);
                assert_eq!(s.min_retry_backoff_ms, 1000);
                assert_eq!(s.max_retry_backoff_ms, 300_000);
                assert_eq!(s.max_attempts, 8);
                assert_eq!(s.max_concurrency, Some(3));
                assert_eq!((s.filter, s.worker), (None, None));
            }
            other => panic!("{other:?}"),
        }
    }
}
