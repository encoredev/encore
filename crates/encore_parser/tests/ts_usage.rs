//! TypeScript resource usage (ADR 0004): every reference to a Bind — in its
//! own module, or imported, re-exported, default-exported — resolves to the
//! resource it names and the operations it performs, attributed to the service
//! whose directory holds it; or it is rejected with a diagnostic.

use std::collections::BTreeMap;

use salsa::Setter;

use encore_parser::Database;
use encore_parser::go_workspace::GoMirror;
use encore_parser::ir::{Diagnostic, ErrorCode, Operation, Resource, ServiceUsage};
use encore_parser::queries::{self, FileRole, SourceFile, Workspace};
use encore_parser::testing::executed_queries;
use encore_parser::ts_workspace::TsMirror;
use encore_parser::usage::{app_usage, usage_records};

use Operation::*;

/// A TypeScript app at `/app`: `files` as (path under /app, contents). Paths
/// ending in `encore.service.json` are service configs, and those ending in
/// `encore.app.json` the app manifest.
struct App {
    db: Database,
    ws: Workspace,
    ts: TsMirror,
    files: BTreeMap<String, SourceFile>,
}

impl App {
    fn new(files: &[(&str, &str)]) -> App {
        let mut db = Database::with_event_log();
        let mut by_path = BTreeMap::new();
        let inputs: Vec<SourceFile> = files
            .iter()
            .enumerate()
            .map(|(i, (path, text))| {
                let role = if path.ends_with("encore.service.json") {
                    FileRole::EncoreService
                } else if path.ends_with("encore.app.json") {
                    FileRole::AppManifest
                } else {
                    FileRole::TypeScript
                };
                let path = format!("/app/{path}");
                let sf = SourceFile::new(&db, path.clone(), text.to_string(), role, i as u32);
                by_path.insert(path, sf);
                sf
            })
            .collect();
        let go = GoMirror::new(&mut db, &inputs, Default::default());
        let ts = TsMirror::new(&db, &inputs);
        let ws = Workspace::builder(inputs, Some(go.ws))
            .ts(Some(ts.ws))
            .new(&db);
        App {
            db,
            ws,
            ts,
            files: by_path,
        }
    }

    fn usage(&self) -> Vec<ServiceUsage> {
        app_usage(&self.db, self.ws).clone()
    }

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
        self.ts.set_text(&mut self.db, &path, text);
        self.files[&path]
            .set_text(&mut self.db)
            .to(text.to_string());
    }
}

fn service(name: &str) -> String {
    format!(r#"{{ "name": "{name}", "lang": "typescript" }}"#)
}

/// A bucket declared outside any service, as shared library code may.
const STORAGE: &str = r#"import { Bucket } from "@encore.dev/sdk/storage/objects";

export const uploads = new Bucket("uploads");
"#;

fn ops<const N: usize>(entries: [(&str, &[Operation]); N]) -> BTreeMap<String, Vec<Operation>> {
    entries
        .into_iter()
        .map(|(name, ops)| (name.to_string(), ops.to_vec()))
        .collect()
}

#[test]
fn usages_across_modules_record_their_operations_for_the_calling_service() {
    let users = service("users");
    let billing = service("billing");
    let app = App::new(&[
        ("shared/storage.ts", STORAGE),
        ("users/encore.service.json", &users),
        (
            "users/db.ts",
            "import { Database } from \"@encore.dev/sdk/storage/postgres\";\n\
             export const db = new Database(\"users\");\n",
        ),
        (
            "users/api.ts",
            r#"import { db } from "./db";
import { uploads } from "../shared/storage";

export async function save(data: Buffer) {
  await db.exec`insert into users default values`;
  await uploads.upload("avatar", data);
  return db.connectionString;
}
"#,
        ),
        ("billing/encore.service.json", &billing),
        (
            "billing/api.ts",
            r#"import { uploads } from "../shared/storage";

export async function invoice() {
  return uploads.download("invoice");
}
"#,
        ),
    ]);

    assert_eq!(app.diagnostics(), Vec::new());
    let got = app.ops();
    assert_eq!(
        got["users"],
        ops([
            ("uploads", &[WriteObject]),
            ("users", &[DatabaseRead, DatabaseWrite]),
        ])
    );
    assert_eq!(got["billing"], ops([("uploads", &[ReadObjectContents])]));
}

#[test]
fn javascript_declares_and_uses_resources_as_typescript_does() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/db.mjs",
            "import { Database } from \"@encore.dev/sdk/storage/postgres\";\n\
             export const db = new Database(\"users\");\n",
        ),
        (
            "users/api.js",
            r#"import { db } from "./db.mjs";

export async function count() {
  return db.queryRow`select count(*) from users`;
}
"#,
        ),
        (
            "users/legacy.cjs",
            r#"const { Bucket } = require("@encore.dev/sdk/storage/objects");
module.exports = { uploads: new Bucket("uploads") };
"#,
        ),
    ]);

    // CommonJS goes unseen, and says so.
    assert_eq!(app.codes(), vec![ErrorCode::CommonJsRequire]);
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
            "users/db.ts",
            r#"import { Database } from "@encore.dev/sdk/storage/postgres";

