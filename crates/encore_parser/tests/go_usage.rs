//! Go resource usage (ADR 0004): every reference to a Bind resolves to the
//! resource it names and the operations it performs, attributed to the
//! service whose directory holds it — or is rejected with a diagnostic.
//!
//! References are resolved through the Go semantic layer; permission types are
//! read from the Infra SDK's own declarations, so the workspace here carries
//! the repo's Go SDK the way a session carries the installed one.

use std::collections::BTreeMap;
use std::path::Path;

use salsa::Setter;

use encore_parser::go_workspace::{GoMirror, golist_facts};
use encore_parser::ir::{Diagnostic, ErrorCode, Operation, Resource, ResourceKind, ServiceUsage};
use encore_parser::queries::{self, FileRole, SourceFile, Workspace};
use encore_parser::testing::executed_queries;
use encore_parser::usage::{app_usage, usage_records};
use encore_parser::{Database, app_metadata_to_proto, metapb};

use Operation::*;

/// A Go app at `/app`: `files` as (path under /app, contents), plus a go.mod.
/// Paths ending in `encore.service.json` are service configs, and those ending
/// in `encore.app.json` the app manifest.
struct App {
    db: Database,
    ws: Workspace,
    mirror: GoMirror,
    files: BTreeMap<String, SourceFile>,
}

impl App {
    fn new(files: &[(&str, &str)]) -> App {
        // Permission types are the SDK's declarations: point the toolchain at
        // the repo's copy.
        // SAFETY: each test sets the same value before it parses; another test's
        // thread may read the environment meanwhile, as it could before edition 2024.
        unsafe {
            std::env::set_var(
                "ENCORE_SDK_PATH",
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sdk/go"),
            );
        }
        let mut db = Database::with_event_log();
        let mut all = vec![("go.mod", "module example.com/app\n\ngo 1.22\n")];
        all.extend_from_slice(files);
        let mut by_path = BTreeMap::new();
        let inputs: Vec<SourceFile> = all
            .iter()
            .enumerate()
            .map(|(i, (path, text))| {
                let role = if path.ends_with("encore.service.json") {
                    FileRole::EncoreService
                } else if path.ends_with("encore.app.json") {
                    FileRole::AppManifest
                } else if path.ends_with("go.mod") {
                    FileRole::GoMod
                } else {
                    FileRole::Go
                };
                let path = format!("/app/{path}");
                let sf = SourceFile::new(&db, path.clone(), text.to_string(), role, i as u32);
                by_path.insert(path, sf);
                sf
            })
            .collect();
        let mirror = GoMirror::new(&mut db, &inputs, golist_facts::runtime_modules());
        let ws = Workspace::new(&db, inputs, Some(mirror.ws));
        App {
            db,
            ws,
            mirror,
            files: by_path,
        }
    }

    fn usage(&self) -> Vec<ServiceUsage> {
        app_usage(&self.db, self.ws).clone()
    }

    /// `service → resource name → operations`, for compact assertions.
    fn ops(&self) -> BTreeMap<String, BTreeMap<String, Vec<Operation>>> {
        self.usage()
            .into_iter()
            .map(|s| {
                let resources = s
                    .resources
                    .into_iter()
                    .map(|r| (r.resource.name, r.operations))
                    .collect();
                (s.service, resources)
            })
            .collect()
    }

    fn diagnostics(&self) -> Vec<Diagnostic> {
        queries::diagnostics(&self.db, self.ws)
    }

    fn codes(&self) -> Vec<ErrorCode> {
        self.diagnostics().iter().map(|d| d.code).collect()
    }

    fn edit(&mut self, path: &str, text: &str) {
        let path = format!("/app/{path}");
        self.mirror.set_text(&mut self.db, &path, text);
        self.files[&path]
            .set_text(&mut self.db)
            .to(text.to_string());
    }
}

fn service(name: &str) -> String {
    format!(r#"{{ "name": "{name}", "lang": "go" }}"#)
}

/// A bucket declared outside any service, as shared library code may.
const STORAGE: &str = r#"package storage

import "sdk.encore.dev/v2/storage/objects"

var Uploads = objects.NewBucket("uploads", objects.BucketConfig{})
"#;

fn ops<const N: usize>(entries: [(&str, &[Operation]); N]) -> BTreeMap<String, Vec<Operation>> {
    entries
        .into_iter()
        .map(|(name, ops)| (name.to_string(), ops.to_vec()))
        .collect()
}

#[test]
fn method_calls_record_their_operations_for_the_calling_service() {
    let users = service("users");
    let billing = service("billing");
    let app = App::new(&[
        ("storage/storage.go", STORAGE),
        ("users/encore.service.json", &users),
        (
            "users/users.go",
            r#"package users

import (
	"context"

	"example.com/app/storage"
	"sdk.encore.dev/v2/storage/postgres"
)

var DB = postgres.NewDatabase("users", postgres.DatabaseConfig{})

func Save(ctx context.Context) {
	DB.QueryRow(ctx, "select 1")
	storage.Uploads.Upload(ctx, "avatar")
	if storage.Uploads.Exists(ctx, "avatar") {
	}
}
"#,
        ),
        ("billing/encore.service.json", &billing),
        (
            "billing/billing.go",
            r#"package billing

import (
	"context"

	"example.com/app/storage"
)

func Invoice(ctx context.Context) {
	storage.Uploads.Download(ctx, "invoice")
}
"#,
        ),
    ]);

    assert_eq!(app.diagnostics(), Vec::new());
    let got = app.ops();
    assert_eq!(
        got["users"],
        ops([
            ("uploads", &[WriteObject, GetObjectMetadata]),
            ("users", &[DatabaseRead, DatabaseWrite]),
        ])
    );
    assert_eq!(got["billing"], ops([("uploads", &[ReadObjectContents])]));
}

#[test]
fn a_database_connection_string_writes() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/users.go",
            r#"package users

import "sdk.encore.dev/v2/storage/postgres"

var DB = postgres.NewDatabase("users", postgres.DatabaseConfig{})

func Pool() (string, error) {
	return DB.ConnectionString()
}
"#,
        ),
    ]);

    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["users"],
        ops([("users", &[DatabaseRead, DatabaseWrite])])
    );
}

#[test]
fn a_local_that_shadows_a_bind_is_not_a_usage() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/users.go",
            r#"package users

import "sdk.encore.dev/v2/storage/postgres"

var DB = postgres.NewDatabase("users", postgres.DatabaseConfig{})

func Shadow() int {
	DB := 1
	return DB
}
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert!(app.usage().is_empty(), "{:?}", app.usage());
}

#[test]
fn aliasing_passing_and_method_values_are_rejected() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/users.go",
            r#"package users

import "sdk.encore.dev/v2/storage/postgres"

var DB = postgres.NewDatabase("users", postgres.DatabaseConfig{})

var alias = DB

func helper(db *postgres.Database) {}

