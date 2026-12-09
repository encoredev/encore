//! Rust resource usage (ADR 0004): every reference to a Bind — by name in its
//! module, through `crate::`/`self::`/`super::` paths, a child module, another
//! crate, a `use` (glob or not), or a `pub use` re-export — resolves to the
//! resource it names and the operations it performs, attributed to the service
//! whose directory holds it; or it is rejected with a diagnostic.

use std::collections::BTreeMap;

use salsa::Setter;

use encore_parser::Database;
use encore_parser::ir::{Diagnostic, ErrorCode, Operation, Resource, ServiceUsage};
use encore_parser::queries::{self, FileRole, SourceFile, Workspace};
use encore_parser::testing::{executed_queries, native_path};
use encore_parser::usage::{app_usage, usage_records};

use Operation::*;

/// A Rust app at `/app`: `files` as (path under /app, contents). Paths ending
/// in `encore.app.json` are the app manifest.
struct App {
    db: Database,
    ws: Workspace,
    files: BTreeMap<String, SourceFile>,
}

impl App {
    fn new(files: &[(&str, &str)]) -> App {
        let db = Database::with_event_log();
        let mut by_path = BTreeMap::new();
        let inputs: Vec<SourceFile> = files
            .iter()
            .enumerate()
            .map(|(i, (path, text))| {
                let role = if path.ends_with("encore.service.json") {
                    FileRole::EncoreService
                } else if path.ends_with("encore.app.json") {
                    FileRole::AppManifest
                } else if path.ends_with("Cargo.toml") {
                    FileRole::CargoToml
                } else {
                    FileRole::Rust
                };
                let path = native_path(&format!("/app/{path}"));
                let sf = SourceFile::new(&db, path.clone(), text.to_string(), role, i as u32);
                by_path.insert(path, sf);
                sf
            })
            .collect();
        let ws = Workspace::new(&db, inputs, None);
        App {
            db,
            ws,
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
        let path = native_path(&format!("/app/{path}"));
        self.files[&path]
            .set_text(&mut self.db)
            .to(text.to_string());
    }
}

fn service(name: &str) -> String {
    format!(r#"{{ "name": "{name}", "lang": "rust" }}"#)
}

fn package(name: &str, deps: &str) -> String {
    format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n\n[dependencies]\n{deps}")
}

/// A `storage` library package (no service): a bucket in `buckets`,
/// re-exported at the crate root.
fn storage() -> Vec<(&'static str, String)> {
    vec![
        ("storage/Cargo.toml", package("storage", "")),
        (
            "storage/src/lib.rs",
            "pub mod buckets;\n\npub use buckets::UPLOADS;\n".to_string(),
        ),
        (
            "storage/src/buckets.rs",
            // Public, so that its public URLs may be asked for.
            "use encore::objects::Bucket;\n\n\
             pub static UPLOADS: Bucket = Bucket::new(\"uploads\").public();\n"
                .to_string(),
        ),
    ]
}

fn app(extra: &[(&'static str, String)]) -> App {
    let mut files = storage();
    files.extend(extra.iter().cloned());
    let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
    App::new(&files)
}

fn ops<const N: usize>(entries: [(&str, &[Operation]); N]) -> BTreeMap<String, Vec<Operation>> {
    entries
        .into_iter()
        .map(|(name, ops)| (name.to_string(), ops.to_vec()))
        .collect()
}

const STORAGE_DEP: &str = "storage = { path = \"../storage\" }\n";

#[test]
fn usages_through_every_kind_of_path_record_their_operations() {
    let app = app(&[
        ("users/encore.service.json", service("users")),
        ("users/Cargo.toml", package("users", STORAGE_DEP)),
        (
            "users/src/main.rs",
            r#"mod db;

use storage::UPLOADS;

async fn save() {
    UPLOADS.upload("a", vec![]).await;
    storage::buckets::UPLOADS.exists("a").await;
    db::DB.execute("insert", &[]).await;
    crate::db::DB.query("select", &[]).await;
}

fn main() {}
"#
            .to_string(),
        ),
        (
            "users/src/db.rs",
            "use encore::storage::postgres::Database;\n\n\
             pub static DB: Database = Database::new(\"users\");\n\n\
             pub async fn ping() {\n    self::DB.execute(\"select 1\", &[]).await;\n}\n"
                .to_string(),
        ),
        ("billing/encore.service.json", service("billing")),
        ("billing/Cargo.toml", package("billing", STORAGE_DEP)),
        (
            "billing/src/main.rs",
            "use storage::*;\n\nasync fn invoice() {\n    UPLOADS.download(\"i\").await;\n}\n\nfn main() {}\n"
                .to_string(),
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

/// A Bind reached under another name — imported as it, or re-exported as it
/// — is the Bind all the same.
#[test]
fn a_bind_renamed_by_an_import_or_a_reexport_resolves() {
    let mut files = vec![
        ("storage/Cargo.toml", package("storage", "")),
        (
            "storage/src/lib.rs",
            "pub mod buckets;\n\npub use buckets::UPLOADS as AVATARS;\n".to_string(),
        ),
        (
            "storage/src/buckets.rs",
            "use encore::objects::Bucket;\n\n\
             pub static UPLOADS: Bucket = Bucket::new(\"uploads\");\n"
                .to_string(),
        ),
    ];
    files.extend([
        ("users/encore.service.json", service("users")),
        ("users/Cargo.toml", package("users", STORAGE_DEP)),
        (
            "users/src/main.rs",
            r#"use storage::buckets::UPLOADS as FILES;

async fn save() {
    FILES.upload("a", vec![]).await;
    storage::AVATARS.exists("a").await;
}

fn main() {}
"#
            .to_string(),
        ),
    ]);
    let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
    let app = App::new(&files);

    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["users"],
        ops([("uploads", &[WriteObject, GetObjectMetadata])])
    );
}

#[test]
fn aliasing_passing_and_field_access_are_rejected() {
    let app = app(&[
        ("users/encore.service.json", service("users")),
        ("users/Cargo.toml", package("users", STORAGE_DEP)),
        (
            "users/src/main.rs",
            r#"use encore::objects::Bucket;
use storage::UPLOADS;

fn helper(_: &Bucket) {}

fn main() {
    let alias = &UPLOADS;
    helper(&UPLOADS);
    let name = UPLOADS.name;
}
"#
            .to_string(),
        ),
    ]);
    let diags = app.diagnostics();
    let invalid: Vec<&Diagnostic> = diags
        .iter()
        .filter(|d| d.code == ErrorCode::InvalidResourceUsage)
        .collect();
    assert_eq!(invalid.len(), 3, "{diags:#?}");
}

#[test]
fn a_usage_outside_any_service_is_rejected() {
    let mut files = storage();
    files[2]
        .1
        .push_str("\npub async fn save() {\n    UPLOADS.upload(\"x\", vec![]).await;\n}\n");
    let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
    let app = App::new(&files);
    assert_eq!(app.codes(), vec![ErrorCode::ResourceUsedOutsideService]);
}

#[test]
fn a_named_bind_uses_the_resource_it_names() {
    let app = app(&[
        ("users/encore.service.json", service("users")),
        ("users/Cargo.toml", package("users", "")),
        (
            "users/src/main.rs",
            "use encore::storage::postgres::Database;\n\n\
             static DB: Database = Database::new(\"users\");\n\nfn main() {}\n"
                .to_string(),
        ),
        ("billing/encore.service.json", service("billing")),
        ("billing/Cargo.toml", package("billing", "")),
        (
            "billing/src/main.rs",
            r#"use encore::objects::Bucket;
use encore::storage::postgres::Database;

static USERS: Database = Database::named("users");
static NOPE: Bucket = Bucket::named("nope");

async fn charge() {
    USERS.execute("update users set paid = true", &[]).await;
}

fn main() {}
"#
            .to_string(),
        ),
    ]);
    assert_eq!(
        app.ops()["billing"],
        ops([("users", &[DatabaseRead, DatabaseWrite])])
    );
    assert_eq!(app.codes(), vec![ErrorCode::UnknownNamedResource]);
}

/// A `db` library package (no service) declaring the databases `names`, each
/// bound to its name in upper case.
fn databases(names: &[&str]) -> Vec<(&'static str, String)> {
    let statics: String = names
        .iter()
        .map(|name| {
            format!(
                "pub static {}: Database = Database::new(\"{name}\");\n",
                name.to_uppercase()
            )
        })
        .collect();
    vec![
        ("db/Cargo.toml", package("db", "")),
        (
            "db/src/lib.rs",
            format!("use encore::storage::postgres::Database;\n\n{statics}"),
        ),
    ]
}

const DB_DEP: &str = "db = { path = \"../db\" }\n";

#[test]
fn a_database_handle_grants_its_privileges() {
    let mut files = databases(&["reports", "users", "audit", "plain"]);
    files.extend([
        ("api/encore.service.json", service("api")),
        ("api/Cargo.toml", package("api", DB_DEP)),
        (
            "api/src/main.rs",
            r#"use db::{AUDIT, PLAIN, REPORTS, USERS};
use encore::storage::postgres::{DatabaseRef, Queryable};

// A handle in a `static` is the usage, where it is made.
static READER: DatabaseRef = REPORTS.read();

async fn count(db: &impl Queryable) {
    db.query_one("select count(*) from t", &[]).await;
}

async fn run() {
    count(&READER).await;
    count(&REPORTS.read_primary()).await;
    count(&USERS.write()).await;
    count(&AUDIT.admin()).await;
    // Every method of the database itself uses it as a writer.
    PLAIN.query_one("select 1", &[]).await;
    PLAIN.batch_execute("analyze").await;
    PLAIN.build_transaction().read_only(true).start().await;
    PLAIN.acquire().await;
    PLAIN.connection_string();
}

fn main() {}
"#
            .to_string(),
        ),
    ]);
    let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
    let app = App::new(&files);

    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["api"],
        ops([
            ("audit", &[DatabaseRead, DatabaseWrite, DatabaseAdmin]),
            ("plain", &[DatabaseRead, DatabaseWrite]),
            ("reports", &[DatabaseRead]),
            ("users", &[DatabaseRead, DatabaseWrite]),
        ])
    );
}

#[test]
fn a_database_cannot_be_passed_without_a_handle() {
    let mut files = databases(&["users"]);
    files.extend([
        ("api/encore.service.json", service("api")),
        ("api/Cargo.toml", package("api", DB_DEP)),
        (
            "api/src/main.rs",
            r#"use db::USERS;
use encore::storage::postgres::Database;

fn helper(_: &Database) {}

fn main() {
    helper(&USERS);
    USERS.migrations("./migrations");
}
"#
            .to_string(),
        ),
    ]);
    let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
    let app = App::new(&files);
    // Passing the Bind, and an option outside the declaration.
    assert_eq!(
        app.codes(),
        vec![
            ErrorCode::InvalidResourceUsage,
            ErrorCode::InvalidResourceUsage
        ]
    );
}

#[test]
fn a_subscription_receives_for_its_service() {
    let app = app(&[
        ("users/encore.service.json", service("users")),
        ("users/Cargo.toml", package("users", "")),
        (
            "users/src/lib.rs",
            "use encore::pubsub::Topic;\n\n\
             pub static SIGNUPS: Topic<Signup> = Topic::new(\"signups\");\n\n\
             pub struct Signup;\n"
                .to_string(),
        ),
        ("mailer/encore.service.json", service("mailer")),
        (
            "mailer/Cargo.toml",
            package("mailer", "users = { path = \"../users\" }\n"),
        ),
        (
            "mailer/src/main.rs",
            r#"use encore::pubsub::Subscription;

static WELCOME: Subscription<Signup> = Subscription::new(&users::SIGNUPS, "welcome", welcome);

fn main() {}
"#
            .to_string(),
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(app.ops()["mailer"], ops([("signups.welcome", &[Receive])]));
}

#[test]
fn publishing_is_recorded_and_reading_it_back_or_delivering_it_in_a_test_is_not() {
    let app = app(&[
        ("users/encore.service.json", service("users")),
        ("users/Cargo.toml", package("users", "")),
        (
            "users/src/main.rs",
            r#"use encore::pubsub::{BatchMessage, Message, OrderedTopic, PublishOptions, Subscription, Topic};
use encore::testing;

static SIGNUPS: Topic<Signup> = Topic::new("signups");
static CHANGES: OrderedTopic<Signup> = OrderedTopic::new("changes");
static QUIET: Topic<Signup> = Topic::new("quiet");
static IMPORTS: Topic<Signup> = Topic::new("imports");
static WELCOME: Subscription<Signup> = Subscription::new(&QUIET, "welcome", |msg| Box::pin(welcome(msg)));

struct Signup;

async fn welcome(_: Message<Signup>) -> Result<(), encore::Error> { Ok(()) }

async fn signed_up() {
    SIGNUPS.publish_with(&Signup, PublishOptions::default()).await;
    CHANGES.publish(&Signup, "ada").await;
    IMPORTS.publish_batch(&[BatchMessage::new(&Signup)]).await;
}

async fn a_test() {
    // Granted nothing: a test reads what it published itself.
    let _ = testing::published(&QUIET);
    let _ = encore::testing::published(&SIGNUPS);
    let _ = QUIET.name();
    // Or hands it to a subscription: nothing either.
    let _ = testing::deliver(&WELCOME).await;
}

fn main() {}
"#
            .to_string(),
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["users"],
        ops([
            ("changes", &[Publish]),
            ("imports", &[Publish]),
            // Declaring it: the service receives its messages.
            ("quiet.welcome", &[Receive]),
            ("signups", &[Publish])
        ])
    );
}

#[test]
fn reading_a_secret_is_recorded() {
    let app = app(&[
        ("users/encore.service.json", service("users")),
        ("users/Cargo.toml", package("users", "")),
        (
            "users/src/main.rs",
            r#"use encore::secrets::Secret;
use encore::testing;

static API_KEY: Secret = Secret::new("APIKey").shared();
static SIGNING: Secret<String> = Secret::new("SigningKey");
static LICENSE: Secret = Secret::new("License").global();
static UNREAD: Secret = Secret::new("Unread").shared();

fn main() {
    let _ = API_KEY.value();
    let _ = SIGNING.value();
    let _ = LICENSE.value();
    let _ = UNREAD.name();
    // A test's own value for a secret is not a read of it.
    let _ = testing::set_secret(&UNREAD, "for the test");
}
"#
            .to_string(),
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["users"],
        ops([
            ("APIKey", &[ReadSecret]),
            ("License", &[ReadSecret]),
            ("SigningKey", &[ReadSecret]),
        ])
    );

    // In the metadata, a global secret's reads are not usages: every service
    // has it.
    let metadata = queries::app_metadata(&app.db, app.ws);
    let usage = usage_records(&app.db, app.ws).clone();
    let proto =
        encore_parser::app_metadata_to_proto(&metadata, &usage, &[], &[], &Default::default()).data;
    let resources = proto.resources.expect("the app's resources");
    let users = resources.services.get("users").expect("the users service");
    let mut recorded: Vec<String> = users
        .def
        .as_ref()
        .and_then(|def| def.resource_usage.as_ref())
        .expect("its usage")
        .secrets
        .iter()
        .map(|usage| usage.secret.clone())
        .collect();
    recorded.sort();
    assert_eq!(recorded, ["APIKey", "users.SigningKey"]);
}

/// A `telemetry` library package (no service), with a global and a shared
/// metric.
fn telemetry(body: &str) -> Vec<(&'static str, String)> {
    vec![
        ("telemetry/Cargo.toml", package("telemetry", "")),
        (
            "telemetry/src/lib.rs",
            format!(
                "pub static REQUESTS: encore::metrics::Counter =\n    \
                 encore::metrics::Counter::new(\"requests\").global();\n\
                 pub static SIGNUPS: encore::metrics::Counter =\n    \
                 encore::metrics::Counter::new(\"signups\").shared();\n\n\
                 {body}\n"
            ),
        ),
    ]
}

const TELEMETRY_DEP: &str = "telemetry = { path = \"../telemetry\" }\n";

#[test]
fn recording_to_a_shared_metric_is_recorded() {
    let mut files = telemetry("pub fn handled() {\n    REQUESTS.increment();\n}");
    files.extend([
        ("users/encore.service.json", service("users")),
        ("users/Cargo.toml", package("users", TELEMETRY_DEP)),
        (
            "users/src/main.rs",
            r#"use encore::metrics::{Counter, CounterGroup, Histogram, Labels, UpDownCounter};

#[derive(Labels)]
struct Plan {
    paid: bool,
}

static LOGINS: Counter = Counter::new("logins");
static ONLINE: UpDownCounter = UpDownCounter::new("online");
static BY_PLAN: CounterGroup<Plan> = CounterGroup::new("logins_by_plan");
static LATENCY: Histogram = Histogram::new("login_latency");

fn main() {
    LOGINS.increment();
    BY_PLAN.with(&Plan { paid: true }).increment();
    LATENCY.record(0.2);
    ONLINE.decrement();
    telemetry::SIGNUPS.increment();
    telemetry::REQUESTS.add(2);
    // Handed to other code, a metric is recorded to there.
    count(BY_PLAN.reference());
    // Naming a metric is not recording to it.
    let _ = LATENCY.name();
}
"#
            .to_string(),
        ),
        ("billing/encore.service.json", service("billing")),
        ("billing/Cargo.toml", package("billing", TELEMETRY_DEP)),
        (
            "billing/src/main.rs",
            r#"use encore::metrics::Gauge;
use telemetry::SIGNUPS;

// Another service's metric of the same name is another metric.
static LOGINS: Gauge = Gauge::new("logins");

fn main() {
    LOGINS.set(3);
    // The only use billing makes of it.
    note(SIGNUPS.reference());
    let _ = LOGINS.name();
}
"#
            .to_string(),
        ),
    ]);
    let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
    let app = App::new(&files);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["users"],
        ops([
            ("login_latency", &[RecordMetric]),
            ("logins", &[RecordMetric]),
            ("logins_by_plan", &[RecordMetric]),
            ("online", &[RecordMetric]),
            ("requests", &[RecordMetric]),
            ("signups", &[RecordMetric]),
        ])
    );

    // In the metadata only a shared metric's recordings are usages: a
    // service's own are its alone, and a global one is everyone's.
    let metadata = queries::app_metadata(&app.db, app.ws);
    let usage = usage_records(&app.db, app.ws).clone();
    let proto =
        encore_parser::app_metadata_to_proto(&metadata, &usage, &[], &[], &Default::default()).data;
    let resources = proto.resources.expect("the app's resources");
    let mut declared: Vec<&str> = resources.metrics.keys().map(String::as_str).collect();
    declared.sort();
    assert_eq!(
        declared,
        [
            "billing.logins",
            "requests",
            "signups",
            "users.login_latency",
            "users.logins",
            "users.logins_by_plan",
            "users.online",
        ]
    );
    for service in ["users", "billing"] {
        let recorded: Vec<&str> = resources.services[service]
            .def
            .as_ref()
            .and_then(|def| def.resource_usage.as_ref())
            .expect("its usage")
            .metrics
            .iter()
            .map(|usage| usage.metric.as_str())
            .collect();
        assert_eq!(recorded, ["signups"], "{service}");
    }
}

/// A service that cannot import a shared or global metric's declaration
/// binds it by name; its recordings are its own.
#[test]
fn a_named_metric_is_recorded_to_by_the_binding_service() {
    let mut files = telemetry("");
    files.extend([
        ("payments/encore.service.json", service("payments")),
        ("payments/Cargo.toml", package("payments", "")),
        (
            "payments/src/main.rs",
            r#"use encore::metrics::Counter;

static SIGNUPS: Counter = Counter::named("signups");
static REQUESTS: Counter = Counter::named("requests");

fn main() {
    SIGNUPS.increment();
    REQUESTS.increment();
}
"#
            .to_string(),
        ),
    ]);
    let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
    let app = App::new(&files);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["payments"],
        ops([("requests", &[RecordMetric]), ("signups", &[RecordMetric])])
    );

    // A named metric declares nothing; only a shared one's recordings are
    // usages.
    let metadata = queries::app_metadata(&app.db, app.ws);
    let usage = usage_records(&app.db, app.ws).clone();
    let proto =
        encore_parser::app_metadata_to_proto(&metadata, &usage, &[], &[], &Default::default()).data;
    let resources = proto.resources.expect("the app's resources");
    let declared: Vec<&str> = resources.metrics.keys().map(String::as_str).collect();
    assert_eq!(declared, ["requests", "signups"]);
    let recorded: Vec<&str> = resources.services["payments"]
        .def
        .as_ref()
        .and_then(|def| def.resource_usage.as_ref())
        .expect("its usage")
        .metrics
        .iter()
        .map(|usage| usage.metric.as_str())
        .collect();
    assert_eq!(recorded, ["signups"]);
}

/// A named metric is a shared or global one the app declares, of the kind
/// and labels the Bind states, and configured and scoped where it is
/// declared.
#[test]
fn a_named_metric_is_its_declaration() {
    let mut files = telemetry(
        "use encore::metrics::{CounterGroup, Labels};\n\n\
         #[derive(Labels)]\npub struct Plan {\n    pub paid: bool,\n}\n\n\
         pub static BY_PLAN: CounterGroup<Plan> = CounterGroup::new(\"by_plan\").shared();",
    );
    files.extend([
        ("users/encore.service.json", service("users")),
        ("users/Cargo.toml", package("users", "")),
        (
            "users/src/main.rs",
            "use encore::metrics::Counter;\n\n\
             static LOGINS: Counter = Counter::new(\"logins\");\n\n\
             fn main() {\n    LOGINS.increment();\n}\n"
                .to_string(),
        ),
        ("payments/encore.service.json", service("payments")),
        ("payments/Cargo.toml", package("payments", "")),
        (
            "payments/src/main.rs",
            r#"use encore::metrics::*;

#[derive(Labels)]
struct Tier {
    tier: &'static str,
}

static A: Counter = Counter::named("signups");
static B: Histogram = Histogram::named("signups");
static C: CounterGroup<Tier> = CounterGroup::named("signups");
static D: CounterGroup<Tier> = CounterGroup::named("by_plan");
static E: Counter = Counter::named("logins");
static F: Counter = Counter::named("nope");
static G: Counter = Counter::named("signups").global();
static H: Counter = Counter::named("signups").unit("{user}");

fn main() {}
"#
            .to_string(),
        ),
    ]);
    let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
    let app = App::new(&files);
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
                "`global` cannot be set on `Counter::named`; configure options where the metric is declared"
                    .to_string()
            ),
            (
                InvalidConstructorArguments,
                "`unit` cannot be set on `Counter::named`; configure options where the metric is declared"
                    .to_string()
            ),
            (
                UnknownNamedResource,
                "metric \"by_plan\" is bound by name with labels [tier], but was declared with \
                 [paid]"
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
                "metric \"signups\" is bound by name as a counter group, but was declared as a \
                 shared counter"
                    .to_string()
            ),
            (
                UnknownNamedResource,
                "metric \"signups\" is bound by name as a histogram, but was declared as a \
                 shared counter"
                    .to_string()
            ),
            (
                UnknownNamedResource,
                "no metric named \"nope\" is declared in this app".to_string()
            ),
        ]
    );
}

#[test]
fn a_metric_is_recorded_to_only_where_its_scope_reaches() {
    // A shared metric recorded to outside any service, and a service's own
    // declared outside one.
    let mut files = telemetry(
        "use encore::metrics::Counter;\n\n\
         static ORPHAN: Counter = Counter::new(\"orphan\");\n\n\
         pub fn signed_up() {\n    SIGNUPS.increment();\n}",
    );
    files.extend([
        ("users/encore.service.json", service("users")),
        ("users/Cargo.toml", package("users", "")),
        (
            "users/src/lib.rs",
            "use encore::metrics::Counter;\n\n\
             pub static LOGINS: Counter = Counter::new(\"logins\");\n\
             // A global metric already has the name.\n\
             pub static REQUESTS: Counter = Counter::new(\"requests\");\n\n\
             // Passed on as a value rather than by `reference()`.\n\
             pub fn pass() {\n    take(&LOGINS);\n}\n"
                .to_string(),
        ),
        ("billing/encore.service.json", service("billing")),
        (
            "billing/Cargo.toml",
            package("billing", "users = { path = \"../users\" }\n"),
        ),
        (
            "billing/src/main.rs",
            "fn main() {\n    users::LOGINS.increment();\n}\n".to_string(),
        ),
    ]);
    let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
    let app = App::new(&files);
    let mut found: Vec<(ErrorCode, String)> = app
        .diagnostics()
        .into_iter()
        .map(|d| (d.code, d.message))
        .collect();
    found.sort_by(|a, b| a.1.cmp(&b.1));
    let messages: Vec<&str> = found.iter().map(|(_, m)| m.as_str()).collect();
    assert_eq!(found.len(), 5, "{messages:#?}");
    assert!(
        messages[0].contains("a metric can only be used by calling its methods")
            && messages[0].ends_with("to pass it to other code, use `.reference()` instead"),
        "{messages:#?}"
    );
    assert_eq!(found[0].0, ErrorCode::InvalidResourceUsage);
    let (found, messages) = (&found[1..], &messages[1..]);
    assert!(
        messages[0].contains("\"logins\" belongs to service \"users\""),
        "{messages:#?}"
    );
    assert_eq!(found[0].0, ErrorCode::InvalidResourceUsage);
    assert!(
        messages[1].contains("\"orphan\" must be declared inside a service"),
        "{messages:#?}"
    );
    assert_eq!(found[1].0, ErrorCode::InvalidResourceBinding);
    assert!(
        messages[2].contains("\"requests\" is already defined as a shared or global metric"),
        "{messages:#?}"
    );
    assert_eq!(found[2].0, ErrorCode::DuplicateResource);
    assert!(
        messages[3].contains("\"signups\" cannot be recorded outside any service"),
        "{messages:#?}"
    );
    assert_eq!(found[3].0, ErrorCode::InvalidResourceUsage);
}

#[test]
fn resources_must_be_module_level_statics() {
    let app = App::new(&[
        ("lib/Cargo.toml", &package("lib", "")),
        (
            "lib/src/lib.rs",
            r#"use encore::objects::Bucket;

const fn wrap(b: Bucket) -> Bucket { b }

static WRAPPED: Bucket = wrap(Bucket::new("wrapped"));

fn make() {
    static INNER: Bucket = Bucket::new("inner");
}
"#,
        ),
    ]);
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
    let main = "use storage::UPLOADS;\n\nasync fn save() {\n    UPLOADS.upload(\"a\", vec![]).await;\n}\n\nfn main() {}\n";
    let mut app = app(&[
        ("users/encore.service.json", service("users")),
        ("users/Cargo.toml", package("users", STORAGE_DEP)),
        ("users/src/main.rs", main.to_string()),
    ]);
    let _ = app.usage();
    let _ = usage_records(&app.db, app.ws);
    app.db.take_events();

    app.edit(
        "users/src/main.rs",
        &main.replace("async fn", "\n\nasync fn"),
    );
    let _ = app.usage();
    let records = usage_records(&app.db, app.ws).clone();
    let ran = executed_queries(&app.db, &app.db.take_events());
    let count = |name: &str| ran.iter().filter(|q| *q == name).count();
    assert_eq!(count("rs_resolved_uses"), 0, "{ran:?}");
    assert_eq!(count("app_usage"), 0, "{ran:?}");
    assert_eq!(count("usage_records"), 1, "{ran:?}");
    assert_eq!(
        records[0].location.line_start, 6,
        "the record moved with it"
    );
}

#[test]
fn every_bucket_method_records_its_own_operation() {
    let app = app(&[
        ("users/encore.service.json", service("users")),
        ("users/Cargo.toml", package("users", STORAGE_DEP)),
        (
            "users/src/main.rs",
            r#"
use std::time::Duration;

use storage::UPLOADS;

async fn all() {
    UPLOADS.list().prefix("a/").await;
    UPLOADS.attrs("a").await;
    UPLOADS.upload("a", vec![]).content_type("text/plain").await;
    UPLOADS.download("a").range(0..10).await;
    UPLOADS.remove("a").await;
    UPLOADS.signed_upload_url("a").await;
    UPLOADS.signed_download_url("a").ttl(Duration::from_secs(60)).await;
    UPLOADS.public_url("a");
}

fn main() {}
"#
            .to_string(),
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
                GetObjectMetadata,
                DeleteObject,
                GetPublicUrl,
                SignedUploadUrl,
                SignedDownloadUrl,
            ],
        )])
    );
}

#[test]
fn a_method_the_bucket_does_not_have_is_rejected() {
    let app = app(&[
        ("users/encore.service.json", service("users")),
        ("users/Cargo.toml", package("users", STORAGE_DEP)),
        (
            "users/src/main.rs",
            "use storage::UPLOADS;\n\nfn main() {\n    let _ = UPLOADS.object(\"a\");\n}\n"
                .to_string(),
        ),
    ]);
    assert_eq!(app.codes(), vec![ErrorCode::InvalidResourceUsage]);
}

#[test]
fn a_reference_records_the_permissions_it_names() {
    let app = app(&[
        ("users/encore.service.json", service("users")),
        ("users/Cargo.toml", package("users", STORAGE_DEP)),
        (
            "users/src/main.rs",
            r#"use encore::objects::{perms, BucketRef, Uploader};
use storage::UPLOADS;

static AVATARS: BucketRef<(perms::Uploader, perms::Lister)> =
    UPLOADS.reference::<(perms::Uploader, perms::Lister)>();

async fn save(bucket: &impl Uploader) {
    bucket.upload("a", vec![]).await;
}

async fn run() {
    // A reference is a value like any other: passing it is not a usage.
    save(&AVATARS).await;
    let remover = UPLOADS.reference::<encore::objects::perms::Remover>();
    remover.remove("a").await;
}

fn main() {}
"#
            .to_string(),
        ),
        ("billing/encore.service.json", service("billing")),
        ("billing/Cargo.toml", package("billing", STORAGE_DEP)),
        (
            "billing/src/main.rs",
            r#"use encore::objects;
use encore::objects::perms::*;
use encore::objects::perms::PublicUrler as Public;
use storage::UPLOADS;

fn main() {
    let rw = UPLOADS.reference::<objects::perms::ReadWriter>();
    let both = UPLOADS.reference::<((Downloader), Public)>();
}
"#
            .to_string(),
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    let got = app.ops();
    assert_eq!(
        got["users"],
        ops([("uploads", &[ListObjects, WriteObject, DeleteObject])])
    );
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
                GetPublicUrl,
                SignedUploadUrl,
                SignedDownloadUrl,
            ],
        )])
    );
}

#[test]
fn a_reference_must_name_sdk_permissions() {
    let app = app(&[
        ("users/encore.service.json", service("users")),
        ("users/Cargo.toml", package("users", STORAGE_DEP)),
        (
            "users/src/main.rs",
            r#"use encore::objects::perms;
use storage::UPLOADS;

type Mine = perms::Uploader;

fn main() {
    let none: encore::objects::BucketRef<perms::Uploader> = UPLOADS.reference();
    let alias = UPLOADS.reference::<Mine>();
    let empty = UPLOADS.reference::<()>();
    let other = UPLOADS.reference::<(perms::Lister, String)>();
    let wrong = UPLOADS.reference::<encore::pubsub::Publisher>();
}
"#
            .to_string(),
        ),
    ]);
    let diags = app.diagnostics();
    let messages: Vec<&str> = diags.iter().map(|d| d.message.as_str()).collect();
    assert_eq!(
        app.codes(),
        vec![ErrorCode::InvalidResourceRef; 5],
        "{messages:#?}"
    );
    assert!(messages[0].contains("type argument"), "{messages:#?}");
    assert!(
        messages[2].contains("does not specify any permissions"),
        "{messages:#?}"
    );
    assert!(
        messages[4].contains("not a valid resource reference permission"),
        "{messages:#?}"
    );
}

#[test]
fn a_topic_reference_records_publishing() {
    let app = app(&[
        ("users/encore.service.json", service("users")),
        ("users/Cargo.toml", package("users", "")),
        (
            "users/src/main.rs",
            r#"use encore::pubsub::{perms, BatchMessage, OrderedTopic, Publisher, Topic, TopicRef};

static SIGNUPS: Topic<Signup> = Topic::new("signups");
static CHANGES: OrderedTopic<Signup> = OrderedTopic::new("changes");

static NOTIFY: TopicRef<perms::Publisher, Signup> = SIGNUPS.reference::<perms::Publisher>();

struct Signup;

async fn notify(topic: &impl Publisher<Signup>) {
    topic.publish(&Signup).await;
    topic.publish_batch(&[BatchMessage::new(&Signup)]).await;
}

async fn run() {
    // A reference is a value like any other: passing it, and publishing
    // through it, is not a usage of its own.
    notify(&NOTIFY).await;
    NOTIFY.publish(&Signup).await;
    let apply = CHANGES.reference::<encore::pubsub::perms::Publisher>();
    apply.publish(&Signup, "ada").await;
}

fn main() {}
"#
            .to_string(),
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["users"],
        ops([("changes", &[Publish]), ("signups", &[Publish])])
    );
}

#[test]
fn a_topic_reference_must_name_a_topic_permission() {
    let app = app(&[
        ("users/encore.service.json", service("users")),
        ("users/Cargo.toml", package("users", STORAGE_DEP)),
        (
            "users/src/main.rs",
            r#"use encore::pubsub::{perms, Topic};
use storage::UPLOADS;

static SIGNUPS: Topic<Signup> = Topic::new("signups");

struct Signup;

type Mine = perms::Publisher;

fn main() {
    let none: encore::pubsub::TopicRef<perms::Publisher, Signup> = SIGNUPS.reference();
    let alias = SIGNUPS.reference::<Mine>();
    let bucket = SIGNUPS.reference::<encore::objects::perms::Uploader>();
    let topic = UPLOADS.reference::<perms::Publisher>();
}
"#
            .to_string(),
        ),
    ]);
    let diags = app.diagnostics();
    let messages: Vec<&str> = diags.iter().map(|d| d.message.as_str()).collect();
    assert_eq!(
        app.codes(),
        vec![ErrorCode::InvalidResourceRef; 4],
        "{messages:#?}"
    );
    assert!(
        messages[0].contains("SIGNUPS.reference::<perms::Publisher>()"),
        "{messages:#?}"
    );
    assert!(messages[1].contains("`perms::Publisher`"), "{messages:#?}");
    assert!(
        messages[2].contains("not a valid permission for a topic"),
        "{messages:#?}"
    );
    assert!(
        messages[3].contains("not a valid permission for a bucket"),
        "{messages:#?}"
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
    let app = app(&[
        ("users/encore.service.json", service("users")),
        ("users/Cargo.toml", package("users", "")),
        (
            "users/src/lib.rs",
            "use encore::pubsub::Topic;\n\n\
             pub static SIGNUPS: Topic<Signup> = Topic::new(\"signups\");\n\n\
             pub struct Signup;\n"
                .to_string(),
        ),
        ("mailer/encore.service.json", service("mailer")),
        ("mailer/Cargo.toml", package("mailer", "")),
        (
            "mailer/src/main.rs",
            r#"use encore::pubsub::{Subscription, Topic};

#[derive(serde::Serialize)]
struct Signup;

static NEW_USERS: Topic<Signup> = Topic::named("signups");

#[encore::pubsub::register]
static WELCOME: Subscription<Signup> = Subscription::new(&NEW_USERS, "welcome", welcome).max_attempts(3);

async fn resend() {
    NEW_USERS.publish(&Signup).await;
}

fn main() {}
"#
            .to_string(),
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
fn a_named_resources_name_must_be_a_string_literal() {
    let app = app(&[
        ("mailer/encore.service.json", service("mailer")),
        ("mailer/Cargo.toml", package("mailer", "")),
        (
            "mailer/src/main.rs",
            r#"use encore::pubsub::Topic;

struct Signup;

const NAME: &str = "signups";

static NEW_USERS: Topic<Signup> = Topic::named(NAME);

fn main() {}
"#
            .to_string(),
        ),
    ]);
    assert_eq!(app.codes(), vec![ErrorCode::InvalidConstructorArguments]);
}

#[test]
fn a_named_call_must_initialize_a_module_level_static() {
    let app = app(&[
        ("mailer/encore.service.json", service("mailer")),
        ("mailer/Cargo.toml", package("mailer", "")),
        (
            "mailer/src/main.rs",
            r#"use encore::objects::Bucket;
use encore::pubsub::Topic;

struct Signup;

const fn wrap(b: Bucket) -> Bucket { b }

static WRAPPED: Bucket = wrap(Bucket::named("wrapped"));

fn make() {
    static INNER: Bucket = Bucket::named("inner");
    let signups: Topic<Signup> = Topic::named("signups");
}

fn main() {}
"#
            .to_string(),
        ),
    ]);
    let diags = app.diagnostics();
    assert_eq!(
        app.codes(),
        vec![ErrorCode::InvalidResourceBinding; 3],
        "{diags:#?}"
    );
    assert!(
        diags
            .iter()
            .any(|d| d.message == "`Topic::named` must initialize a module-level `static`"),
        "{diags:#?}"
    );
}

#[test]
fn fully_qualified_paths_need_no_use() {
    let app = app(&[
        ("users/encore.service.json", service("users")),
        ("users/Cargo.toml", package("users", "")),
        (
            "users/src/main.rs",
            r#"static AVATARS: encore::objects::Bucket = encore::objects::Bucket::new("avatars");

static UPLOADS: encore::objects::Bucket = encore::objects::Bucket::named("uploads");

async fn save() {
    AVATARS.download("a").await;
    UPLOADS.upload("a", vec![]).await;
}

fn main() {}
"#
            .to_string(),
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["users"],
        ops([
            ("avatars", &[ReadObjectContents]),
            ("uploads", &[WriteObject]),
        ])
    );
}

/// A `kv` library package (no service) declaring the Redis databases `names`,
/// each bound to its name in upper case.
fn redis_databases(names: &[&str]) -> Vec<(&'static str, String)> {
    let statics: String = names
        .iter()
        .map(|name| {
            format!(
                "pub static {}: Database = Database::new(\"{name}\");\n",
                name.to_uppercase()
            )
        })
        .collect();
    vec![
        ("kv/Cargo.toml", package("kv", "")),
        (
            "kv/src/lib.rs",
            format!("use encore::storage::redis::Database;\n\n{statics}"),
        ),
    ]
}

const KV_DEP: &str = "kv = { path = \"../kv\" }\n";

/// An app whose `api` service's `main.rs` is `main`, using the Redis databases
/// `names`.
fn redis_app(names: &[&str], main: &str) -> App {
    let mut files = redis_databases(names);
    files.extend([
        ("api/encore.service.json", service("api")),
        ("api/Cargo.toml", package("api", KV_DEP)),
        ("api/src/main.rs", main.to_string()),
    ]);
    let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
    App::new(&files)
}

/// The command is read off the call, so a service that only reads strings is
/// granted that and nothing more.
#[test]
fn a_redis_command_records_its_family_and_whether_it_writes() {
    let app = redis_app(
        &["sessions", "events", "counters", "chat"],
        r#"use kv::{CHAT, COUNTERS, EVENTS, SESSIONS};

async fn run() {
    let _: Option<String> = SESSIONS.string().get("name").await.unwrap();
    SESSIONS.generic().ttl("name").await;
    EVENTS.stream().xadd("log", "*", &[("k", "v")]).await;
    EVENTS.stream().xrange("log", "-", "+").await;
    COUNTERS.string().incr("hits", 1).await;
    COUNTERS.sorted_set().zadd("top", "a", 1.0).await;
    CHAT.pubsub().publish("room", "hi").await;
    CHAT.pubsub().subscribe("room").await;
    // A scan is a read like any other.
    SESSIONS.hash().hscan::<(String, String)>("user", Default::default());
}

fn main() {}
"#,
    );

    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["api"],
        ops([
            ("chat", &[RedisSubscribe, RedisPublish]),
            ("counters", &[RedisStringWrite, RedisSortedSetWrite]),
            ("events", &[RedisStreamRead, RedisStreamWrite]),
            (
                "sessions",
                &[RedisGenericRead, RedisStringRead, RedisHashRead]
            ),
        ])
    );
}

/// What is called on a handle, a transaction or a connection is not seen where
/// it is made, so making one is granted every family.
#[test]
fn a_redis_handle_grants_every_family() {
    let app = redis_app(
        &["reports", "ledger", "queue", "locks", "raw"],
        r#"use encore::storage::redis::{DatabaseRef, ReadOnlyDatabaseRef, Script};
use kv::{LEDGER, LOCKS, QUEUE, RAW, REPORTS};

// A handle in a `static` is the usage, where it is made.
static READER: ReadOnlyDatabaseRef = REPORTS.read();
static RELEASE: Script = Script::new("return 0");

async fn total(db: ReadOnlyDatabaseRef) {
    db.string().get::<i64>("total").await;
}

async fn append(db: DatabaseRef) {
    db.list().rpush("log", "x").await;
}

async fn run() {
    total(READER).await;
    // A group reached through a handle is the handle's business.
    REPORTS.read_primary().string().get::<i64>("total").await;
    append(QUEUE.write()).await;
    let mut tx = LEDGER.transaction();
    tx.string().incr("balance", 1);
    LOCKS.script(&RELEASE).key("job").invoke::<i64>().await;
    RAW.connection_string();
}

fn main() {}
"#,
    );

    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["api"],
        ops([
            ("ledger", &[RedisRead, RedisWrite]),
            ("locks", &[RedisRead, RedisWrite]),
            ("queue", &[RedisRead, RedisWrite]),
            ("raw", &[RedisRead, RedisWrite]),
            ("reports", &[RedisRead]),
        ])
    );
}

/// A group that is not called on directly says nothing about what it will be
/// used for. The report says how to do it instead.
#[test]
fn a_redis_command_group_must_be_called_on_directly() {
    let app = redis_app(
        &["sessions"],
        r#"use encore::storage::redis::stream;
use kv::SESSIONS;

fn helper(_: stream::Commands<'_>) {}

async fn run() {
    let strings = SESSIONS.string();
    helper(SESSIONS.stream());
    // And a command the SDK does not have.
    SESSIONS.string().frobnicate("k").await;
}

fn main() {}
"#,
    );

    let diagnostics = app.diagnostics();
    assert_eq!(
        app.codes(),
        vec![
            ErrorCode::InvalidResourceUsage,
            ErrorCode::InvalidResourceUsage,
            ErrorCode::InvalidResourceUsage,
        ],
        "{diagnostics:#?}"
    );
    assert!(
        diagnostics[0]
            .message
            .contains("a command must be called directly on `string`"),
        "{}",
        diagnostics[0].message
    );
    assert!(
        diagnostics[0].message.contains("`DB.write()`"),
        "{}",
        diagnostics[0].message
    );
    assert!(
        diagnostics[2]
            .message
            .contains("`frobnicate` in the `string` family is not a Redis database command"),
        "{}",
        diagnostics[2].message
    );
}

/// A macro is not expanded, but what it is given mostly reads as code, and a
/// resource used there is used: as an argument, in a block, on either side of
/// a `select!` arm, or in the setup of a `fixture!`.
#[test]
fn usages_inside_macros_are_recorded() {
    let app = redis_app(
        &["sessions", "events", "counters", "chat", "locks"],
        r#"use kv::{CHAT, COUNTERS, EVENTS, LOCKS, SESSIONS};

encore::fixture! {
    /// Seeded.
    pub static SEEDED for mod = async {
        LOCKS.string().set("held", 1).await?;
        Ok(())
    };
}

async fn run() {
    println!("{}", SESSIONS.string().get::<String>("name").await.unwrap());
    let _ = tokio::join!(
        EVENTS.stream().xadd("log", "*", &[("k", "v")]),
        async { COUNTERS.string().incr("hits", 1).await },
    );
    tokio::select! {
        message = CHAT.pubsub().subscribe("room") => {
            assert!(SESSIONS.generic().exists("name").await.unwrap());
        }
        else => {}
    }
}

fn main() {}
"#,
    );

    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["api"],
        ops([
            ("chat", &[RedisSubscribe]),
            ("counters", &[RedisStringWrite]),
            ("events", &[RedisStreamWrite]),
            ("locks", &[RedisStringWrite]),
            ("sessions", &[RedisGenericRead, RedisStringRead]),
        ])
    );
}

/// A usage that would be rejected outside a macro is rejected inside one, and
/// a `macro_rules!` definition, which is a pattern rather than code, is not
/// read at all.
#[test]
fn an_invalid_usage_inside_a_macro_is_rejected() {
    let app = redis_app(
        &["sessions"],
        r#"use kv::SESSIONS;

macro_rules! strings {
    () => {
        SESSIONS.string()
    };
}

async fn run() {
    dbg!(SESSIONS.string());
}

fn main() {}
"#,
    );

    let diagnostics = app.diagnostics();
    assert_eq!(
        app.codes(),
        vec![ErrorCode::InvalidResourceUsage],
        "{diagnostics:#?}"
    );
    assert!(
        diagnostics[0]
            .message
            .contains("a command must be called directly on `string`"),
        "{}",
        diagnostics[0].message
    );
}

/// What a `key: value` entry is given, as in a `json!` object or a macro that
/// takes fields, is read as code: the value of an entry alone or among
/// others, in an object nested in an object or in an array, however its value
/// starts. A `::` path is not cut at its colons, nor a closure's parameter at
/// its type.
#[test]
fn usages_in_the_entries_of_a_macro_are_recorded() {
    let app = redis_app(
        &[
            "flat", "second", "nested", "listed", "pathed", "negated", "closure", "fields",
        ],
        r#"use kv::{CLOSURE, FIELDS, FLAT, LISTED, NEGATED, NESTED, SECOND};
use serde_json::json;

async fn run() {
    let _ = serde_json::json!({ "flat": FLAT.string().get::<String>("k").await.unwrap() });
    let _ = json!({
        "first": 1,
        "second": SECOND.string().incr("k", 1).await.unwrap(),
        "nested": { "deeper": { "value": NESTED.hash().hget::<String>("h", "f").await.unwrap() } },
        "listed": [1, { "item": LISTED.list().lpush("l", "v").await.unwrap() }],
        "pathed": kv::PATHED.set().sadd("s", "m").await.unwrap(),
        "negated":!NEGATED.generic().exists("k").await.unwrap(),
        "closure": |key: &'static str| CLOSURE.string().get::<String>(key),
    });
    let _ = form!(name: "x", owner: FIELDS.stream().xadd("log", "*", &[("k", "v")]));
}

fn main() {}
"#,
    );

    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["api"],
        ops([
            ("closure", &[RedisStringRead]),
            ("fields", &[RedisStreamWrite]),
            ("flat", &[RedisStringRead]),
            ("listed", &[RedisListWrite]),
            ("negated", &[RedisGenericRead]),
            ("nested", &[RedisHashRead]),
            ("pathed", &[RedisSetWrite]),
            ("second", &[RedisStringWrite]),
        ])
    );
}

/// A body of `key:` entries with no separator between them is read, however
/// many there are, and what follows the last is found: a frame for each
/// colon overflowed the stack at about a thousand.
#[test]
fn a_long_run_of_macro_entries_is_read() {
    let keys: String = (0..3_000).map(|i| format!("k{i}: ")).collect();
    let app = redis_app(
        &["sessions"],
        &format!(
            r#"use kv::SESSIONS;

async fn run() {{
    let _ = template!({keys}SESSIONS.string().get::<String>("k").await.unwrap());
}}

fn main() {{}}
"#
        ),
    );

    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(app.ops()["api"], ops([("sessions", &[RedisStringRead])]));
}

/// A field named in a macro's pattern is not a use of a resource of that
/// name: an entry's key that is a lone name is not read.
#[test]
fn a_field_in_a_macros_pattern_is_not_usage() {
    let app = redis_app(
        &["sessions"],
        r#"#![allow(non_snake_case)]

use kv::SESSIONS;

struct Hits {
    SESSIONS: u32,
}

fn busy(hits: &Hits) -> bool {
    matches!(hits, Hits { SESSIONS: ref n } if *n > 0)
}

fn main() {}
"#,
    );

    assert_eq!(app.diagnostics(), Vec::new());
    assert!(app.ops().is_empty(), "{:?}", app.ops());
}

/// The `billing` and `orders` services, which `users` reaches.
fn reached() -> Vec<(&'static str, String)> {
    vec![
        ("billing/encore.service.json", service("billing")),
        ("billing/Cargo.toml", package("billing", "")),
        ("billing/src/main.rs", "fn main() {}\n".to_string()),
        ("orders/encore.service.json", service("orders")),
        ("orders/Cargo.toml", package("orders", "")),
        ("orders/src/main.rs", "fn main() {}\n".to_string()),
    ]
}

#[test]
fn a_service_named_in_code_is_a_dependency() {
    let mut files = reached();
    files.extend([
        (
            "users/encore.service.json",
            r#"{ "name": "users", "lang": "rust", "clients": ["billing"] }"#.to_string(),
        ),
        ("users/Cargo.toml", package("users", "")),
        (
            "users/src/main.rs",
            r#"use encore::env;

fn main() {
    let billing = encore::env::service("billing");
    println!("{}", env::service("orders").url);
    // Reaching itself depends on nothing.
    let own = env::service("users").url.clone();
}
"#
            .to_string(),
        ),
    ]);
    let app = app(&files);
    assert_eq!(app.diagnostics(), Vec::new());
    let users = app
        .usage()
        .into_iter()
        .find(|u| u.service == "users")
        .expect("users' usage");
    use encore_parser::ir::{ServiceOperation, ServiceUse};
    assert_eq!(
        users.services,
        [
            ServiceUse {
                service: "billing".to_string(),
                operations: vec![ServiceOperation::Client, ServiceOperation::BaseUrl],
            },
            ServiceUse {
                service: "orders".to_string(),
                operations: vec![ServiceOperation::BaseUrl],
            },
        ]
    );

    // In the metadata, beside what the config declares, at each call.
    let metadata = queries::app_metadata(&app.db, app.ws);
    let refs = encore_parser::usage::service_ref_records(&app.db, app.ws);
    assert_eq!(refs.len(), 3, "{refs:#?}");
    let calls: Vec<_> = refs
        .iter()
        .filter(|r| r.operation == ServiceOperation::BaseUrl)
        .collect();
    assert_eq!(
        (calls[0].location.line_start, calls[0].location.column_start),
        (4, 19)
    );
    let proto =
        encore_parser::app_metadata_to_proto(&metadata, &[], refs, &[], &Default::default());
    let services = &proto.data.resources.expect("resources").services["users"]
        .def
        .clone()
        .and_then(|d| d.resource_usage)
        .expect("its usage")
        .services;
    use encore_parser::metapb::service_usage::operation::Type;
    let ops: Vec<(&str, Vec<(bool, bool)>)> = services
        .iter()
        .map(|u| {
            let records = u
                .records
                .iter()
                .map(|r| {
                    let service = matches!(r.operations[0].r#type, Some(Type::BaseUrl(_)));
                    (service, r.recorded_at.is_some())
                })
                .collect();
            (u.service.as_str(), records)
        })
        .collect();
    assert_eq!(
        ops,
        [
            ("billing", vec![(false, true), (true, true)]),
            ("orders", vec![(true, true)]),
        ]
    );
}

/// A client for a service names it, in a `static` as in a function.
#[test]
fn a_service_a_client_is_made_for_is_a_dependency() {
    let mut files = reached();
    files.extend([
        ("users/encore.service.json", service("users")),
        ("users/Cargo.toml", package("users", "")),
        (
            "users/src/main.rs",
            r#"use encore::clients::{self, ServiceClient};

static BILLING: ServiceClient = ServiceClient::new("billing");

fn main() {
    let orders = clients::ServiceClient::new("orders");
}
"#
            .to_string(),
        ),
    ]);
    let app = app(&files);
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

/// A local value of the same name shadows the SDK's function: calling it
/// names no service.
#[test]
fn a_local_shadowing_a_lookup_names_no_service() {
    let mut files = reached();
    files.extend([
        ("users/encore.service.json", service("users")),
        ("users/Cargo.toml", package("users", "")),
        (
            "users/src/main.rs",
            r#"use encore::env::{service, service as client};

fn main() {
    // Before the `let`, `client` is still the SDK's.
    let client = client("billing");
    client("nope");
    let f = |service: fn(&str)| service("nope");
    for service in [|_: &str| ()] {
        service("nope");
    }
    match 1 {
        client => {
            let _ = client;
        }
    }
    fn helper(client: fn(&str)) {
        client("nope");
    }
    {
        fn service(_: &str) {}
        service("nope");
    }
    if let Some(service) = Some(|_: &str| ()) {
        service("nope");
    } else {
        service("shipping");
    }
    while let Some(service) = None::<fn(&str)> {
        service("nope");
    }
    // A let-chain's bindings are in scope in the conditions after them.
    if let Some(service) = Some(|_: &str| true) && service("nope") {}
    let orders = service("orders");
}

trait Calls {
    fn call(&self, client: fn(&str)) {
        client("nope");
    }
}

impl Calls for () {
    fn call(&self, service: fn(&str)) {
        service("nope");
    }
}
"#
            .to_string(),
        ),
    ]);
    let app = app(&files);
    // The `else` of an `if let` is outside its bindings: there `service`
    // is still the SDK's, and `shipping` no service.
    let diagnostics = app.diagnostics();
    assert_eq!(
        app.codes(),
        [ErrorCode::UnknownDependency],
        "{diagnostics:#?}"
    );
    assert!(
        diagnostics[0].message.contains("shipping"),
        "{diagnostics:#?}"
    );
    let users = app
        .usage()
        .into_iter()
        .find(|u| u.service == "users")
        .expect("users' usage");
    let named: Vec<&str> = users.services.iter().map(|s| s.service.as_str()).collect();
    assert_eq!(named, ["billing", "orders"]);
}

/// A block's own `use` names the SDK's functions in it, and a `use` of
/// something else there shadows them.
#[test]
fn a_lookup_imported_in_a_block_is_a_dependency() {
    let mut files = reached();
    files.extend([
        ("users/encore.service.json", service("users")),
        ("users/Cargo.toml", package("users", "")),
        (
            "users/src/main.rs",
            r#"use encore::env::service;

mod other {
    pub fn service(_: &str) {}
}

fn main() {
    use encore::clients::ServiceClient;
    let billing = ServiceClient::new("billing");
    {
        use other::service;
        service("nope");
    }
    let orders = service("orders");
}
"#
            .to_string(),
        ),
    ]);
    let app = app(&files);
    assert_eq!(app.diagnostics(), Vec::new());
    let users = app
        .usage()
        .into_iter()
        .find(|u| u.service == "users")
        .expect("users' usage");
    let named: Vec<&str> = users.services.iter().map(|s| s.service.as_str()).collect();
    assert_eq!(named, ["billing", "orders"]);
}

/// A service lookup used as a value — passed to a function, stored, a
/// method's receiver — names no service Encore can read, so it is reported.
#[test]
fn a_lookup_used_as_a_value_is_reported() {
    for (i, expr) in [
        "helper(ServiceClient::new)",
        "helper(service)",
        "Some(ServiceClient::new)",
        "let f = ServiceClient::new;",
        "[\"x\"].map(ServiceClient::new)",
        "ServiceClient::new.clone()",
        "(ServiceClient::new)(\"orders\")",
        "&ServiceClient::new",
        "helper(gateway)",
        "let f = encore::env::frontend;",
    ]
    .iter()
    .enumerate()
    {
        let mut files = reached();
        files.extend([
            ("users/encore.service.json", service("users")),
            ("users/Cargo.toml", package("users", "")),
            (
                "users/src/main.rs",
                format!("use encore::{{clients::ServiceClient, env::{{gateway, service}}}};\nfn helper<T>(_: T) {{}}\nfn main() {{\n    let _ = {{ {expr} }};\n}}\n"),
            ),
        ]);
        let app = app(&files);
        assert_eq!(app.codes(), [ErrorCode::InvalidServiceRef], "{i}: {expr}");
        assert!(
            app.diagnostics()[0].message.contains("called directly"),
            "{expr}: {:?}",
            app.diagnostics()
        );
    }
}

/// What a lookup returns is a value like any other: its fields read, stored,
/// passed on. Only the function itself must be called.
#[test]
fn what_a_lookup_returns_can_be_used_as_a_value() {
    let mut files = reached();
    files.extend([
        ("users/encore.service.json", service("users")),
        ("users/Cargo.toml", package("users", "")),
        (
            "users/src/main.rs",
            r#"use encore::env;

fn show(svc: &env::ServiceMeta) -> &str {
    &svc.url
}

fn main() {
    let billing = env::service("billing");
    let url = show(billing);
    let name = encore::env::service("orders").name.clone();
}
"#
            .to_string(),
        ),
    ]);
    let app = app(&files);
    assert_eq!(app.diagnostics(), Vec::new());
    let users = app
        .usage()
        .into_iter()
        .find(|u| u.service == "users")
        .expect("users' usage");
    let named: Vec<&str> = users.services.iter().map(|s| s.service.as_str()).collect();
    assert_eq!(named, ["billing", "orders"]);
}

/// A function of the file's own of the same name as one of the SDK's shadows
/// a glob import of the SDK's: calling it names no service.
#[test]
fn a_function_shadowing_a_glob_import_names_no_service() {
    let mut files = reached();
    files.extend([
        ("users/encore.service.json", service("users")),
        ("users/Cargo.toml", package("users", "")),
        (
            "users/src/main.rs",
            r#"use encore::env::*;

fn service(name: &str) -> &str {
    name
}

fn main() {
    service("nope");
    let orders = env_lookup();
}

fn env_lookup() -> &'static ServiceMeta {
    encore::env::service("orders")
}
"#
            .to_string(),
        ),
    ]);
    let app = app(&files);
    assert_eq!(app.diagnostics(), Vec::new());
    let users = app
        .usage()
        .into_iter()
        .find(|u| u.service == "users")
        .expect("users' usage");
    let named: Vec<&str> = users.services.iter().map(|s| s.service.as_str()).collect();
    assert_eq!(named, ["orders"]);
}

#[test]
fn a_client_must_name_its_service_by_a_literal_in_a_call() {
    let mut files = reached();
    files.extend([
        ("users/encore.service.json", service("users")),
        ("users/Cargo.toml", package("users", "")),
        (
            "users/src/main.rs",
            r#"use encore::clients::ServiceClient;

const BILLING: &str = "billing";

static A: encore::clients::ServiceClient = encore::clients::ServiceClient::new(BILLING);

fn main() {
    let b = ["orders"].map(ServiceClient::new);
}
"#
            .to_string(),
        ),
    ]);
    let app = app(&files);
    assert_eq!(
        app.codes(),
        [ErrorCode::InvalidServiceRef, ErrorCode::InvalidServiceRef],
        "{:#?}",
        app.diagnostics()
    );
    assert!(app.usage().iter().all(|u| u.services.is_empty()));
}

/// An inline module's own `use` names the SDK's URL lookup in it, and only
/// in it.
#[test]
fn a_lookup_imported_in_an_inline_module_is_a_dependency() {
    let mut files = reached();
    files.extend([
        ("users/encore.service.json", service("users")),
        ("users/Cargo.toml", package("users", "")),
        (
            "users/src/main.rs",
            r#"fn main() {}

mod clients {
    use encore::env::service as url;

    pub fn orders() -> String {
        url("orders")
    }

    pub fn shipping() -> String {
        url("shipping")
    }
}

mod other {
    fn url(_: &str) {}

    pub fn billing() {
        url("billing");
    }
}
"#
            .to_string(),
        ),
    ]);
    let app = app(&files);
    assert_eq!(
        app.codes(),
        [ErrorCode::UnknownDependency],
        "{:#?}",
        app.diagnostics()
    );
    let users = app
        .usage()
        .into_iter()
        .find(|u| u.service == "users")
        .expect("users' usage");
    use encore_parser::ir::{ServiceOperation, ServiceUse};
    assert_eq!(
        users.services,
        [ServiceUse {
            service: "orders".to_string(),
            operations: vec![ServiceOperation::BaseUrl],
        }]
    );
    let refs = encore_parser::usage::service_ref_records(&app.db, app.ws);
    let targets: Vec<&str> = refs.iter().map(|r| r.target.as_str()).collect();
    assert_eq!(targets, ["orders"], "{refs:#?}");
}

#[test]
fn a_service_must_be_named_by_a_literal_in_a_call_in_a_service() {
    let mut files = reached();
    files.extend([
        ("users/encore.service.json", service("users")),
        ("users/Cargo.toml", package("users", "")),
        (
            "users/src/main.rs",
            r#"use encore::env::service;

const BILLING: &str = "billing";

fn main() {
    let a = service(BILLING);
    let b = ["orders"].map(service);
    let c = service("shipping");
}
"#
            .to_string(),
        ),
        ("lib/Cargo.toml", package("lib", "")),
        (
            "lib/src/lib.rs",
            "pub fn billing() -> &'static str {\n    encore::env::service(\"billing\")\n}\n"
                .to_string(),
        ),
    ]);
    let app = app(&files);
    let mut codes = app.codes();
    codes.sort_by_key(|c| format!("{c:?}"));
    assert_eq!(
        codes,
        [
            ErrorCode::InvalidServiceRef,
            ErrorCode::InvalidServiceRef,
            ErrorCode::InvalidServiceRef,
            ErrorCode::UnknownDependency,
        ],
        "{:#?}",
        app.diagnostics()
    );
    assert!(app.usage().iter().all(|u| u.services.is_empty()));
}

/// A `named` Bind's label type is held to what a declaration's is.
#[test]
fn a_named_metrics_label_type_is_validated() {
    let mut files = telemetry(
        "use encore::metrics::{CounterGroup, Labels};\n\n\
         #[derive(Labels)]\npub struct Plan {\n    pub paid: bool,\n}\n\n\
         pub static BY_PLAN: CounterGroup<Plan> = CounterGroup::new(\"by_plan\").shared();",
    );
    files.extend([
        ("payments/encore.service.json", service("payments")),
        ("payments/Cargo.toml", package("payments", "")),
        (
            "payments/src/main.rs",
            r#"use encore::metrics::*;

struct Plain {
    paid: bool,
}

static D: CounterGroup<Plain> = CounterGroup::named("by_plan");

fn main() {}
"#
            .to_string(),
        ),
    ]);
    let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
    let app = App::new(&files);
    let found: Vec<(ErrorCode, String)> = app
        .diagnostics()
        .into_iter()
        .map(|d| (d.code, d.message))
        .collect();
    assert_eq!(
        found,
        [(
            ErrorCode::InvalidConstructorArguments,
            "label type `Plain` for metric \"by_plan\" is not a `#[derive(Labels)]` struct in \
             scope; declare `Plain` as a struct with `#[derive(Labels)]`"
                .to_string()
        )]
    );
}

/// A command the app names itself is granted what Redis says of it, read from
/// its name, which must be a string literal, whatever is chained onto it.
#[test]
fn a_raw_redis_command_is_granted_what_its_name_says() {
    let app = redis_app(
        &["hot", "visits"],
        r#"use kv::{HOT, VISITS};

async fn run(name: &'static str) {
    let _: i64 = HOT.command("OBJECT").arg("FREQ").key("k").invoke().await.unwrap();
    let _: i64 = VISITS.command("PFADD").key("day").arg("u").invoke().await.unwrap();
    let _: () = HOT.command("SELECT").arg(1).invoke().await.unwrap();
    let _: () = HOT.command(name).invoke().await.unwrap();
}

fn main() {}
"#,
    );
    let diags = app.diagnostics();
    let messages: Vec<&str> = diags.iter().map(|d| d.message.as_str()).collect();
    assert_eq!(messages.len(), 2, "{diags:#?}");
    assert!(
        messages[0].contains("`SELECT` cannot be sent"),
        "{messages:#?}"
    );
    assert!(messages[1].contains("string literal"), "{messages:#?}");
    assert_eq!(
        app.ops()["api"],
        ops([
            ("hot", &[RedisGenericRead]),
            ("visits", &[RedisHyperLogLogWrite]),
        ])
    );
}

#[test]
fn the_new_bucket_methods_record_their_operations() {
    let app = app(&[
        ("users/encore.service.json", service("users")),
        ("users/Cargo.toml", package("users", STORAGE_DEP)),
        (
            "users/src/main.rs",
            r#"use storage::UPLOADS;

async fn run() {
    UPLOADS.list_versions();
    UPLOADS.update_attrs("a").cache_control("no-store").await;
    UPLOADS.extend_retention("a", std::time::SystemTime::now()).version("1").await;
    UPLOADS.remove("a").version("1").await;
}

fn main() {}
"#
            .to_string(),
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["users"],
        ops([(
            "uploads",
            &[ListObjects, UpdateObjectMetadata, DeleteObject]
        )])
    );
}

#[test]
fn attrs_updater_references_grant_their_operations() {
    let app = app(&[
        ("users/encore.service.json", service("users")),
        ("users/Cargo.toml", package("users", STORAGE_DEP)),
        (
            "users/src/main.rs",
            r#"use encore::objects::perms;
use storage::UPLOADS;

fn main() {
    let r = UPLOADS.reference::<perms::AttrsUpdater>();
}
"#
            .to_string(),
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["users"],
        ops([("uploads", &[UpdateObjectMetadata])])
    );
}

#[test]
fn revision_matched_writes_and_removes_record_their_own_operations() {
    let app = app(&[
        ("users/encore.service.json", service("users")),
        ("users/Cargo.toml", package("users", STORAGE_DEP)),
        (
            "users/src/main.rs",
            r#"use storage::UPLOADS;

async fn run(seen: encore::objects::Revision) {
    UPLOADS
        .upload_if_match("a", vec![], seen.clone())
        .content_type("application/json")
        .await;
    UPLOADS.remove_if_match("a", seen).await;
}

fn main() {}
"#
            .to_string(),
        ),
        // A setter is not a usage: a request can be configured elsewhere.
        ("billing/encore.service.json", service("billing")),
        ("billing/Cargo.toml", package("billing", STORAGE_DEP)),
        (
            "billing/src/main.rs",
            r#"use encore::objects::UploadRequest;
use storage::UPLOADS;

fn typed(request: UploadRequest<'_>) -> UploadRequest<'_> {
    request.content_type("application/pdf").not_exists()
}

async fn run() {
    typed(UPLOADS.upload("a", vec![])).await;
}

fn main() {}
"#
            .to_string(),
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    let got = app.ops();
    assert_eq!(
        got["users"],
        ops([("uploads", &[WriteObjectIfMatch, DeleteObjectIfMatch])])
    );
    assert_eq!(got["billing"], ops([("uploads", &[WriteObject])]));
}

#[test]
fn if_match_references_grant_only_their_operation() {
    let app = app(&[
        ("users/encore.service.json", service("users")),
        ("users/Cargo.toml", package("users", STORAGE_DEP)),
        (
            "users/src/main.rs",
            r#"use encore::objects::perms;
use storage::UPLOADS;

fn main() {
    let r = UPLOADS.reference::<perms::IfMatchUploader>();
}
"#
            .to_string(),
        ),
        ("billing/encore.service.json", service("billing")),
        ("billing/Cargo.toml", package("billing", STORAGE_DEP)),
        (
            "billing/src/main.rs",
            r#"use encore::objects::perms;
use storage::UPLOADS;

fn main() {
    let r = UPLOADS.reference::<(perms::IfMatchRemover, perms::Lister)>();
}
"#
            .to_string(),
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    let got = app.ops();
    assert_eq!(got["users"], ops([("uploads", &[WriteObjectIfMatch])]));
    assert_eq!(
        got["billing"],
        ops([("uploads", &[ListObjects, DeleteObjectIfMatch])])
    );
}

#[test]
fn the_removed_bucket_methods_are_rejected() {
    for method in [
        "upload_with(\"a\", vec![], Default::default())",
        "upload_stream(\"a\", reader, Default::default())",
        "upload_chunks(\"a\", chunks, Default::default())",
        "remove_with(\"a\", Default::default())",
        "download_with(\"a\", Default::default())",
    ] {
        let app = app(&[
            ("users/encore.service.json", service("users")),
            ("users/Cargo.toml", package("users", STORAGE_DEP)),
            (
                "users/src/main.rs",
                format!(
                    "use storage::UPLOADS;\n\nasync fn run() {{\n    UPLOADS.{method}.await;\n}}\n\nfn main() {{}}\n"
                ),
            ),
        ]);
        assert_eq!(
            app.codes(),
            vec![ErrorCode::InvalidResourceUsage],
            "{method}"
        );
    }
}

#[test]
fn a_clickhouse_database_handle_grants_its_level() {
    let files = [
        ("encore.app.json", "{}".to_string()),
        ("db/Cargo.toml", package("db", "")),
        (
            "db/src/lib.rs",
            r#"use encore::storage::clickhouse::Database;

pub static EVENTS: Database = Database::new("events").migrations("./migrations");
pub static AUDIT: Database = Database::new("audit");
pub static REPORTS: Database = Database::new("reports");
pub static PLAIN: Database = Database::new("plain");
"#
            .to_string(),
        ),
        ("api/encore.service.json", service("api")),
        ("api/Cargo.toml", package("api", DB_DEP)),
        (
            "api/src/main.rs",
            r#"use db::{AUDIT, EVENTS, PLAIN, REPORTS};
use encore::storage::clickhouse::{Database, DatabaseRef};

static NAMED: Database = Database::named("events");
static READER: DatabaseRef = REPORTS.read();

async fn run(rows: Vec<u8>) {
    READER.query("SELECT 1").fetch_all::<u8>().await;
    AUDIT.admin().exec("OPTIMIZE TABLE audit FINAL").await;
    EVENTS.write();
    NAMED.insert("events", &rows).await;
    // Every method of the database itself uses it as a writer.
    PLAIN.query("SELECT 1").fetch_one::<u8>().await;
    PLAIN.exec("ALTER TABLE t DELETE WHERE 1").await;
    PLAIN.connection_string();
}

fn main() {}
"#
            .to_string(),
        ),
    ];
    let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
    let app = App::new(&files);

    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["api"],
        ops([
            ("audit", &[ClickHouseRead, ClickHouseWrite, ClickHouseAdmin]),
            ("events", &[ClickHouseRead, ClickHouseWrite]),
            ("plain", &[ClickHouseRead, ClickHouseWrite]),
            ("reports", &[ClickHouseRead]),
        ])
    );
}