export const db = new Database("users");

export function shadow() {
  const db = { exec: () => 1 };
  return db.exec();
}
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert!(app.usage().is_empty(), "{:?}", app.usage());
}

#[test]
fn aliasing_passing_computed_access_and_method_values_are_rejected() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/db.ts",
            r#"import { Database } from "@encore.dev/sdk/storage/postgres";

export const db = new Database("users");

function helper(d: Database) {}

export function uses() {
  const alias = db;
  helper(db);
  const query = db.query;
  const dynamic = db["exec"];
  return [alias, query, dynamic];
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
    assert!(invalid.iter().all(|d| d.range.is_some()));
}

#[test]
fn a_usage_outside_any_service_is_rejected() {
    let app = App::new(&[
        ("shared/storage.ts", STORAGE),
        (
            "lib/save.ts",
            r#"import { uploads } from "../shared/storage";

export async function save(data: Buffer) {
  await uploads.upload("x", data);
}
"#,
        ),
    ]);
    assert_eq!(app.codes(), vec![ErrorCode::ResourceUsedOutsideService]);
}

#[test]
fn a_named_bind_uses_the_resource_it_names() {
    let users = service("users");
    let billing = service("billing");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/db.ts",
            "import { Database } from \"@encore.dev/sdk/storage/postgres\";\n\
             export const db = new Database(\"users\");\n",
        ),
        ("billing/encore.service.json", &billing),
        (
            "billing/api.ts",
            r#"import { Database } from "@encore.dev/sdk/storage/postgres";

const users = Database.named("users");
const missing = Database.named("nope");

export async function charge() {
  await users.exec`update users set paid = true`;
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
    assert!(diags[0].message.contains("\"nope\""));
}

#[test]
fn references_record_the_permissions_they_ask_for() {
    let users = service("users");
    let app = App::new(&[
        ("shared/storage.ts", STORAGE),
        (
            "shared/perms.ts",
            r#"import { Uploader, Downloader } from "@encore.dev/sdk/storage/objects";

export type UploadDownloader = Uploader & Downloader;
"#,
        ),
        ("users/encore.service.json", &users),
        (
            "users/api.ts",
            r#"import { Topic, Publisher } from "@encore.dev/sdk/pubsub";
import { Lister } from "@encore.dev/sdk/storage/objects";
import * as objects from "@encore.dev/sdk/storage/objects";
import { uploads } from "../shared/storage";
import type { UploadDownloader } from "../shared/perms";

interface Event { id: string }

export const events = new Topic<Event>("events", { deliveryGuarantee: "at-least-once" });

export function refs() {
  return [
    uploads.ref<UploadDownloader>(),
    uploads.ref<Lister & objects.Remover>(),
    events.ref<Publisher<Event>>(),
  ];
}
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["users"],
        ops([
            ("events", &[Publish]),
            (
                "uploads",
                &[ListObjects, ReadObjectContents, WriteObject, DeleteObject]
            ),
        ])
    );
}

#[test]
fn a_reference_without_valid_permissions_is_rejected() {
    let users = service("users");
    let app = App::new(&[
        ("shared/storage.ts", STORAGE),
        ("users/encore.service.json", &users),
        (
            "users/api.ts",
            r#"import { uploads } from "../shared/storage";

export function refs() {
  return [uploads.ref(), uploads.ref<string>()];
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
}

#[test]
fn re_exported_and_default_exported_binds_are_the_same_bind() {
    let users = service("users");
    let app = App::new(&[
        ("shared/storage.ts", STORAGE),
        (
            "shared/index.ts",
            "export { uploads } from \"./storage\";\nexport { uploads as files } from \"./storage\";\n",
        ),
        (
            "users/events.ts",
            r#"import { Topic } from "@encore.dev/sdk/pubsub";

export default new Topic<{ id: string }>("events", { deliveryGuarantee: "at-least-once" });
"#,
        ),
        ("users/encore.service.json", &users),
        (
            "users/api.ts",
            r#"import { files } from "../shared";
import events from "./events";

export async function run() {
  await files.remove("old");
  await events.publish({ id: "1" });
}
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["users"],
        ops([("events", &[Publish]), ("uploads", &[DeleteObject])])
    );
}

/// A Bind reached by another name than its own: exported under a clause
/// (`export { uploads as avatars }`, `export default uploads`), re-exported
/// under the local name of an import that renamed it, or through a star
/// re-export or a namespace import, which keep the name.
#[test]
fn a_bind_exported_or_imported_under_another_name_resolves() {
    let users = service("users");
    let app = App::new(&[
        ("shared/storage.ts", STORAGE),
        (
            "shared/names.ts",
            r#"import { uploads } from "./storage";
import { uploads as renamed } from "./storage";

export { uploads as avatars };
export { renamed };
export default uploads;
"#,
        ),
        ("shared/index.ts", "export * from \"./names\";\n"),
        ("users/encore.service.json", &users),
        (
            "users/api.ts",
            r#"import { avatars, renamed } from "../shared";
import images from "../shared/names";
import * as storage from "../shared/storage";

export async function run() {
  await avatars.remove("a");
  await renamed.list();
  await images.exists("b");
  await storage.uploads.download("c");
}
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["users"],
        ops([(
            "uploads",
            &[
                ListObjects,
                ReadObjectContents,
                GetObjectMetadata,
                DeleteObject
            ]
        )])
    );
}

#[test]
fn a_subscription_receives_for_its_service() {
    let users = service("users");
    let mailer = service("mailer");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/topics.ts",
            r#"import { Topic } from "@encore.dev/sdk/pubsub";

export const signups = new Topic<{ id: string }>("signups", { deliveryGuarantee: "at-least-once" });
"#,
        ),
        ("mailer/encore.service.json", &mailer),
        (
            "mailer/welcome.ts",
            r#"import { Subscription } from "@encore.dev/sdk/pubsub";
import { signups } from "../users/topics";

const _ = new Subscription(signups, "welcome", {
  handler: async (event) => {},
});
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(app.ops()["mailer"], ops([("signups.welcome", &[Receive])]));
}

#[test]
fn reading_a_secret_is_recorded() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/api.ts",
            r#"import { secret } from "@encore.dev/sdk/config";

const apiKey = secret("APIKey");

export function key() {
  return apiKey();
}
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(app.ops()["users"], ops([("APIKey", &[ReadSecret])]));
}

#[test]
fn resources_must_be_declared_at_module_level() {
    let app = App::new(&[(
        "lib/misplaced.ts",
        r#"import { Bucket } from "@encore.dev/sdk/storage/objects";

function wrap<T>(t: T): T { return t; }

export function make() {
  return new Bucket("inner");
}

export const wrapped = wrap(new Bucket("wrapped"));
"#,
    )]);
    assert_eq!(
        app.codes(),
        vec![
            ErrorCode::InvalidResourceBinding,
            ErrorCode::InvalidResourceBinding
        ],
        "{:#?}",
        app.diagnostics()
    );
}

#[test]
fn edits_that_leave_usages_alone_do_not_re_derive_permissions() {
    let users = service("users");
    let api = r#"import { uploads } from "../shared/storage";

export async function save(data: Buffer) {
  await uploads.upload("a", data);
}
"#;
    let mut app = App::new(&[
        ("shared/storage.ts", STORAGE),
        ("users/encore.service.json", &users),
        ("users/api.ts", api),
    ]);
    let _ = app.usage();
    let _ = usage_records(&app.db, app.ws);
    app.db.take_events();

    // Whitespace: the usage moves, but is the same usage.
    app.edit(
        "users/api.ts",
        &api.replace("export async", "\n\nexport async"),
    );
    let _ = app.usage();
    let records = usage_records(&app.db, app.ws).clone();
    let ran = executed_queries(&app.db, &app.db.take_events());
    let count = |name: &str| ran.iter().filter(|q| *q == name).count();
    assert_eq!(count("ts_resolved_uses"), 0, "{ran:?}");
    assert_eq!(count("app_usage"), 0, "{ran:?}");
    assert_eq!(count("usage_records"), 1, "{ran:?}");
    assert_eq!(
        records[0].location.line_start, 6,
        "the record moved with it"
    );

    // An unrelated addition to the declaring module leaves its importers alone.
    app.edit(
        "shared/storage.ts",
        &format!("{STORAGE}\nfunction helper() {{ return 1; }}\n"),
    );
    let _ = app.usage();
    let ran = executed_queries(&app.db, &app.db.take_events());
    assert!(!ran.iter().any(|q| q == "ts_resolved_uses"), "{ran:?}");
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
            "users/topics.ts",
            r#"import { Topic } from "@encore.dev/sdk/pubsub";

export const signups = new Topic<{ id: string }>("signups", { deliveryGuarantee: "at-least-once" });
"#,
        ),
        ("mailer/encore.service.json", &mailer),
        (
            "mailer/welcome.ts",
            r#"import { Subscription, Topic } from "@encore.dev/sdk/pubsub";

export const newUsers = Topic.named<{ id: string }>("signups");

const _ = new Subscription(newUsers, "welcome", {
  handler: async (event) => {},
});

export async function resend() {
  await newUsers.publish({ id: "1" });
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

#[test]
fn an_ordered_topic_is_used_as_a_topic_is() {
    let users = service("users");
    let mailer = service("mailer");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/topics.ts",
            r#"import { OrderedTopic } from "@encore.dev/sdk/pubsub";

export const changes = new OrderedTopic<{ id: string }>("changes", { deliveryGuarantee: "at-least-once" });
"#,
        ),
        ("mailer/encore.service.json", &mailer),
        (
            "mailer/changes.ts",
            r#"import { OrderedPublisher, OrderedTopic, Subscription } from "@encore.dev/sdk/pubsub";

export const changes = OrderedTopic.named<{ id: string }>("changes");

const _ = new Subscription(changes, "apply", {
  handler: async (event) => {},
});

export function publisher() {
  return changes.ref<OrderedPublisher<{ id: string }>>();
}
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["mailer"],
        ops([("changes", &[Publish]), ("changes.apply", &[Receive])])
    );
    assert_eq!(
        subscription_topic(&app, "apply"),
        Some("changes".to_string())
    );
}

#[test]
fn a_named_topics_name_must_be_a_string_literal() {
    let mailer = service("mailer");
    let app = App::new(&[
        ("mailer/encore.service.json", &mailer),
        (
            "mailer/welcome.ts",
            r#"import { Topic } from "@encore.dev/sdk/pubsub";

const name = "signups";

export const newUsers = Topic.named<{ id: string }>(name);
"#,
        ),
    ]);
    assert_eq!(app.codes(), vec![ErrorCode::InvalidConstructorArguments]);
}

#[test]
fn recording_to_a_metric_is_recorded_where_its_scope_reaches() {
    let users = service("users");
    let billing = service("billing");
    let payments = service("payments");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/metrics.ts",
            r#"import { Counter, CounterGroup, HistogramGroup } from "@encore.dev/sdk/metrics";

interface Outcome {
  status: number;
}

export const logins = new Counter("logins");
export const latency = new HistogramGroup<Outcome>("latency");
export const signups = new Counter("signups", { scope: "shared" });
export const requests = new Counter("requests", { scope: "global" });
export const served = new CounterGroup<Outcome>("served", { scope: "shared" });

// Any scope's counter is a `Counter`.
function count(c: Counter) {
  c.increment();
}

export function login() {
  logins.increment();
  latency.with({ status: 200 }).record(0.5);
  requests.add(2);
  // Handed to other code by reference, a metric is recorded to there.
  count(signups.ref());
}
"#,
        ),
        ("billing/encore.service.json", &billing),
        (
            "billing/metrics.ts",
            r#"import { logins, signups } from "../users/metrics";

export function invoice() {
  logins.increment();
  signups.increment();
}
"#,
        ),
        ("payments/encore.service.json", &payments),
        (
            "payments/metrics.ts",
            r#"import { CounterGroup } from "@encore.dev/sdk/metrics";

interface Outcome {
  status: number;
}

// Declared elsewhere, possibly in another language.
const served = CounterGroup.named<Outcome>("served");

export function pay() {
  served.with({ status: 200 }).increment();
}
"#,
        ),
    ]);
    let diagnostics = app.diagnostics();
    let messages: Vec<&str> = diagnostics.iter().map(|d| d.message.as_str()).collect();
    assert_eq!(
        messages,
        [
            "metric \"logins\" belongs to service \"users\"; only that service can record to \
          it — declare it with shared scope to allow other services to use it"
        ]
    );
    let got = app.ops();
    assert_eq!(
        got["users"],
        ops([
            ("latency", &[RecordMetric]),
            ("logins", &[RecordMetric]),
            ("requests", &[RecordMetric]),
            ("signups", &[RecordMetric]),
        ])
    );
    assert_eq!(
        got["billing"],
        ops([("logins", &[RecordMetric]), ("signups", &[RecordMetric])])
    );
    assert_eq!(got["payments"], ops([("served", &[RecordMetric])]));
}

#[test]
fn a_named_metric_is_its_declaration() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/metrics.ts",
            r#"import { Counter, CounterGroup } from "@encore.dev/sdk/metrics";

interface Outcome {
  status: number;
}

export const logins = new Counter("logins");
export const signups = new Counter("signups", { scope: "shared" });
export const served = new CounterGroup<Outcome>("served", { scope: "shared" });
"#,
        ),
        (
            "lib/metrics.ts",
            r#"import { Counter, CounterGroup, Histogram } from "@encore.dev/sdk/metrics";

interface Tier {
  tier: string;
}

interface Outcome {
  status: number;
}

export const a = Histogram.named("signups");
export const b = CounterGroup.named<Tier>("served");
export const c = Counter.named("logins");
export const d = Counter.named("signups", { unit: "{user}" });
// `named` binds any scope's alike: the scope is the declaration's.
export const e = Counter.named("signups");
export const f = CounterGroup.named<Outcome>("served");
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
                InvalidConstructorArguments,
                "`Counter.named` only accepts the metric name; configure options where the metric is declared"
                    .to_string()
            ),
            (
                UnknownNamedResource,
                "metric \"logins\" belongs to service \"users\"; `named` can only bind shared \
                 or global metrics"
                    .to_string()
            ),
            (
                UnknownNamedResource,
                "metric \"served\" is bound by name with labels [tier], but was declared with \
                 [status]"
                    .to_string()
            ),
            (
                UnknownNamedResource,
                "metric \"signups\" is bound by name as a histogram, but was declared as a \
                 shared counter"
                    .to_string()
            ),
        ]
    );
}

/// A `named` Bind's label type is held to what a declaration's is.
#[test]
fn a_named_metrics_label_type_is_validated() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/metrics.ts",
            r#"import { CounterGroup } from "@encore.dev/sdk/metrics";

interface Outcome {
  ratio: string;
}

export const served = new CounterGroup<Outcome>("served", { scope: "shared" });
"#,
        ),
        (
            "lib/metrics.ts",
            r#"import { CounterGroup } from "@encore.dev/sdk/metrics";

interface Bad {
  ratio?: string;
}

export const b = CounterGroup.named<Bad>("served");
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
            "invalid label type for metric \"served\": label `ratio` of `Bad` is optional: \
             every label has a value"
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
            "users/kv.ts",
            r#"import { Database, ReadOnlyDatabaseRef } from "@encore.dev/sdk/storage/redis";

export const sessions = new Database("sessions");
export const cache = new Database("cache");
export const ledger = new Database("ledger", { persistent: true });

function nameOf(db: ReadOnlyDatabaseRef) {
  return db.string.get("name").text();
}

export async function touch() {
  await sessions.string.incr("visits", 1);
  await sessions.hash.hget("user:1", "name").text();
  for await (const _ of sessions.generic.scan()) {
  }
  await nameOf(cache.read());
  const tx = ledger.transaction();
  tx.string.set("a", 1);
  await tx.exec();
}
"#,
        ),
        (
            "users/other.ts",
            r#"import { sessions } from "./kv";

export const named = sessions.list.llen("queue");
"#,
        ),
    ]);

    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["users"],
        ops([
            ("cache", &[RedisRead]),
            ("ledger", &[RedisRead, RedisWrite]),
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
fn a_named_redis_database_is_used_as_the_declared_one() {
    let users = service("users");
    let billing = service("billing");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/kv.ts",
            r#"import { Database } from "@encore.dev/sdk/storage/redis";
export const sessions = new Database("sessions");
"#,
        ),
        ("billing/encore.service.json", &billing),
        (
            "billing/kv.ts",
            r#"import { Database } from "@encore.dev/sdk/storage/redis";
const sessions = Database.named("sessions");
export const ok = sessions.sortedSet.zadd("z", "m", 1);
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["billing"],
        ops([("sessions", &[RedisSortedSetWrite])])
    );
}

#[test]
fn a_redis_command_family_passed_on_or_unknown_is_rejected() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/kv.ts",
            r#"import { Database } from "@encore.dev/sdk/storage/redis";

export const sessions = new Database("sessions");

export async function uses() {
  const strings = sessions.string;
  await strings.get("name");
  await sessions.string.frobnicate();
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
            .any(|m| m.contains("directly on `string`") && m.contains("`DB.write()`")),
        "{messages:#?}"
    );
    assert!(
        messages.iter().any(|m| m.contains("`frobnicate`")),
        "{messages:#?}"
    );
}

#[test]
fn postgres_handles_record_selected_access_at_the_call_site() {
    let reader = service("reader");
    let writer = service("writer");
    let admin = service("admin");
    let app = App::new(&[
        (
            "shared/db.ts",
            r#"import { Database } from "@encore.dev/sdk/storage/postgres";
export const db = new Database("orders");"#,
        ),
        ("reader/encore.service.json", &reader),
        (
            "reader/api.ts",
            r#"import { db } from "../shared/db";
function read(queryable: unknown) {}
read(db.read({ primary: true }));
const handle = db.read();
handle.rawQueryRow("SELECT 1");"#,
        ),
        ("writer/encore.service.json", &writer),
        (
            "writer/api.ts",
            r#"import { db } from "../shared/db";
const handle = db.write();
handle.rawExec("DELETE FROM orders");"#,
        ),
        ("admin/encore.service.json", &admin),
        (
            "admin/api.ts",
            r#"import { Database } from "@encore.dev/sdk/storage/postgres";
const db = Database.named("orders");
const handle = db.admin();
handle.rawExec("CREATE TABLE orders(id int)");"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    let got = app.ops();
    assert_eq!(got["reader"], ops([("orders", &[DatabaseRead])]));
    assert_eq!(
        got["writer"],
        ops([("orders", &[DatabaseRead, DatabaseWrite])])
    );
    assert_eq!(
        got["admin"],
        ops([("orders", &[DatabaseRead, DatabaseWrite, DatabaseAdmin])])
    );
}

#[test]
fn ordered_topics_support_named_binds_and_optional_configuration() {
    let users = service("users");
    let mailer = service("mailer");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/topics.ts",
            r#"import { OrderedTopic as Topic } from "@encore.dev/sdk/pubsub";

export const signups = new Topic<{ id: string }>("signups");
"#,
        ),
        ("mailer/encore.service.json", &mailer),
        (
            "mailer/welcome.ts",
            r#"import { Subscription, OrderedTopic as Topic } from "@encore.dev/sdk/pubsub";

export const newUsers = Topic.named<{ id: string }>("signups");

const _ = new Subscription(newUsers, "welcome", {
  encoding: "json",
  decode: (data) => data,
  handler: async (event) => {},
});

export async function resend() {
  await newUsers.publish({ id: "1" }, "customer-123");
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
    let metadata = queries::app_metadata(&app.db, app.ws);
    let topic = metadata
        .resources
        .iter()
        .find_map(|r| match &r.resource {
            Resource::PubSubTopic(topic) if topic.name == "signups" => Some(topic),
            _ => None,
        })
        .unwrap();
    assert!(topic.ordered);
}

#[test]
fn javascript_is_source_where_a_package_governs_it_and_no_one_generated_it() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let write = |path: &str| {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "").unwrap();
        path
    };
    write("users/package.json");
    let role = |path: &str| encore_parser::app_file_role(root, &write(path));

    for source in [
        "users/db.mjs",
        "users/api.js",
        "users/lib/x.cjs",
        "users/y.mts",
    ] {
        assert_eq!(role(source), Some(FileRole::TypeScript), "{source}");
    }
    write("users/compiled.ts");
    for generated in [
        "users/compiled.js",
        "users/vendor.min.js",
        // A Go service's static assets.
        "web/static/app.js",
    ] {
        assert_eq!(role(generated), None, "{generated}");
    }
}

#[test]
fn publishing_a_batch_publishes() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/topics.ts",
            r#"import { OrderedTopic, Publisher, Topic } from "@encore.dev/sdk/pubsub";

interface Event { id: string }

export const events = new Topic<Event>("events", { deliveryGuarantee: "at-least-once" });
export const changes = new OrderedTopic<Event>("changes");
export const audits = new Topic<Event>("audits");

export async function publish() {
  await events.publishBatch([{ data: { id: "1" } }, { data: { id: "2" } }]);
  await changes.publishBatch([{ data: { id: "1" }, orderingKey: "user-1" }]);
  await audits.ref<Publisher<Event>>().publishBatch([{ data: { id: "1" } }]);
}
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["users"],
        ops([
            ("audits", &[Publish]),
            ("changes", &[Publish]),
            ("events", &[Publish]),
        ])
    );
}

#[test]
fn reading_a_topics_or_subscriptions_name_uses_nothing() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/topics.ts",
            r#"import { Subscription, Topic } from "@encore.dev/sdk/pubsub";

export const events = new Topic<{ id: string }>("events");

export const audit = new Subscription(events, "audit", {
  handler: async () => {},
});

export function names() {
  return [events.name, audit.name];
}
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(app.ops()["users"], ops([("events.audit", &[Receive])]));
}