func Uses() {
	x := DB
	helper(DB)
	query := DB.Query
	_, _ = x, query
}
"#,
        ),
    ]);
    let diags = app.diagnostics();
    let invalid: Vec<&Diagnostic> = diags
        .iter()
        .filter(|d| d.code == ErrorCode::InvalidResourceUsage)
        .collect();
    assert_eq!(invalid.len(), 4, "{diags:#?}");
    assert!(
        invalid
            .iter()
            .any(|d| d.message.contains("`Query` must be called")),
        "{invalid:#?}"
    );
    // Every diagnostic points somewhere.
    assert!(invalid.iter().all(|d| d.range.is_some()));
}

#[test]
fn a_usage_outside_any_service_is_rejected() {
    let app = App::new(&[
        ("storage/storage.go", STORAGE),
        (
            "lib/lib.go",
            r#"package lib

import (
	"context"

	"example.com/app/storage"
)

func Save(ctx context.Context) {
	storage.Uploads.Upload(ctx, "x")
}
"#,
        ),
    ]);
    assert_eq!(app.codes(), vec![ErrorCode::ResourceUsedOutsideService]);
    assert!(app.usage().is_empty());
}

#[test]
fn a_named_bind_uses_the_resource_it_names() {
    let users = service("users");
    let billing = service("billing");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/users.go",
            r#"package users

import "sdk.encore.dev/v2/storage/postgres"

var DB = postgres.NewDatabase("users", postgres.DatabaseConfig{})
"#,
        ),
        ("billing/encore.service.json", &billing),
        (
            "billing/billing.go",
            r#"package billing

import (
	"context"

	"sdk.encore.dev/v2/storage/postgres"
)

var Users = postgres.Named("users")

var Missing = postgres.Named("nope")

func Charge(ctx context.Context) {
	Users.Exec(ctx, "update users set paid = true")
}
"#,
        ),
    ]);
    assert_eq!(
        app.ops()["billing"],
        ops([("users", &[DatabaseRead, DatabaseWrite])])
    );
    let diags = app.diagnostics();
    assert_eq!(
        app.codes(),
        vec![ErrorCode::UnknownNamedResource],
        "{diags:#?}"
    );
    assert!(diags[0].message.contains("\"nope\""), "{diags:#?}");
}