#[test]
fn publishing_is_recorded_and_reading_it_back_or_delivering_it_in_a_test_is_not() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/topics.ts",
            r#"import { config, secret } from "@encore.dev/sdk/config";
import { OrderedTopic, Subscription, Topic } from "@encore.dev/sdk/pubsub";

interface Signup { id: string }

export const signups = new Topic<Signup>("signups");
export const changes = new OrderedTopic<Signup>("changes");
export const quiet = new Topic<Signup>("quiet");
export const welcome = new Subscription(quiet, "welcome", {
  handler: async () => {},
});
export const apiKey = secret("APIKey");
export const limits = config<{ max: number }>("limits");

export async function signedUp() {
  await signups.publish({ id: "1" });
  await changes.publish({ id: "1" }, "ada");
}
"#,
        ),
        (
            "users/topics.test.ts",
            r#"import * as testing from "@encore.dev/sdk/testing";
import { deliver, published, setConfig, setSecret } from "@encore.dev/sdk/testing";
import { apiKey, limits, quiet, signups, welcome } from "./topics";

export async function aTest() {
  // Granted nothing: a test reads what it published itself.
  published(quiet);
  testing.published(signups);
  // Or hands it to a subscription: nothing either.
  await deliver(welcome);
  // Or gives a secret or a config a value of its own.
  setSecret(apiKey, "for the test");
  setConfig(limits, { max: 2 });
}
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["users"],
        ops([
            ("changes", &[Publish]),
            // Declaring it: the service receives its messages.
            ("quiet.welcome", &[Receive]),
            ("signups", &[Publish]),
        ])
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
            "users/kv.ts",
            r#"import { Database } from "@encore.dev/sdk/storage/redis";

export const hot = new Database("hot");
export const docs = new Database("docs");
export const visits = new Database("visits");
export const module = new Database("module");

export async function uses(name: string) {
  await hot.command("OBJECT").arg("FREQ").key("k").invoke();
  await docs.command(`JSON.SET`).key("d").arg("$").arg("{}").invoke();
  await visits.command("pfadd").key("day").arg("u1").invoke();
  await module.command("FT.SEARCH").arg("idx").arg("*").invoke();
  await hot.command("FLUSHALL").invoke();
  await hot.command(name).invoke();
}
"#,
        ),
    ]);
    let diags = app.diagnostics();
    let messages: Vec<&str> = diags.iter().map(|d| d.message.as_str()).collect();
    assert_eq!(messages.len(), 2, "{diags:#?}");
    assert!(
        messages[0].starts_with("`FLUSHALL` cannot be sent as a standalone command"),
        "{messages:#?}"
    );
    assert!(messages[1].contains("string literal"), "{messages:#?}");
    assert_eq!(
        app.ops()["users"],
        ops([
            ("docs", &[RedisJsonWrite]),
            ("hot", &[RedisGenericRead]),
            ("module", &[RedisRead, RedisWrite]),
            ("visits", &[RedisHyperLogLogWrite]),
        ])
    );
}