#[test]
fn references_record_the_permissions_they_ask_for() {
    let users = service("users");
    let app = App::new(&[
        ("storage/storage.go", STORAGE),
        ("users/encore.service.json", &users),
        (
            "users/users.go",
            r#"package users

import (
	"example.com/app/storage"
	"sdk.encore.dev/v2/pubsub"
	"sdk.encore.dev/v2/storage/objects"
)

type Event struct{}

var Events = pubsub.NewTopic[*Event]("events", pubsub.TopicConfig{})

type UploadLister interface {
	objects.Uploader
	objects.Lister
}

func Refs() {
	_ = objects.BucketRef[objects.Downloader](storage.Uploads)
	_ = objects.BucketRef[UploadLister](storage.Uploads)
	_ = pubsub.TopicRef[pubsub.Publisher[*Event]](Events)
}
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["users"],
        ops([
            ("events", &[Publish]),
            ("uploads", &[ListObjects, ReadObjectContents, WriteObject]),
        ])
    );
}

#[test]
fn the_sdks_combined_permission_types_expand_through_their_declarations() {
    let users = service("users");
    let app = App::new(&[
        ("storage/storage.go", STORAGE),
        ("users/encore.service.json", &users),
        (
            "users/users.go",
            r#"package users

import (
	"example.com/app/storage"
	"sdk.encore.dev/v2/storage/objects"
)

func Refs() {
	_ = objects.BucketRef[objects.ReadWriter](storage.Uploads)
}
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    // ReadWriter is whatever the SDK's interface embeds.
    assert_eq!(
        app.ops()["users"],
        ops([(
            "uploads",
            &[
                ListObjects,
                ReadObjectContents,
                WriteObject,
                UpdateObjectMetadata,
                GetObjectMetadata,
                DeleteObject,
                WriteObjectIfMatch,
                DeleteObjectIfMatch,
                SignedUploadUrl,
                SignedDownloadUrl,
            ],
        )])
    );
}

#[test]
fn a_reference_asking_for_something_else_is_rejected() {
    let users = service("users");
    let app = App::new(&[
        ("storage/storage.go", STORAGE),
        ("users/encore.service.json", &users),
        (
            "users/users.go",
            r#"package users

import (
	"example.com/app/storage"
	"sdk.encore.dev/v2/storage/objects"
)

type Custom interface {
	objects.Uploader
	Extra()
}

func Refs() {
	_ = objects.BucketRef[Custom](storage.Uploads)
	_ = objects.BucketRef[string](storage.Uploads)
}
"#,
        ),
    ]);
    assert_eq!(
        app.codes(),
        vec![ErrorCode::InvalidResourceRef, ErrorCode::InvalidResourceRef],
        "{:#?}",
        app.diagnostics()
    );
    assert!(app.usage().is_empty());
}

#[test]
fn a_subscription_receives_for_its_service_and_may_name_its_topic() {
    let users = service("users");
    let mailer = service("mailer");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/users.go",
            r#"package users

import "sdk.encore.dev/v2/pubsub"

type Signup struct{}

var Signups = pubsub.NewTopic[*Signup]("signups", pubsub.TopicConfig{})
"#,
        ),
        ("mailer/encore.service.json", &mailer),
        (
            "mailer/mailer.go",
            r#"package mailer

import (
	"context"

	"example.com/app/users"
	"sdk.encore.dev/v2/pubsub"
)

var _ = pubsub.NewSubscription(users.Signups, "welcome", pubsub.SubscriptionConfig[*users.Signup]{
	Handler: func(ctx context.Context, msg pubsub.Message[*users.Signup]) error { return nil },
})
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(app.ops()["mailer"], ops([("signups.welcome", &[Receive])]));
    assert!(
        !app.ops().contains_key("users"),
        "declaring a topic uses nothing"
    );
}

/// What `encoretest` is handed is the test's to read or override: passing a
/// resource to it grants nothing. Tests are in `_test.go` files, which the
/// parser skips, but a helper shared by a package's tests need not be.
#[test]
fn passing_a_resource_to_encoretest_grants_nothing() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/users.go",
            r#"package users

import (
	"context"

	"sdk.encore.dev/v2/config"
	"sdk.encore.dev/v2/pubsub"
	"sdk.encore.dev/v2/secrets"
)

type Signup struct{}

type Limits struct{ Max int }

var Signups = pubsub.NewTopic[*Signup]("signups", pubsub.TopicConfig{})

var Welcome = pubsub.NewSubscription(Signups, "welcome", pubsub.SubscriptionConfig[*Signup]{
	Handler: func(ctx context.Context, msg pubsub.Message[*Signup]) error { return nil },
})

var APIKey = secrets.New[string]("APIKey")

var limits = config.New[Limits]("limits")
"#,
        ),
        (
            "users/testing.go",
            r#"package users

import (
	"context"
	"testing"

	"sdk.encore.dev/v2/encoretest"
)

func checkSignup(t *testing.T, ctx context.Context) {
	if len(encoretest.Published(ctx, Signups)) != 1 {
		t.Fatal("no signup")
	}
	if _, err := encoretest.Deliver(ctx, Welcome); err != nil {
		t.Fatal(err)
	}
	encoretest.SetSecret(t, APIKey, "for the test")
	encoretest.SetConfig(t, limits, Limits{Max: 1})
}
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["users"],
        ops([("signups.welcome", &[Receive])]),
        "only declaring the subscription uses anything"
    );
}

#[test]
fn a_secret_read_is_recorded_and_its_proto_key_is_the_services() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/users.go",
            r#"package users

import "sdk.encore.dev/v2/secrets"

var APIKey = secrets.New[string]("APIKey")

func Key() string {
	return APIKey.Value()
}
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(app.ops()["users"], ops([("APIKey", &[ReadSecret])]));

    let metadata = queries::app_metadata(&app.db, app.ws);
    let proto = app_metadata_to_proto(
        &metadata,
        usage_records(&app.db, app.ws),
        &[],
        &[],
        &Default::default(),
    );
    let usage = proto.data.resources.unwrap().services["users"]
        .def
        .clone()
        .unwrap()
        .resource_usage
        .unwrap();
    assert_eq!(usage.secrets.len(), 1);
    assert_eq!(usage.secrets[0].secret, "users.APIKey");
}

#[test]
fn records_carry_their_source_span_into_the_proto() {
    let users = service("users");
    let app = App::new(&[
        ("storage/storage.go", STORAGE),
        ("users/encore.service.json", &users),
        (
            "users/users.go",
            "package users\n\nimport (\n\t\"context\"\n\n\t\"example.com/app/storage\"\n)\n\n\
             func Save(ctx context.Context) {\n\tstorage.Uploads.Upload(ctx, \"a\")\n\tstorage.Uploads.Upload(ctx, \"b\")\n}\n",
        ),
    ]);
    let records = usage_records(&app.db, app.ws);
    assert_eq!(records.len(), 2, "one record per usage site: {records:#?}");
    assert_eq!(records[0].resource.kind, ResourceKind::Bucket);
    assert_eq!(
        (
            records[0].location.line_start,
            records[0].location.column_start
        ),
        (10, 2),
        "{records:#?}"
    );

    let metadata = queries::app_metadata(&app.db, app.ws);
    let proto = app_metadata_to_proto(&metadata, records, &[], &[], &Default::default());
    let buckets = proto.data.resources.unwrap().services["users"]
        .def
        .clone()
        .unwrap()
        .resource_usage
        .unwrap()
        .buckets;
    assert_eq!(buckets.len(), 1);
    assert_eq!(buckets[0].bucket, "uploads");
    assert_eq!(buckets[0].records.len(), 2);
    let write = metapb::bucket_usage::Operation::WriteObject as i32;
    assert!(
        buckets[0]
            .records
            .iter()
            .all(|r| r.operations == vec![write])
    );

    let index = proto.repo.source_index.expect("spans are interned");
    let span = &index.spans[buckets[0].records[1].recorded_at.unwrap().span_idx as usize];
    assert_eq!((span.line_start, span.column_start), (11, Some(2)));
    assert_eq!(
        encore_parser::source_index::resolve(
            &index,
            &encore_lib::sourcepb::PathRef {
                path_idx: span.path_idx
            }
        ),
        Some("/app/users/users.go".into())
    );
}

#[test]
fn edits_that_leave_usages_alone_do_not_re_derive_permissions() {
    let users = service("users");
    let billing = service("billing");
    let users_src = "package users\n\nimport (\n\t\"context\"\n\n\t\"example.com/app/storage\"\n)\n\n\
                     func Save(ctx context.Context) {\n\tstorage.Uploads.Upload(ctx, \"a\")\n}\n";
    let mut app = App::new(&[
        ("storage/storage.go", STORAGE),
        ("users/encore.service.json", &users),
        ("users/users.go", users_src),
        ("billing/encore.service.json", &billing),
        (
            "billing/billing.go",
            "package billing\n\nimport (\n\t\"context\"\n\n\t\"example.com/app/storage\"\n)\n\n\
             func Invoice(ctx context.Context) {\n\tstorage.Uploads.Download(ctx, \"i\")\n}\n",
        ),
    ]);
    let _ = app.usage();
    let _ = usage_records(&app.db, app.ws);
    app.db.take_events();

    // A blank line above the usage: it moves, but does the same thing.
    app.edit(
        "users/users.go",
        &users_src.replace("func Save", "\nfunc Save"),
    );
    let before = app.ops();
    let records = usage_records(&app.db, app.ws).clone();
    let ran = executed_queries(&app.db, &app.db.take_events());
    // The edited file's uses are re-resolved (the walk reads positions) but
    // come out equal, so nothing classifies them again; only the positioned
    // records follow the move.
    let count = |name: &str| ran.iter().filter(|q| *q == name).count();
    assert_eq!(count("go_resolved_uses"), 1, "{ran:?}");
    assert_eq!(count("file_usages"), 0, "{ran:?}");
    assert_eq!(count("app_usage"), 0, "{ran:?}");
    assert_eq!(count("usage_records"), 1, "{ran:?}");
    assert_eq!(
        records[0].location.line_start, 11,
        "the record moved with it"
    );

    // A new operation does re-derive, for the edited service alone.
    app.edit(
        "users/users.go",
        &users_src.replace(
            "Upload(ctx, \"a\")",
            "Upload(ctx, \"a\")\n\tstorage.Uploads.Remove(ctx, \"a\")",
        ),
    );
    let after = app.ops();
    assert_eq!(after["billing"], before["billing"]);
    assert_eq!(
        after["users"],
        ops([("uploads", &[WriteObject, DeleteObject])])
    );
}

/// The topic the metadata names for the subscription `name`.
fn subscription_topic(app: &App, name: &str) -> Option<String> {
    queries::app_metadata(&app.db, app.ws)
        .resources
        .iter()
        .find_map(|r| match &r.resource {
            Resource::PubSubSubscription(sub) if sub.name == name => sub.topic.clone(),
            _ => None,
        })
}

#[test]
fn a_named_topic_is_published_to_and_subscribed_to_by_its_name() {
    let users = service("users");
    let mailer = service("mailer");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/users.go",
            r#"package users

import "sdk.encore.dev/v2/pubsub"

type Signup struct{}

var Signups = pubsub.NewTopic[*Signup]("signups", pubsub.TopicConfig{})
"#,
        ),
        ("mailer/encore.service.json", &mailer),
        (
            "mailer/mailer.go",
            r#"package mailer

import (
	"context"

	"sdk.encore.dev/v2/pubsub"
)

type Signup struct{ UserID string }

var NewUsers = pubsub.Named[*Signup]("signups")

var _ = pubsub.NewSubscription(NewUsers, "welcome", pubsub.SubscriptionConfig[*Signup]{
	Handler: func(ctx context.Context, msg pubsub.Message[*Signup]) error { return nil },
})

func Resend(ctx context.Context) {
	NewUsers.Publish(ctx, &Signup{})
}
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["mailer"],
        ops([("signups", &[Publish]), ("signups.welcome", &[Receive])])
    );
    assert_eq!(
        subscription_topic(&app, "welcome"),
        Some("signups".to_string())
    );
}

/// Metrics a library declares, shared and global.
const TELEMETRY: &str = r#"package telemetry

import "sdk.encore.dev/v2/metrics"

var Signups = metrics.NewCounter[uint64]("signups", metrics.CounterConfig{Scope: metrics.Shared})

var Requests = metrics.NewCounter[uint64]("requests", metrics.CounterConfig{Scope: metrics.Global})
"#;

#[test]
fn recording_to_a_shared_metric_is_recorded() {
    let users = service("users");
    let billing = service("billing");
    let app = App::new(&[
        ("telemetry/telemetry.go", TELEMETRY),
        ("users/encore.service.json", &users),
        (
            "users/users.go",
            r#"package users

import (
	"context"

	"example.com/app/telemetry"
	"sdk.encore.dev/v2/metrics"
)

type Plan struct{ Paid bool }

var logins = metrics.NewCounter[uint64]("logins", metrics.CounterConfig{})
var online = metrics.NewUpDownCounter[int64]("online", metrics.UpDownCounterConfig{})
var byPlan = metrics.NewCounterGroup[Plan, uint64]("logins_by_plan", metrics.CounterConfig{})
var latency = metrics.NewHistogram("login_latency", metrics.HistogramConfig{})
var pool = metrics.NewGauge[int64]("pool", metrics.GaugeConfig{})

func Login(ctx context.Context) {
	logins.Increment(ctx)
	byPlan.With(Plan{Paid: true}).Add(ctx, 1)
	latency.Record(ctx, 0.2)
	online.Decrement(ctx)
	pool.Set(ctx, 3)
	telemetry.Signups.Increment(ctx)
	telemetry.Requests.Add(ctx, 2)
}
"#,
        ),
        ("billing/encore.service.json", &billing),
        (
            "billing/billing.go",
            r#"package billing

import (
	"context"

	"example.com/app/telemetry"
)

func Invoice(ctx context.Context) {
	telemetry.Signups.Add(ctx, 1)
}
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    let got = app.ops();
    assert_eq!(
        got["users"],
        ops([
            ("login_latency", &[RecordMetric]),
            ("logins", &[RecordMetric]),
            ("logins_by_plan", &[RecordMetric]),
            ("online", &[RecordMetric]),
            ("pool", &[RecordMetric]),
            ("requests", &[RecordMetric]),
            ("signups", &[RecordMetric]),
        ])
    );
    assert_eq!(got["billing"], ops([("signups", &[RecordMetric])]));
}

#[test]
fn a_service_metric_is_recorded_to_only_by_its_service() {
    let users = service("users");
    let billing = service("billing");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/users.go",
            r#"package users

import "sdk.encore.dev/v2/metrics"

var Logins = metrics.NewCounter[uint64]("logins", metrics.CounterConfig{})
"#,
        ),
        ("billing/encore.service.json", &billing),
        (
            "billing/billing.go",
            r#"package billing

import (
	"context"

	"example.com/app/users"
)

func Invoice(ctx context.Context) {
	users.Logins.Increment(ctx)
}
"#,
        ),
    ]);
    assert_eq!(app.codes(), [ErrorCode::InvalidResourceUsage]);
}

/// A metric handed to other code by `Ref()` is recorded to by the service
/// that takes the reference; handing on the Bind itself is rejected.
#[test]
fn a_metric_ref_is_recorded_to_by_the_service_taking_it() {
    let users = service("users");
    let app = App::new(&[
        ("telemetry/telemetry.go", TELEMETRY),
        ("users/encore.service.json", &users),
        (
            "users/users.go",
            r#"package users

import (
	"context"

	"example.com/app/telemetry"
	"sdk.encore.dev/v2/metrics"
)

type Plan struct{ Paid bool }

var logins = metrics.NewCounter[uint64]("logins", metrics.CounterConfig{})
var byPlan = metrics.NewCounterGroup[Plan, uint64]("logins_by_plan", metrics.CounterConfig{})

func count(ctx context.Context, c *metrics.Counter[uint64]) { c.Increment(ctx) }

func countPlan(ctx context.Context, g *metrics.CounterGroup[Plan, uint64]) {
	g.With(Plan{}).Increment(ctx)
}

func Login(ctx context.Context) {
	count(ctx, logins.Ref())
	countPlan(ctx, byPlan.Ref())
	count(ctx, telemetry.Signups.Ref())
}

func Passed(ctx context.Context) {
	count(ctx, telemetry.Requests)
}
"#,
        ),
    ]);
    assert_eq!(app.codes(), [ErrorCode::InvalidResourceUsage]);
    assert_eq!(
        app.ops()["users"],
        ops([
            ("logins", &[RecordMetric]),
            ("logins_by_plan", &[RecordMetric]),
            ("signups", &[RecordMetric]),
        ])
    );
}

/// A service binds a shared or global metric declared elsewhere by name; its
/// recordings are its own.
#[test]
fn a_named_metric_is_recorded_to_by_the_binding_service() {
    let users = service("users");
    let payments = service("payments");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/users.go",
            r#"package users

import "sdk.encore.dev/v2/metrics"

type Served struct {
	Source string
}

var logins = metrics.NewCounter[uint64]("logins", metrics.CounterConfig{})
var served = metrics.NewCounterGroup[Served, uint64]("served", metrics.CounterConfig{Scope: metrics.Shared})
"#,
        ),
        ("payments/encore.service.json", &payments),
        (
            "payments/payments.go",
            r#"package payments

import (
	"context"

	"sdk.encore.dev/v2/metrics"
)

type Served struct {
	Source string
}

type Tier struct {
	Tier string
}

var served = metrics.NamedCounterGroup[Served, uint64]("served")
var wrongKind = metrics.NamedHistogram("served")
var wrongLabels = metrics.NamedCounterGroup[Tier, uint64]("served")
var own = metrics.NamedCounter[uint64]("logins")

func Pay(ctx context.Context) {
	served.With(Served{Source: "card"}).Increment(ctx)
}
"#,
        ),
    ]);
    let mut found: Vec<(ErrorCode, String)> = app
        .diagnostics()
        .into_iter()
        .map(|d| (d.code, d.message))
        .collect();
    found.sort_by(|a, b| a.1.cmp(&b.1));
    use ErrorCode::*;
    assert_eq!(
        found,
        [
            (
                UnknownNamedResource,
                "metric \"logins\" belongs to service \"users\"; `named` can only bind shared \
                 or global metrics"
                    .to_string()
            ),
            (
                UnknownNamedResource,
                "metric \"served\" is bound by name as a histogram, but was declared as a shared \
                 counter group"
                    .to_string()
            ),
            (
                UnknownNamedResource,
                "metric \"served\" is bound by name with labels [tier], but was declared with \
                 [source]"
                    .to_string()
            ),
        ]
    );
    assert_eq!(app.ops()["payments"], ops([("served", &[RecordMetric])]));
}

/// A `named` Bind's label type is held to what a declaration's is.
#[test]
fn a_named_metrics_label_type_is_validated() {
    let users = service("users");
    let payments = service("payments");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/users.go",
            r#"package users

import "sdk.encore.dev/v2/metrics"

type Served struct {
	Source string
}

var served = metrics.NewCounterGroup[Served, uint64]("served", metrics.CounterConfig{Scope: metrics.Shared})
"#,
        ),
        ("payments/encore.service.json", &payments),
        (
            "payments/payments.go",
            r#"package payments

import "sdk.encore.dev/v2/metrics"

type Bad struct {
	Ratio float64
}

var served = metrics.NamedCounterGroup[Bad, uint64]("served")
"#,
        ),
    ]);
    let found: Vec<(ErrorCode, String)> = app
        .diagnostics()
        .into_iter()
        .map(|d| (d.code, d.message))
        .collect();
    assert_eq!(
        found,
        [(
            ErrorCode::InvalidConstructorArguments,
            "the label type of metric \"served\" must be a struct whose fields are strings, \
             bools and integers: label `Ratio` of `Bad` is not a string, a bool or an integer"
                .to_string()
        )]
    );
}

#[test]
fn a_redis_command_records_its_family_and_a_handle_its_access() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/users.go",
            r#"package users