#[test]
fn the_new_bucket_methods_record_their_operations() {
    let users = service("users");
    let app = App::new(&[
        ("shared/storage.ts", STORAGE),
        ("users/encore.service.json", &users),
        (
            "users/api.ts",
            r#"import { uploads } from "../shared/storage";

export async function run(chunks: AsyncIterable<Uint8Array>) {
  await uploads.uploadStream("a", chunks);
  const d = await uploads.download("a");
  await d.bytes();
  for await (const v of uploads.listVersions()) {}
  await uploads.updateAttrs("a", { cacheControl: "no-store" });
  await uploads.extendRetention("a", new Date());
}
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["users"],
        ops([(
            "uploads",
            &[
                ListObjects,
                ReadObjectContents,
                WriteObject,
                UpdateObjectMetadata
            ]
        )])
    );
}

#[test]
fn revision_matched_writes_and_removes_record_operations_of_their_own() {
    let users = service("users");
    let app = App::new(&[
        ("shared/storage.ts", STORAGE),
        ("users/encore.service.json", &users),
        (
            "users/api.ts",
            r#"import { uploads } from "../shared/storage";

export async function run(chunks: AsyncIterable<Uint8Array>) {
  const attrs = await uploads.attrs("a");
  await uploads.uploadIfMatch("a", chunks, attrs, { contentType: "text/plain" });
  await uploads.removeIfMatch("b", attrs);
}
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["users"],
        ops([(
            "uploads",
            &[GetObjectMetadata, WriteObjectIfMatch, DeleteObjectIfMatch]
        )])
    );
}

#[test]
fn attrs_updater_if_match_references_and_read_writer_grant_their_operations() {
    let users = service("users");
    let billing = service("billing");
    let orders = service("orders");
    let audit = service("audit");
    let app = App::new(&[
        ("shared/storage.ts", STORAGE),
        ("users/encore.service.json", &users),
        (
            "users/api.ts",
            r#"import { AttrsUpdater } from "@encore.dev/sdk/storage/objects";
import { uploads } from "../shared/storage";

export const refs = () => uploads.ref<AttrsUpdater>();
"#,
        ),
        ("billing/encore.service.json", &billing),
        (
            "billing/api.ts",
            r#"import { ReadWriter } from "@encore.dev/sdk/storage/objects";
import { uploads } from "../shared/storage";

export const refs = () => uploads.ref<ReadWriter>();
"#,
        ),
        ("orders/encore.service.json", &orders),
        (
            "orders/api.ts",
            r#"import { IfMatchUploader } from "@encore.dev/sdk/storage/objects";
import { uploads } from "../shared/storage";

export const refs = () => uploads.ref<IfMatchUploader>();
"#,
        ),
        ("audit/encore.service.json", &audit),
        (
            "audit/api.ts",
            r#"import { IfMatchRemover } from "@encore.dev/sdk/storage/objects";
import { uploads } from "../shared/storage";

export const refs = () => uploads.ref<IfMatchRemover>();
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    let got = app.ops();
    assert_eq!(got["users"], ops([("uploads", &[UpdateObjectMetadata])]));
    assert_eq!(got["orders"], ops([("uploads", &[WriteObjectIfMatch])]));
    assert_eq!(got["audit"], ops([("uploads", &[DeleteObjectIfMatch])]));
    assert_eq!(
        got["billing"],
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
                SignedDownloadUrl
            ]
        )])
    );
}

/// A cron job routed from its config's path, as an Express app serves it.
const WELCOME: &str = r#"import express from "express";
import { CronJob } from "@encore.dev/sdk/cron";

export const job = new CronJob("welcome-email", {
  title: "Send welcome emails",
  every: "1h",
  path: "/internal/welcome-email",
});

export const app = express();

app.post(job.cfg.path, (req, res) => {
  res.send(job.name);
});
"#;

#[test]
fn a_cron_jobs_route_may_be_declared_from_its_path() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        ("users/cron.ts", WELCOME),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert!(app.usage().is_empty(), "{:?}", app.usage());
}

#[test]
fn a_cron_jobs_name_and_config_may_be_read_from_anywhere() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        ("users/cron.ts", WELCOME),
        (
            "users/info.ts",
            r#"import { job } from "./cron";

export function info() {
  const { path, title } = job.cfg;
  return [job.name.toUpperCase(), job.cfg, path, title, job.cfg.path.length];
}
"#,
        ),
        // Outside any service, as an admin tool listing the jobs might.
        (
            "admin/jobs.ts",
            r#"import { job } from "../users/cron";

export const jobs = [{ name: job.name, path: job.cfg.path }];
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
            "users/cron.ts",
            r#"import { CronJob } from "@encore.dev/sdk/cron";
import { Topic } from "@encore.dev/sdk/pubsub";

export const job = new CronJob("welcome-email", {
  every: "1h",
  path: "/internal/welcome-email",
});

export const signups = new Topic<{ id: string }>("signups");

export function uses() {
  const path = job.path;
  const publish = signups.publish;
  return [path, publish];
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
            .any(|m| m.contains("`path` must be called") && m.contains("cron job")),
        "{messages:#?}"
    );
    assert!(
        messages
            .iter()
            .any(|m| m.contains("`publish` must be called")),
        "{messages:#?}"
    );
}

#[test]
fn clickhouse_databases_record_their_access_levels() {
    let ingest = service("ingest");
    let reader = service("reader");
    let admin = service("admin");
    let app = App::new(&[
        (
            "shared/events.ts",
            r#"import { Database } from "@encore.dev/sdk/storage/clickhouse";
export const events = new Database("events", { migrations: "./migrations" });"#,
        ),
        ("ingest/encore.service.json", &ingest),
        (
            "ingest/api.ts",
            r#"import { events } from "../shared/events";
export async function ingest(rows: unknown[]) {
  await events.insert("events", rows);
  await events.exec`ALTER TABLE events DELETE WHERE id = ${""}`;
  await events.queryAll`SELECT count() FROM events`;
  return events.connectionString;
}"#,
        ),
        ("reader/encore.service.json", &reader),
        (
            "reader/api.ts",
            r#"import { Database } from "@encore.dev/sdk/storage/clickhouse";
const events = Database.named("events");
const handle = events.read();
handle.rawQueryAll("SELECT * FROM events");"#,
        ),
        ("admin/encore.service.json", &admin),
        (
            "admin/api.ts",
            r#"import { events } from "../shared/events";
const handle = events.admin();
handle.rawExec("OPTIMIZE TABLE events FINAL");"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    let got = app.ops();
    assert_eq!(
        got["ingest"],
        ops([("events", &[ClickHouseRead, ClickHouseWrite])])
    );
    assert_eq!(got["reader"], ops([("events", &[ClickHouseRead])]));
    assert_eq!(
        got["admin"],
        ops([(
            "events",
            &[ClickHouseRead, ClickHouseWrite, ClickHouseAdmin]
        )])
    );
}