import (
	"context"

	"sdk.encore.dev/v2/storage/redis"
)

var Sessions = redis.NewDatabase("sessions", redis.DatabaseConfig{})

var Cache = redis.NewDatabase("cache", redis.DatabaseConfig{})

func nameOf(ctx context.Context, db redis.ReadOnlyDatabaseRef) (string, error) {
	return db.String.Get(ctx, "name").Text()
}

func Touch(ctx context.Context) {
	Sessions.String.Incr(ctx, "visits", 1)
	_ = Sessions.Hash.Hget(ctx, "user:1", "name")
	for range Sessions.Generic.Scan(ctx, redis.ScanOptions{}) {
	}
	Sessions.Commands.List.Llen(ctx, "queue")
	nameOf(ctx, Cache.Read())
}
"#,
        ),
    ]);

    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["users"],
        ops([
            ("cache", &[RedisRead]),
            (
                "sessions",
                &[
                    RedisGenericRead,
                    RedisStringWrite,
                    RedisHashRead,
                    RedisListRead
                ]
            ),
        ])
    );
}

#[test]
fn a_redis_command_family_passed_on_or_unknown_is_rejected() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/users.go",
            r#"package users

import (
	"context"

	"sdk.encore.dev/v2/storage/redis"
)

var Sessions = redis.NewDatabase("sessions", redis.DatabaseConfig{})

func Uses(ctx context.Context) {
	strings := Sessions.String
	_ = strings.Get(ctx, "name")
	Sessions.String.Frobnicate(ctx)
}
"#,
        ),
    ]);
    let diags = app.diagnostics();
    let messages: Vec<&str> = diags
        .iter()
        .filter(|d| d.code == ErrorCode::InvalidResourceUsage)
        .map(|d| d.message.as_str())
        .collect();
    assert_eq!(messages.len(), 2, "{diags:#?}");
    assert!(
        messages
            .iter()
            .any(|m| m.contains("directly on `String`") && m.contains("`DB.Write()`")),
        "{messages:#?}"
    );
    assert!(
        messages.iter().any(|m| m.contains("`Frobnicate`")),
        "{messages:#?}"
    );
}

#[test]
fn a_database_handle_grants_its_privileges() {
    let reports = service("reports");
    let admin = service("admin");
    let app = App::new(&[
        (
            "store/store.go",
            r#"package store

import "sdk.encore.dev/v2/storage/postgres"

var Orders = postgres.NewDatabase("orders", postgres.DatabaseConfig{})
"#,
        ),
        ("reports/encore.service.json", &reports),
        (
            "reports/reports.go",
            r#"package reports

import (
	"context"

	"example.com/app/store"
	"sdk.encore.dev/v2/storage/postgres"
)

// count runs on whatever handle it is given; what it does is not seen.
func count(ctx context.Context, db postgres.Queryable) (n int64, err error) {
	err = db.QueryRow(ctx, "SELECT count(*) FROM orders").Scan(&n)
	return n, err
}

func Report(ctx context.Context) {
	count(ctx, store.Orders.Read())
	count(ctx, store.Orders.ReadPrimary())
}
"#,
        ),
        ("admin/encore.service.json", &admin),
        (
            "admin/admin.go",
            r#"package admin

import (
	"context"

	"example.com/app/store"
)

var migrator = store.Orders.Admin()

func Migrate(ctx context.Context) {
	migrator.Exec(ctx, "ALTER TABLE orders ADD COLUMN note text")
}
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    let got = app.ops();
    assert_eq!(got["reports"], ops([("orders", &[DatabaseRead])]));
    assert_eq!(
        got["admin"],
        ops([("orders", &[DatabaseRead, DatabaseWrite, DatabaseAdmin])])
    );
}

#[test]
fn reading_a_global_secret_is_not_a_usage_in_the_metadata() {
    let users = service("users");
    let app = App::new(&[
        (
            "keys/keys.go",
            r#"package keys

import "sdk.encore.dev/v2/secrets"

var Signing = secrets.New[string]("SigningKey", secrets.Config{Scope: secrets.Shared})

var Telemetry = secrets.New[string]("TelemetryKey", secrets.Config{Scope: secrets.Global})
"#,
        ),
        ("users/encore.service.json", &users),
        (
            "users/users.go",
            r#"package users

import "example.com/app/keys"

func Sign() {
	keys.Signing.Value()
	keys.Telemetry.Value()
}
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["users"],
        ops([
            ("SigningKey", &[ReadSecret]),
            ("TelemetryKey", &[ReadSecret])
        ])
    );

    // In the metadata, a global secret's reads are not usages: every service
    // has it.
    let metadata = queries::app_metadata(&app.db, app.ws);
    let proto = app_metadata_to_proto(
        &metadata,
        usage_records(&app.db, app.ws),
        &[],
        &[],
        &Default::default(),
    );
    let recorded: Vec<String> = proto.data.resources.unwrap().services["users"]
        .def
        .clone()
        .unwrap()
        .resource_usage
        .unwrap()
        .secrets
        .into_iter()
        .map(|usage| usage.secret)
        .collect();
    assert_eq!(recorded, ["SigningKey"]);
}

#[test]
fn an_ordered_topic_is_published_to_directly_by_name_and_through_references() {
    let orders = service("orders");
    let billing = service("billing");
    let app = App::new(&[
        ("orders/encore.service.json", &orders),
        (
            "orders/orders.go",
            r#"package orders

import (
	"context"

	"sdk.encore.dev/v2/pubsub"
)

type Change struct{ OrderID string }

var Changes = pubsub.NewOrderedTopic[*Change]("changes", pubsub.TopicConfig{ExactlyOnce: true})

var publisher = pubsub.OrderedTopicRef[pubsub.OrderedPublisher[*Change]](Changes)

func Record(ctx context.Context, c *Change) {
	Changes.Publish(ctx, c, c.OrderID, pubsub.Attributes{"source": "orders"})
	publisher.Publish(ctx, c, c.OrderID)
}
"#,
        ),
        ("billing/encore.service.json", &billing),
        (
            "billing/billing.go",
            r#"package billing

import (
	"context"

	"sdk.encore.dev/v2/pubsub"
)

type Change struct{ OrderID string }

var Changes = pubsub.NamedOrdered[*Change]("changes")

var _ = pubsub.NewSubscription(Changes, "invoice", pubsub.SubscriptionConfig[*Change]{
	Handler: invoice,
})

func invoice(ctx context.Context, msg pubsub.Message[*Change]) error { return nil }

func Refund(ctx context.Context, c *Change) {
	Changes.Publish(ctx, c, c.OrderID)
}
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    let got = app.ops();
    assert_eq!(got["orders"], ops([("changes", &[Publish])]));
    assert_eq!(
        got["billing"],
        ops([("changes", &[Publish]), ("changes.invoice", &[Receive])])
    );
}

#[test]
fn publishing_a_batch_publishes_directly_and_through_references() {
    let orders = service("orders");
    let billing = service("billing");
    let app = App::new(&[
        ("orders/encore.service.json", &orders),
        (
            "orders/orders.go",
            r#"package orders

import (
	"context"

	"sdk.encore.dev/v2/pubsub"
)

type Event struct{ OrderID string }

var Events = pubsub.NewTopic[*Event]("events", pubsub.TopicConfig{})

var Changes = pubsub.NewOrderedTopic[*Event]("changes", pubsub.TopicConfig{})

func Record(ctx context.Context, e *Event) {
	Events.PublishBatch(ctx, []pubsub.BatchMessage[*Event]{{Data: e}})
	Changes.PublishBatch(ctx, []pubsub.OrderedBatchMessage[*Event]{{Data: e, OrderingKey: e.OrderID}})
}
"#,
        ),
        ("billing/encore.service.json", &billing),
        (
            "billing/billing.go",
            r#"package billing

import (
	"context"

	"sdk.encore.dev/v2/pubsub"
)

type Event struct{ OrderID string }

var Events = pubsub.Named[*Event]("events")

var publisher = pubsub.TopicRef[pubsub.Publisher[*Event]](Events)

func Refund(ctx context.Context, e *Event) {
	publisher.PublishBatch(ctx, []pubsub.BatchMessage[*Event]{{Data: e}})
}
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    let got = app.ops();
    assert_eq!(
        got["orders"],
        ops([("changes", &[Publish]), ("events", &[Publish])])
    );
    assert_eq!(got["billing"], ops([("events", &[Publish])]));
}

#[test]
fn only_a_public_bucket_gives_public_urls() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/users.go",
            r#"package users

import "sdk.encore.dev/v2/storage/objects"

var Avatars = objects.NewBucket("avatars", objects.BucketConfig{Public: true})

var Invoices = objects.NewBucket("invoices", objects.BucketConfig{})

var invoiceLinks = objects.BucketRef[objects.PublicURLer](Invoices)

func Links() {
	_ = Avatars.PublicURL("me.png")
	_ = Invoices.PublicURL("2026-10.pdf")
}
"#,
        ),
    ]);
    let diags = app.diagnostics();
    let messages: Vec<&str> = diags
        .iter()
        .filter(|d| d.code == ErrorCode::InvalidResourceUsage)
        .map(|d| d.message.as_str())
        .collect();
    assert_eq!(messages.len(), 2, "{diags:#?}");
    assert!(
        messages
            .iter()
            .all(|m| m.contains("bucket \"invoices\" is not public")),
        "{messages:#?}"
    );
}

#[test]
fn a_service_that_is_looked_up_is_a_dependency() {
    let app = App::new(&[
        ("users/encore.service.json", &service("users")),
        ("billing/encore.service.json", &service("billing")),
        ("orders/encore.service.json", &service("orders")),
        (
            "users/users.go",
            r#"package users

import "sdk.encore.dev/v2/env"

func billing() string {
	return env.Service("billing").URL.String()
}

// What the lookup returns is a value like any other.
func orders() *env.ServiceMeta {
	svc := env.Service("orders")
	return svc
}

// Reaching itself depends on nothing.
func own() string {
	u := env.Service("users").URL
	return u.String()
}
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    let users = app
        .usage()
        .into_iter()
        .find(|u| u.service == "users")
        .expect("users' usage");
    use encore_parser::ir::{ServiceOperation, ServiceUse};
    assert_eq!(
        users.services,
        ["billing", "orders"].map(|service| ServiceUse {
            service: service.to_string(),
            operations: vec![ServiceOperation::BaseUrl],
        })
    );
}

/// A local function named like the SDK's is not a lookup.
#[test]
fn a_local_function_named_service_is_no_lookup() {
    let app = App::new(&[
        ("users/encore.service.json", &service("users")),
        (
            "users/users.go",
            r#"package users

import "sdk.encore.dev/v2/env"

type finder struct{}

func (finder) Service(name string) string { return name }

func Service(name string) string { return name }

func lookups() (string, string, string) {
	var env finder
	return Service("billing"), env.Service("billing"), ""
}

func appID() string { return env.AppMeta().AppID }
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    let users = app.usage().into_iter().find(|u| u.service == "users");
    assert!(
        users.as_ref().is_none_or(|u| u.services.is_empty()),
        "{users:#?}"
    );
}

#[test]
fn a_service_a_client_is_made_for_is_a_dependency() {
    let app = App::new(&[
        ("users/encore.service.json", &service("users")),
        ("billing/encore.service.json", &service("billing")),
        ("orders/encore.service.json", &service("orders")),
        (
            "users/users.go",
            r#"package users

import svc "sdk.encore.dev/v2/clients"

var billing = svc.NewServiceClient("billing")

func orders() *svc.ServiceClient {
	return svc.NewServiceClient("orders")
}
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    let users = app
        .usage()
        .into_iter()
        .find(|u| u.service == "users")
        .expect("users' usage");
    use encore_parser::ir::{ServiceOperation, ServiceUse};
    assert_eq!(
        users.services,
        ["billing", "orders"].map(|service| ServiceUse {
            service: service.to_string(),
            operations: vec![ServiceOperation::BaseUrl],
        })
    );
}

#[test]
fn clients_encore_cannot_read_are_reported() {
    let app = App::new(&[
        ("users/encore.service.json", &service("users")),
        (
            "users/users.go",
            r#"package users

import "sdk.encore.dev/v2/clients"

var name = "billing"

var notLiteral = clients.NewServiceClient(name)

var stored = clients.NewServiceClient
"#,
        ),
    ]);
    let got: Vec<(ErrorCode, String)> = app
        .diagnostics()
        .into_iter()
        .map(|d| (d.code, d.message))
        .collect();
    assert_eq!(
        got,
        [
            (
                ErrorCode::InvalidServiceRef,
                "`clients.NewServiceClient` takes the service's name as a string literal: Encore \
                 reads which service is reached from the call"
                    .to_string()
            ),
            (
                ErrorCode::InvalidServiceRef,
                "`clients.NewServiceClient` must be called directly, with the service's name: Encore \
                 reads which service is reached from the call, so it cannot be stored or passed \
                 around"
                    .to_string()
            ),
        ]
    );
}

#[test]
fn base_url_lookups_encore_cannot_read_are_reported() {
    let app = App::new(&[
        ("users/encore.service.json", &service("users")),
        (
            "users/users.go",
            r#"package users

import (
	"sdk.encore.dev/v2/env"
)

var name = "billing"

func notLiteral() string { return env.Service(name).Name }

func stored() func(string) *env.ServiceMeta { return env.Service }

func unknown() string { return env.Service("nope").Name }
"#,
        ),
    ]);
    let got: Vec<(ErrorCode, String)> = app
        .diagnostics()
        .into_iter()
        .map(|d| (d.code, d.message))
        .collect();
    assert_eq!(got.len(), 3, "{got:#?}");
    assert!(
        got.iter()
            .any(|(c, m)| *c == ErrorCode::InvalidServiceRef && m.contains("string literal")),
        "{got:#?}"
    );
    assert!(
        got.iter()
            .any(|(c, m)| *c == ErrorCode::InvalidServiceRef && m.contains("called directly")),
        "{got:#?}"
    );
    assert!(
        got.iter()
            .any(|(c, m)| *c == ErrorCode::UnknownDependency
                && m.contains("no service named \"nope\"")),
        "{got:#?}"
    );
}

/// A command the app names itself is granted what Redis says of it, read from
/// its name, which must be a string literal.
#[test]
fn a_raw_redis_command_is_granted_what_its_name_says() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/users.go",
            r#"package users

import (
	"context"

	"sdk.encore.dev/v2/storage/redis"
)

var Hot = redis.NewDatabase("hot", redis.DatabaseConfig{})

var Visits = redis.NewDatabase("visits", redis.DatabaseConfig{})

func Use(ctx context.Context, name string) {
	Hot.Command("OBJECT").Arg("FREQ").Key("k").Invoke(ctx)
	Visits.Command("PFCOUNT").Key("day").Invoke(ctx)
	Hot.Command("MULTI").Invoke(ctx)
	Hot.Command(name).Invoke(ctx)
}
"#,
        ),
    ]);
    let diags = app.diagnostics();
    let messages: Vec<&str> = diags.iter().map(|d| d.message.as_str()).collect();
    assert_eq!(messages.len(), 2, "{diags:#?}");
    assert!(
        messages[0].contains("`MULTI` cannot be sent"),
        "{messages:#?}"
    );
    assert!(messages[1].contains("string literal"), "{messages:#?}");
    assert_eq!(
        app.ops()["users"],
        ops([
            ("hot", &[RedisGenericRead]),
            ("visits", &[RedisHyperLogLogRead]),
        ])
    );
}

#[test]
fn the_new_bucket_methods_record_their_operations() {
    let users = service("users");
    let app = App::new(&[
        ("storage/storage.go", STORAGE),
        ("users/encore.service.json", &users),
        (
            "users/users.go",
            r#"package users

import (
	"context"
	"time"

	"example.com/app/storage"
	"sdk.encore.dev/v2/storage/objects"
)

func Run(ctx context.Context) {
	for range storage.Uploads.ListVersions(ctx, &objects.Query{}) {
	}
	storage.Uploads.UpdateAttrs(ctx, "a", objects.UpdateAttrs{})
	storage.Uploads.ExtendRetention(ctx, "a", time.Now())
}
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["users"],
        ops([("uploads", &[ListObjects, UpdateObjectMetadata])])
    );
}

#[test]
fn attrs_updater_references_grant_their_operations() {
    let users = service("users");
    let app = App::new(&[
        ("storage/storage.go", STORAGE),
        ("users/encore.service.json", &users),
        (
            "users/users.go",
            r#"package users

import (
	"example.com/app/storage"
	"sdk.encore.dev/v2/storage/objects"
)

func Refs() {
	_ = objects.BucketRef[objects.AttrsUpdater](storage.Uploads)
}
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["users"],
        ops([("uploads", &[UpdateObjectMetadata])])
    );
}

#[test]
fn if_match_methods_record_their_own_operations() {
    let users = service("users");
    let app = App::new(&[
        ("storage/storage.go", STORAGE),
        ("users/encore.service.json", &users),
        (
            "users/users.go",
            r#"package users

import (
	"context"

	"example.com/app/storage"
	"sdk.encore.dev/v2/storage/objects"
)

func Run(ctx context.Context, attrs *objects.ObjectAttrs) {
	storage.Uploads.UploadIfMatch(ctx, "a", attrs.Revision()).Close()
	storage.Uploads.RemoveIfMatch(ctx, "a", attrs.Revision())
	storage.Uploads.UpdateAttrs(ctx, "a", objects.UpdateAttrs{}, objects.WithIfMatch(attrs.Revision()))
}
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    // Each implies its write or delete, so neither records WriteObject or
    // DeleteObject; UpdateAttrs's WithIfMatch is an option of a read anyway.
    assert_eq!(
        app.ops()["users"],
        ops([(
            "uploads",
            &[
                UpdateObjectMetadata,
                WriteObjectIfMatch,
                DeleteObjectIfMatch
            ]
        )])
    );
}

#[test]
fn if_match_references_grant_only_their_operation() {
    let users = service("users");
    let app = App::new(&[
        ("storage/storage.go", STORAGE),
        ("users/encore.service.json", &users),
        (
            "users/users.go",
            r#"package users

import (
	"example.com/app/storage"
	"sdk.encore.dev/v2/storage/objects"
)

func Refs() {
	_ = objects.BucketRef[objects.IfMatchUploader](storage.Uploads)
}
"#,
        ),
        ("billing/encore.service.json", &service("billing")),
        (
            "billing/billing.go",
            r#"package billing

import (
	"example.com/app/storage"
	"sdk.encore.dev/v2/storage/objects"
)

func Refs() {
	_ = objects.BucketRef[objects.IfMatchRemover](storage.Uploads)
}
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    let ops_of = app.ops();
    assert_eq!(ops_of["users"], ops([("uploads", &[WriteObjectIfMatch])]));
    assert_eq!(
        ops_of["billing"],
        ops([("uploads", &[DeleteObjectIfMatch])])
    );
}

/// A cron job declared as `cron.NewJob`'s documentation shows it, its route
/// declared from its Path.
const WELCOME: &str = r#"package users

import (
	"net/http"

	"sdk.encore.dev/v2/cron"
)

var WelcomeEmail = cron.NewJob("welcome-email", cron.JobConfig{
	Title: "Send welcome emails",
	Path:  "/internal/welcome-email",
	Every: 2 * cron.Hour,
})

func Routes(mux *http.ServeMux) {
	mux.HandleFunc("POST "+WelcomeEmail.Path, sendWelcomeEmail)
}

func sendWelcomeEmail(w http.ResponseWriter, r *http.Request) {}
"#;

#[test]
fn a_cron_jobs_route_may_be_declared_from_its_path() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        ("users/users.go", WELCOME),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    // A job's fields are what it was declared with: reading one grants
    // nothing, so nothing is recorded.
    assert!(app.usage().is_empty(), "{:?}", app.usage());
}

#[test]
fn every_field_of_a_cron_job_may_be_read_from_anywhere() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        ("users/users.go", WELCOME),
        (
            "users/info.go",
            r#"package users

import "sdk.encore.dev/v2/cron"

func Info() (string, string, string, cron.Duration, string) {
	return WelcomeEmail.ID, WelcomeEmail.Title, WelcomeEmail.Path, WelcomeEmail.Every, WelcomeEmail.Schedule
}
"#,
        ),
        // Outside any service, as an admin tool listing the jobs might.
        (
            "admin/admin.go",
            r#"package admin

import "example.com/app/users"

var Path = users.WelcomeEmail.Path

func ID() string {
	return (users.WelcomeEmail).ID
}
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert!(app.usage().is_empty(), "{:?}", app.usage());
}

#[test]
fn a_cron_jobs_unknown_field_and_a_method_value_are_still_rejected() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/users.go",
            r#"package users

import (
	"sdk.encore.dev/v2/cron"
	"sdk.encore.dev/v2/pubsub"
)

var WelcomeEmail = cron.NewJob("welcome-email", cron.JobConfig{
	Path:  "/internal/welcome-email",
	Every: 2 * cron.Hour,
})

type Signup struct{ Email string }

var Signups = pubsub.NewTopic[*Signup]("signups", pubsub.TopicConfig{})

func Uses() {
	name := WelcomeEmail.Name
	publish := Signups.Publish
	topicName := Signups.Name
	_, _, _ = name, publish, topicName
}
"#,
        ),
    ]);
    let diags = app.diagnostics();
    let messages: Vec<&str> = diags
        .iter()
        .filter(|d| d.code == ErrorCode::InvalidResourceUsage)
        .map(|d| d.message.as_str())
        .collect();
    assert_eq!(messages.len(), 3, "{diags:#?}");
    for name in ["Name", "Publish"] {
        assert!(
            messages
                .iter()
                .any(|m| m.contains(&format!("`{name}` must be called"))),
            "{messages:#?}"
        );
    }
    assert!(
        messages
            .iter()
            .any(|m| m.contains("`Name` must be called") && m.contains("cron job")),
        "{messages:#?}"
    );
}

/// A cron job's fields are what Encore read from its declaration: the job is
/// scheduled from that, so a field the app changes would not be the job's.
/// Each way of writing one is refused (assigned, `+=`, incremented, written in
/// parentheses, addressed, a `for … = range`'s key or value, and from another
/// package), and a read beside them is not.
#[test]
fn a_cron_jobs_fields_may_not_be_changed() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        ("users/users.go", WELCOME),
        (
            "users/changes.go",
            r#"package users

func Changes(m map[string]string) {
	WelcomeEmail.Path = "/other"
	WelcomeEmail.Title += "!"
	WelcomeEmail.Every++
	(WelcomeEmail.Schedule) = "0 * * * *"
	path := &WelcomeEmail.Path
	*path = "/other"
	for WelcomeEmail.ID = range m {
	}
	for _, WelcomeEmail.Title = range m {
	}
	if WelcomeEmail.Every > 0 {
		_ = WelcomeEmail.Path
	}
}
"#,
        ),
        (
            "admin/admin.go",
            r#"package admin

import "example.com/app/users"

func Move() {
	users.WelcomeEmail.Path = "/admin"
}
"#,
        ),
    ]);
    let diags = app.diagnostics();
    let messages: Vec<&str> = diags
        .iter()
        .filter(|d| d.code == ErrorCode::InvalidResourceUsage)
        .map(|d| d.message.as_str())
        .collect();
    assert_eq!(messages.len(), 8, "{diags:#?}");
    assert!(
        messages
            .iter()
            .all(|m| m.starts_with("a cron job's `") && m.contains("cannot be changed")),
        "{messages:#?}"
    );
    for name in ["Path", "Title", "Every", "Schedule", "ID"] {
        assert!(
            messages.iter().any(|m| m.contains(&format!("`{name}`"))),
            "{name}: {messages:#?}"
        );
    }
    assert!(app.usage().is_empty(), "{:?}", app.usage());
}
#[test]
fn clickhouse_databases_record_their_access_levels() {
    let ingest = service("ingest");
    let reports = service("reports");
    let admin = service("admin");
    let app = App::new(&[
        (
            "store/store.go",
            r#"package store

import "sdk.encore.dev/v2/storage/clickhouse"

var Events = clickhouse.NewDatabase("events", clickhouse.DatabaseConfig{
	Migrations: "./migrations",
	Tags:       map[string]string{"data": "analytics"},
})
"#,
        ),
        ("ingest/encore.service.json", &ingest),
        (
            "ingest/ingest.go",
            r#"package ingest

import (
	"context"

	"example.com/app/store"
)

type Event struct{ ID string }

func Ingest(ctx context.Context, rows []Event) {
	store.Events.Insert(ctx, "events", rows)
	store.Events.Exec(ctx, "ALTER TABLE events DELETE WHERE id = ''")
	store.Events.QueryRow(ctx, "SELECT count() FROM events")
}
"#,
        ),
        ("reports/encore.service.json", &reports),
        (
            "reports/reports.go",
            r#"package reports

import (
	"context"

	"sdk.encore.dev/v2/storage/clickhouse"
)

var Events = clickhouse.Named("events")

var reader = Events.Read()

func Report(ctx context.Context) {
	reader.Query(ctx, "SELECT * FROM events")
}
"#,
        ),
        ("admin/encore.service.json", &admin),
        (
            "admin/admin.go",
            r#"package admin

import (
	"context"

	"example.com/app/store"
)

func Migrate(ctx context.Context) {
	store.Events.Admin().Exec(ctx, "OPTIMIZE TABLE events FINAL")
	store.Events.Write()
}
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    let got = app.ops();
    assert_eq!(
        got["ingest"],
        ops([("events", &[ClickHouseRead, ClickHouseWrite])])
    );
    assert_eq!(got["reports"], ops([("events", &[ClickHouseRead])]));
    assert_eq!(
        got["admin"],
        ops([(
            "events",
            &[ClickHouseRead, ClickHouseWrite, ClickHouseAdmin]
        )])
    );

    // The metadata records the levels as the ClickHouse usage's operations.
    use metapb::click_house_database_usage::Operation as Op;
    let metadata = queries::app_metadata(&app.db, app.ws);
    let proto = app_metadata_to_proto(
        &metadata,
        usage_records(&app.db, app.ws),
        &[],
        &[],
        &Default::default(),
    );
    let resources = proto.data.resources.unwrap();
    assert!(resources.clickhouse_databases.contains_key("events"));
    assert!(resources.sql_databases.is_empty());
    let usage = |svc: &str| {
        resources.services[svc]
            .def
            .as_ref()
            .unwrap()
            .resource_usage
            .clone()
            .unwrap()
            .clickhouse_databases
    };
    let reports = usage("reports");
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].database, "events");
    assert_eq!(
        reports[0].records[0].operations,
        vec![Op::ReadAccess as i32]
    );
}

#[test]
fn a_clickhouse_method_encore_cannot_grant_is_rejected() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/users.go",
            r#"package users

import (
	"context"

	"sdk.encore.dev/v2/storage/clickhouse"
)

var Events = clickhouse.NewDatabase("events", clickhouse.DatabaseConfig{})

func Save(ctx context.Context) {
	Events.Begin(ctx)
}
"#,
        ),
    ]);
    let diagnostics = app.diagnostics();
    assert_eq!(
        diagnostics.iter().map(|d| d.code).collect::<Vec<_>>(),
        vec![ErrorCode::InvalidResourceUsage],
        "{diagnostics:#?}"
    );
    assert!(
        diagnostics[0].message.contains("ClickHouse database"),
        "{diagnostics:#?}"
    );
}
