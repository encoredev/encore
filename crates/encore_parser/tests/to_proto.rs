//! End-to-end snapshot of the parser's native metadata converted to the meta v2
//! protobuf, plus targeted assertions on the lossy/derived mappings.

use encore_parser::testing::native_path;
use encore_parser::{FileInput, app_metadata_to_proto, parse_app};

/// A TypeScript module exercising every milestone-1 infrastructure resource.
/// Mirrors `tests/resources.rs::ALL_RESOURCES`.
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
  method: string;
}

export const requests = new Counter("requests_total", { scope: "global" });
export const latency = new GaugeGroup<Route>("request_latency", { scope: "global" });

export const cache = new RedisDatabase("primary");
export const ledger = new RedisDatabase("ledger", { persistent: true });
"#;

fn parse_to_proto(src: &str) -> encore_parser::metapb::Data {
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
        FileInput::typescript(path("app.ts"), src),
    ]);
    assert!(
        diagnostics.is_empty(),
        "unexpected diagnostics: {diagnostics:#?}"
    );
    app_metadata_to_proto(&metadata, &[], &[], &[], &Default::default()).data
}

#[test]
fn converts_all_resources() {
    let proto = parse_to_proto(ALL_RESOURCES);
    let mut r = proto.resources.expect("resources");

    // The migrations directory is under the fixture's temp dir, the first path
    // interned: its index is that dir's depth, which differs by machine.
    for db in r.sql_databases.values_mut() {
        let def = db.def.as_mut().expect("a database definition");
        assert!(def.migrations_dir.take().is_some(), "{}", db.name);
    }

    // The proto maps are `HashMap`s (randomized Debug order), so render each
    // resource into a labeled block and sort for a deterministic snapshot. None
    // of the resources we emit contain nested maps, so the inner Debug is stable.
    let mut blocks: Vec<String> = Vec::new();
    macro_rules! dump {
        ($kind:literal, $map:expr) => {{
            for (k, v) in &$map {
                blocks.push(format!("# {} {k}\n{v:#?}", $kind));
            }
        }};
    }
    dump!("pubsub_topic", r.pubsub_topics);
    dump!("pubsub_subscription", r.pubsub_subscriptions);
    dump!("sql_database", r.sql_databases);
    dump!("bucket", r.buckets);
    dump!("cron_job", r.cron_jobs);
    dump!("secret", r.secrets);
    dump!("metric", r.metrics);
    dump!("redis_database", r.redis_databases);

    blocks.sort();
    insta::assert_snapshot!(blocks.join("\n\n"));
}

#[test]
fn pubsub_metadata_distinguishes_sensitive_clean_and_unresolved_types() {
    use encore_lib::runtimepb::{JsonRules, redaction_rules::Rules};
    use prost::Message;

    let meta = parse_to_proto(
        r#"
import { Topic } from "@encore.dev/sdk/pubsub";
interface Customer {
  /** @sensitive */
  email: string;
}
export const orders = new Topic<{ customers: Customer[] }>("orders", {});
export const clean = new Topic<{ count: number }>("clean", {});
export const unknown = new Topic<unknown>("unknown", {});
"#,
    );
    let meta = encore_lib::metapb::Data::decode(meta.encode_to_vec().as_slice()).unwrap();
    let r = meta.resources.unwrap();
    use encore_lib::{metapb::pub_sub_topic::Payload, schemapb::schema::Schema as Kind};
    let Some(Payload::Json(schema)) = &r.pubsub_topics["orders"].payload else {
        panic!("missing JSON schema");
    };
    let Some(Kind::Struct(root)) = &schema.schema else {
        panic!("expected an object");
    };
    let Some(Kind::Array(customers)) = &root.fields[0].schema.as_ref().unwrap().schema else {
        panic!("expected an array");
    };
    let Some(Kind::Struct(customer)) = &customers.items.as_ref().unwrap().schema else {
        panic!("expected an object");
    };
    let email = &customer.fields[0];
    assert_eq!(email.name, "email");
    let email = email.schema.as_ref().unwrap();
    assert!(email.sensitive);
    assert!(matches!(email.schema, Some(Kind::String(_))));
    assert!(r.pubsub_topics["unknown"].payload.is_none());

    let paths = |topic: &str| {
        encore_parser::pubsub_schema::redaction(&r.pubsub_topics[topic]).and_then(|r| r.rules)
    };
    assert_eq!(
        paths("orders"),
        Some(Rules::Json(JsonRules {
            paths: vec![encore_runtimecfg::scrub::fields(&["customers", "email"])],
        }))
    );
    assert_eq!(paths("clean"), Some(Rules::Json(JsonRules::default())));
    assert_eq!(paths("unknown"), None);
}

#[test]
fn maps_derived_and_lossy_fields() {
    let proto = parse_to_proto(ALL_RESOURCES);
    let r = proto.resources.expect("resources");

    // Subscriptions are keyed by "<topic>.<name>".
    let sub = &r.pubsub_subscriptions["orders.process-orders"];
    assert_eq!(sub.topic, "orders");
    // Durations are converted from ms to ns: ackDeadline "1m" = 60_000ms.
    assert_eq!(sub.ack_deadline, 60_000 * 1_000_000);
    assert_eq!(sub.max_concurrency, Some(5));

    // Cron schedule string follows the legacy "every:<minutes>" convention.
    let cron = &r.cron_jobs["cleanup"];
    let def = cron.def.as_ref().expect("cron def");
    assert_eq!(def.schedule, "every:1440");
    // The job requests its path of the service that declares it.
    assert_eq!(def.target_service, "orders");
    assert_eq!(def.target_path, "/internal/cleanup");

    // A Redis database is a cache unless it is persistent.
    let cache = r.redis_databases["primary"].def.as_ref().expect("a def");
    assert!(!cache.persistent);
    let ledger = r.redis_databases["ledger"].def.as_ref().expect("a def");
    assert!(ledger.persistent);

    // A gauge group is a gauge.
    use encore_parser::metapb::metric::Kind;
    let latency = &r.metrics["request_latency"];
    assert!(matches!(latency.kind, Some(Kind::Gauge(_))));
    let requests = &r.metrics["requests_total"];
    assert!(matches!(requests.kind, Some(Kind::Counter(_))));

    // A shared secret is emitted with a shared scope, keyed by name alone.
    use encore_parser::metapb::secret::Scope;
    let secret = &r.secrets["ApiKey"];
    assert_eq!(secret.name, "ApiKey");
    assert!(matches!(&secret.scope, Some(Scope::Shared(_))));
}

/// A service-scoped secret takes the `ServiceScope` arm and is keyed by
/// `<service>.<name>`, so two services may each declare one of the same name
/// without colliding in the map.
#[test]
fn converts_service_scoped_secrets() {
    let users = r#"
import { secret } from "@encore.dev/sdk/config";
export const apiKey = secret("ApiKey");
"#;
    let billing = r#"
import { secret } from "@encore.dev/sdk/config";
export const apiKey = secret("ApiKey");
"#;
    let (metadata, diagnostics) = parse_app(vec![
        FileInput::encore_service(
            "users/encore.service.json",
            r#"{ "name": "users", "lang": "typescript" }"#,
        ),
        FileInput::typescript("users/secrets.ts", users),
        FileInput::encore_service(
            "billing/encore.service.json",
            r#"{ "name": "billing", "lang": "typescript" }"#,
        ),
        FileInput::typescript("billing/secrets.ts", billing),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");

    let proto = app_metadata_to_proto(&metadata, &[], &[], &[], &Default::default()).data;
    let r = proto.resources.as_ref().expect("resources");

    use encore_parser::metapb::secret::Scope;
    assert!(
        matches!(
            &r.secrets["users.ApiKey"],
            s if s.name == "ApiKey"
                && matches!(&s.scope, Some(Scope::Local(l)) if l.service == "users")
        ),
        "{:#?}",
        r.secrets
    );
    assert!(
        matches!(
            &r.secrets["billing.ApiKey"],
            s if s.name == "ApiKey"
                && matches!(&s.scope, Some(Scope::Local(l)) if l.service == "billing")
        ),
        "{:#?}",
        r.secrets
    );
}

/// A Redis database is a resource of its own in the metadata, and each use of
/// it is recorded against the service it is in: a command as its family, a
/// handle as everything.
#[test]
fn converts_redis_databases_and_their_usage() {
    use encore_parser::metapb::redis_database_usage::Operation as Op;
    use encore_parser::{FileRole, parse_app_with_usage};

    let main = r#"use encore::storage::redis::{Database, ReadOnlyDatabaseRef};

/// Who is signed in.
static SESSIONS: Database = Database::new("sessions");
static LEDGER: Database = Database::new("ledger").persistent();

async fn run() {
    SESSIONS.string().get::<String>("user:1").await;
    SESSIONS.stream().xadd::<String>("log", "*", &[("k", "v")]).await;
    let _reader: ReadOnlyDatabaseRef = LEDGER.read();
}

fn main() {}
"#;
    let parsed = parse_app_with_usage(vec![
        FileInput::encore_service(
            native_path("/app/api/encore.service.json"),
            r#"{ "name": "api", "lang": "rust" }"#,
        ),
        FileInput::new(
            native_path("/app/api/Cargo.toml"),
            "[package]\nname = \"api\"\nversion = \"0.1.0\"\n",
            FileRole::CargoToml,
        ),
        FileInput::rust(native_path("/app/api/src/main.rs"), main),
    ]);
    let diagnostics = &parsed.diagnostics;
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");

    let proto = parsed.to_proto().data;
    let r = proto.resources.as_ref().expect("resources");

    let sessions = r.redis_databases["sessions"].def.as_ref().expect("a def");
    assert!(!sessions.persistent);
    assert_eq!(sessions.doc.as_deref(), Some("Who is signed in."));
    let ledger = r.redis_databases["ledger"].def.as_ref().expect("a def");
    assert!(ledger.persistent);

    let service = r.services["api"].def.as_ref().expect("a def");
    let used = &service
        .resource_usage
        .as_ref()
        .expect("usage")
        .redis_databases;
    let operations = |database: &str| -> Vec<Vec<i32>> {
        used.iter()
            .find(|u| u.database == database)
            .unwrap_or_else(|| panic!("no usage of {database}: {used:#?}"))
            .records
            .iter()
            .map(|record| record.operations.clone())
            .collect()
    };
    assert_eq!(
        operations("sessions"),
        [vec![Op::StringRead as i32], vec![Op::StreamWrite as i32]]
    );
    assert_eq!(operations("ledger"), [vec![Op::Read as i32]]);
}

/// A TypeScript Redis database is one of the metadata, with its doc comment.
#[test]
fn converts_typescript_redis_databases() {
    let cache = r#"import { Database } from "@encore.dev/sdk/storage/redis";

/** Who is signed in. */
export const sessions = new Database("sessions");
"#;
    let (metadata, diagnostics) = parse_app(vec![
        FileInput::encore_service(
            native_path("/app/auth/encore.service.json"),
            r#"{ "name": "auth", "lang": "typescript" }"#,
        ),
        FileInput::typescript(native_path("/app/auth/cache.ts"), cache),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");

    let proto = app_metadata_to_proto(&metadata, &[], &[], &[], &Default::default()).data;
    let r = proto.resources.as_ref().expect("resources");
    let def = r.redis_databases["sessions"].def.as_ref().expect("a def");
    assert!(!def.persistent);
    assert_eq!(def.doc.as_deref(), Some("Who is signed in."));
}

/// Redis databases declared in two languages share their names.
#[test]
fn redis_databases_share_their_names_across_languages() {
    use encore_parser::{FileRole, parse_app_with_usage};

    let diagnostics = parse_app_with_usage(vec![
        FileInput::encore_service(
            native_path("/app/web/encore.service.json"),
            r#"{ "name": "web", "lang": "typescript" }"#,
        ),
        FileInput::typescript(
            native_path("/app/web/cache.ts"),
            r#"import { Database } from "@encore.dev/sdk/storage/redis";
export const sessions = new Database("sessions");
"#,
        ),
        FileInput::encore_service(
            native_path("/app/api/encore.service.json"),
            r#"{ "name": "api", "lang": "rust" }"#,
        ),
        FileInput::new(
            native_path("/app/api/Cargo.toml"),
            "[package]\nname = \"api\"\nversion = \"0.1.0\"\n",
            FileRole::CargoToml,
        ),
        FileInput::rust(
            native_path("/app/api/src/main.rs"),
            r#"use encore::storage::redis::Database;
static SESSIONS: Database = Database::new("sessions");
fn main() {}
"#,
        ),
    ])
    .diagnostics;
    assert!(
        diagnostics
            .iter()
            .any(|d| d.code == encore_parser::ir::ErrorCode::DuplicateResource),
        "{diagnostics:#?}"
    );
}

/// A subscription belongs to the service that declares it, which is the one
/// its messages are delivered to: the daemon starts that service on a
/// delivery, and the runtime names it on the delivery's trace.
#[test]
fn a_subscription_names_the_service_that_declares_it() {
    use encore_parser::parse_app_with_usage;

    let parsed = parse_app_with_usage(vec![
        FileInput::encore_service(
            native_path("/app/users/encore.service.json"),
            r#"{ "name": "users", "lang": "typescript" }"#,
        ),
        FileInput::typescript(
            native_path("/app/users/topics.ts"),
            r#"import { Topic } from "@encore.dev/sdk/pubsub";

export const signups = new Topic<{ id: string }>("signups", { deliveryGuarantee: "at-least-once" });
"#,
        ),
        FileInput::encore_service(
            native_path("/app/mailer/encore.service.json"),
            r#"{ "name": "mailer", "lang": "typescript" }"#,
        ),
        FileInput::typescript(
            native_path("/app/mailer/welcome.ts"),
            r#"import { Subscription } from "@encore.dev/sdk/pubsub";
import { signups } from "../users/topics";

const _ = new Subscription(signups, "welcome", {
  handler: async (event) => {},
});
"#,
        ),
    ]);
    let diagnostics = &parsed.diagnostics;
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");

    let proto = parsed.to_proto().data;
    let r = proto.resources.as_ref().expect("resources");
    let def = r.pubsub_subscriptions["signups.welcome"]
        .def
        .as_ref()
        .expect("a def");
    assert_eq!(def.service_name, "mailer");
}

/// Every declaration records where it is: a resource its constructor, and a
/// service, frontend or gateway its config file, whole.
#[test]
fn records_where_each_declaration_is() {
    use encore_parser::source_index::resolve;
    use encore_parser::{Database, FileRole, build_workspace};

    let topics = r#"import { Counter } from "@encore.dev/sdk/metrics";
import { Topic } from "@encore.dev/sdk/pubsub";
import { Bucket } from "@encore.dev/sdk/storage/objects";

export const signups = new Topic<{ id: string }>("signups", {
  deliveryGuarantee: "at-least-once",
});
export const avatars = new Bucket("avatars");
export const signupCount = new Counter("signups_total");
"#;
    let mut db = Database::new();
    let ws = build_workspace(
        &mut db,
        vec![
            FileInput::encore_service(
                native_path("/app/users/encore.service.json"),
                r#"{ "name": "users", "lang": "typescript", "frontend": {} }"#,
            ),
            FileInput::typescript(native_path("/app/users/topics.ts"), topics),
            FileInput::new(
                native_path("/app/web/encore.frontend.json"),
                "{\n  \"name\": \"web\",\n  \"lang\": \"typescript\"\n}\n",
                FileRole::EncoreFrontend,
            ),
            FileInput::new(
                native_path("/app/gateways/api/encore.gateway.json"),
                r#"{ "name": "api" }"#,
                FileRole::EncoreGateway,
            ),
        ],
    );
    let metadata = encore_parser::queries::app_metadata(&db, ws);
    let definitions = encore_parser::definitions::definitions(&db, ws);
    let proto = app_metadata_to_proto(&metadata, &[], &[], &[], definitions);
    let index = proto.repo.source_index.as_ref().expect("a source index");
    let r = proto.data.resources.as_ref().expect("resources");

    // (path, line_start, column_start, line_end, column_end) of a span.
    let span = |at: Option<&encore_lib::sourcepb::SpanRef>| {
        let s = &index.spans[at.expect("defined_at").span_idx as usize];
        let path = resolve(
            index,
            &encore_lib::sourcepb::PathRef {
                path_idx: s.path_idx,
            },
        )
        .expect("a path");
        (
            path.to_string_lossy().into_owned(),
            s.line_start,
            s.column_start.unwrap(),
            s.line_end.unwrap(),
            s.column_end.unwrap(),
        )
    };
    let def_at = |at: &Option<encore_lib::sourcepb::SpanRef>| span(at.as_ref());

    let topic = r.pubsub_topics["signups"].def.as_ref().expect("a def");
    assert_eq!(
        def_at(&topic.defined_at),
        (native_path("/app/users/topics.ts"), 5, 24, 7, 3)
    );
    let bucket = r.buckets["avatars"].def.as_ref().expect("a def");
    assert_eq!(
        def_at(&bucket.defined_at),
        (native_path("/app/users/topics.ts"), 8, 24, 8, 45)
    );
    assert_eq!(
        def_at(&r.metrics["users.signups_total"].defined_at),
        (native_path("/app/users/topics.ts"), 9, 28, 9, 56)
    );

    let service = r.services["users"].def.as_ref().expect("a def");
    let service_file = (native_path("/app/users/encore.service.json"), 1, 1, 1, 58);
    assert_eq!(def_at(&service.defined_at), service_file);
    // A service-hosted frontend is declared in the service's file.
    let hosted = r.frontends["users"].def.as_ref().expect("a def");
    assert_eq!(def_at(&hosted.defined_at), service_file);

    let web = r.frontends["web"].def.as_ref().expect("a def");
    assert_eq!(
        def_at(&web.defined_at),
        (native_path("/app/web/encore.frontend.json"), 1, 1, 5, 1)
    );
    assert_eq!(
        def_at(&r.gateways["api"].defined_at),
        (
            native_path("/app/gateways/api/encore.gateway.json"),
            1,
            1,
            1,
            18
        )
    );
}

/// What `parse_app_with_usage` returns is all the proto takes: a service's
/// dependency on another is in it, as is where each declaration is.
#[test]
fn a_parse_with_usage_keeps_the_dependencies_on_other_services() {
    use encore_parser::metapb::service_usage::operation::Type;
    use encore_parser::parse_app_with_usage;

    let parsed = parse_app_with_usage(vec![
        FileInput::encore_service(
            native_path("/app/checkout/encore.service.json"),
            r#"{"name":"checkout","lang":"python","clients":["orders"]}"#,
        ),
        FileInput::encore_service(
            native_path("/app/orders/encore.service.json"),
            r#"{"name":"orders","lang":"python"}"#,
        ),
        FileInput::python(
            native_path("/app/checkout/main.py"),
            "from encore.env import service\nservice('orders')",
        ),
    ]);
    let diagnostics = &parsed.diagnostics;
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    assert_eq!(parsed.service_refs.len(), 2, "{:#?}", parsed.service_refs);

    let proto = parsed.to_proto().data;
    let services = &proto.resources.as_ref().expect("resources").services;
    let def = services["checkout"].def.as_ref().expect("a def");
    let usage = &def.resource_usage.as_ref().expect("its usage").services;
    let [orders] = &usage[..] else {
        panic!("one dependency, on orders: {usage:#?}");
    };
    assert_eq!(orders.service, "orders");
    let ops: Vec<bool> = orders
        .records
        .iter()
        .map(|r| matches!(r.operations[0].r#type, Some(Type::BaseUrl(_))))
        .collect();
    assert_eq!(ops, [false, true], "a client, then a base URL");
    assert!(def.defined_at.is_some(), "where the service is declared");
}

/// A service hosting a gateway emits both its `Service` and a `Gateway` that
/// names it, declared by the service's file; a stock gateway names none.
#[test]
fn a_service_hosted_gateway_names_its_service() {
    use encore_parser::{Database, FileRole, build_workspace};

    let mut db = Database::new();
    let ws = build_workspace(
        &mut db,
        vec![
            FileInput::encore_service(
                native_path("/app/edge/encore.service.json"),
                r#"{ "name": "edge", "lang": "go", "gateway": { "cors": { "allow_headers": ["x-tenant"] } } }"#,
            ),
            FileInput::new(
                native_path("/app/gateways/admin/encore.gateway.json"),
                r#"{ "name": "admin" }"#,
                FileRole::EncoreGateway,
            ),
        ],
    );
    let metadata = encore_parser::queries::app_metadata(&db, ws);
    let definitions = encore_parser::definitions::definitions(&db, ws);
    let proto = app_metadata_to_proto(&metadata, &[], &[], &[], definitions);
    let r = proto.data.resources.as_ref().expect("resources");

    assert!(r.services.contains_key("edge"), "the service is a service");
    let edge = &r.gateways["edge"];
    assert_eq!(edge.service.as_deref(), Some("edge"));
    assert!(
        edge.cors
            .as_ref()
            .is_some_and(|c| c.allow_headers == ["x-tenant"])
    );
    let index = proto.repo.source_index.as_ref().expect("a source index");
    let span = |at: &Option<encore_lib::sourcepb::SpanRef>| {
        let s = &index.spans[at.as_ref().expect("defined_at").span_idx as usize];
        encore_parser::source_index::resolve(
            index,
            &encore_lib::sourcepb::PathRef {
                path_idx: s.path_idx,
            },
        )
        .expect("a path")
        .to_string_lossy()
        .into_owned()
    };
    assert_eq!(
        span(&edge.defined_at),
        native_path("/app/edge/encore.service.json")
    );
    assert_eq!(
        span(&r.services["edge"].def.as_ref().unwrap().defined_at),
        native_path("/app/edge/encore.service.json")
    );

    let admin = &r.gateways["admin"];
    assert_eq!(admin.service, None, "a stock gateway has no service");
    // meta.v2's `default` is deprecated: no gateway is the app's default.
    #[allow(deprecated)]
    let defaults = (edge.default, admin.default);
    assert_eq!(defaults, (false, false));
    assert_eq!(r.gateways.len(), 2, "no `api` beside them");
}

/// A Python service reading a shared secret through `Secret[str].named` is
/// among the secret's readers in the metadata, beside the declaring service:
/// a run gives a shared secret to the services that read it.
#[test]
fn a_named_shared_secret_is_read_by_the_binding_service() {
    use encore_parser::metapb::secret::Scope;
    use encore_parser::parse_app_with_usage;

    let parsed = parse_app_with_usage(vec![
        FileInput::encore_service(
            native_path("/app/users/encore.service.json"),
            r#"{"name":"users","lang":"python"}"#,
        ),
        FileInput::python(
            native_path("/app/users/secrets.py"),
            "from encore.secrets import Secret\nSUPPORT = Secret[str](\"SupportEmail\", scope=\"shared\")\ndef read():\n    return SUPPORT.value\n",
        ),
        FileInput::encore_service(
            native_path("/app/mailer/encore.service.json"),
            r#"{"name":"mailer","lang":"python"}"#,
        ),
        FileInput::python(
            native_path("/app/mailer/main.py"),
            "from encore.secrets import Secret\nSUPPORT = Secret[str].named(\"SupportEmail\")\ndef read():\n    return SUPPORT.value\n",
        ),
    ]);
    let diagnostics = &parsed.diagnostics;
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");

    let proto = parsed.to_proto().data;
    let r = proto.resources.as_ref().expect("resources");
    assert_eq!(r.secrets.len(), 1, "one declaration: {:#?}", r.secrets);
    assert!(matches!(
        &r.secrets["SupportEmail"].scope,
        Some(Scope::Shared(_))
    ));
    for service in ["users", "mailer"] {
        let def = r.services[service].def.as_ref().expect("a def");
        let secrets = &def.resource_usage.as_ref().expect("usage").secrets;
        let read: Vec<&str> = secrets.iter().map(|s| s.secret.as_str()).collect();
        assert_eq!(read, ["SupportEmail"], "{service}");
    }
}

/// A gateway's CORS policy in the metadata carries the headers of the
/// endpoints exposed on it, and only theirs, unless it turns them off; a
/// gateway that declares no policy has the default one, with them.
#[test]
fn a_gateway_allows_and_exposes_its_exposed_endpoints_headers() {
    use encore_parser::session::ParseSession;

    let dir = tempfile::tempdir().unwrap();
    let write = |rel: &str, contents: &str| {
        let path = dir.path().join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    };
    write("encore.app.json", r#"{ "id": "test-app" }"#);
    write("gateways/api/encore.gateway.json", r#"{ "name": "api" }"#);
    write(
        "users/encore.service.json",
        r#"{ "name": "users", "lang": "go", "api": {"specs": [{"type": "openapi", "spec": "./openapi.yaml"}], "expose": [{"gateway": "api", "path": "/users/{id}"}]} }"#,
    );
    write(
        "users/openapi.yaml",
        r#"
openapi: 3.0.3
info: { title: users, version: "1" }
paths:
  /users/{id}:
    get:
      operationId: getUser
      parameters:
        - { name: id, in: path, required: true, schema: { type: string } }
        - { name: X-Api-Key, in: header, schema: { type: string } }
      responses:
        "200":
          description: ok
          headers:
            X-Rate-Limit: { schema: { type: integer } }
  /internal:
    get:
      operationId: internal
      parameters:
        - { name: X-Internal, in: header, schema: { type: string } }
      responses:
        "204": { description: done }
"#,
    );
    let policy = |session: &ParseSession| {
        let out = session.output();
        assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
        let proto = app_metadata_to_proto(&out.metadata, &[], &[], &[], &out.definitions);
        proto.data.resources.as_ref().unwrap().gateways["api"]
            .cors
            .clone()
            .expect("the default policy")
    };
    let mut session = ParseSession::seed(dir.path().to_path_buf());
    let cors = policy(&session);
    assert_eq!(cors.static_allowed_headers, ["x-api-key"]);
    assert_eq!(cors.static_exposed_headers, ["x-rate-limit"]);
    assert!(
        cors.allow_origins_without_credentials.is_empty(),
        "any origin"
    );

    // Changing exposure alone selects a different operation's headers.
    let config = dir.path().join("users/encore.service.json");
    let original = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, original.replace("/users/{id}", "/internal")).unwrap();
    assert!(session.apply_changes(std::slice::from_ref(&config)));
    let cors = policy(&session);
    assert_eq!(cors.static_allowed_headers, ["x-internal"]);
    assert!(cors.static_exposed_headers.is_empty());

    // A spec edit must replace the headers for the same operationId.
    let spec = dir.path().join("users/openapi.yaml");
    let yaml = std::fs::read_to_string(&spec).unwrap();
    std::fs::write(&spec, yaml.replace("X-Internal", "X-Updated")).unwrap();
    assert!(session.apply_changes(&[spec]));
    assert_eq!(policy(&session).static_allowed_headers, ["x-updated"]);
    std::fs::write(config, original).unwrap();

    // Turned off, they are not added.
    write(
        "gateways/api/encore.gateway.json",
        r#"{ "name": "api", "cors": { "auto_allow_headers": false } }"#,
    );
    let out = ParseSession::seed(dir.path().to_path_buf()).output();
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    let proto = app_metadata_to_proto(&out.metadata, &[], &[], &[], &out.definitions);
    let cors = proto.data.resources.as_ref().unwrap().gateways["api"]
        .cors
        .clone()
        .unwrap();
    assert!(cors.static_allowed_headers.is_empty());
    assert_eq!(cors.static_exposed_headers, ["x-rate-limit"]);

    // The frontends listing it, a static one and a service's, are the ones
    // it allows, named for whoever writes the runtime config to add their
    // origins, beside the origins its policy lists.
    write(
        "web/encore.frontend.json",
        r#"{ "name": "web", "lang": "typescript", "gateways": ["api"] }"#,
    );
    write(
        "shop/encore.service.json",
        r#"{ "name": "shop", "lang": "typescript", "frontend": { "gateways": ["api"] } }"#,
    );
    write(
        "gateways/api/encore.gateway.json",
        r#"{ "name": "api", "cors": {
            "allow_origins_with_credentials": ["https://partner.example.com"]
        } }"#,
    );
    let out = ParseSession::seed(dir.path().to_path_buf()).output();
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    let proto = app_metadata_to_proto(&out.metadata, &[], &[], &[], &out.definitions);
    let cors = proto.data.resources.as_ref().unwrap().gateways["api"]
        .cors
        .clone()
        .unwrap();
    assert!(!cors.disabled);
    // Each frontend records the gateways it calls.
    let frontends = &proto.data.resources.as_ref().unwrap().frontends;
    for name in ["web", "shop"] {
        let def = frontends[name].def.as_ref().unwrap();
        assert_eq!(def.gateways, ["api"], "{name}");
    }
    assert_eq!(
        cors.allow_origins_with_credentials,
        ["https://partner.example.com"]
    );

    // Turned off, it says so and nothing else: no headers are added.
    write(
        "gateways/api/encore.gateway.json",
        r#"{ "name": "api", "cors": false }"#,
    );
    let out = ParseSession::seed(dir.path().to_path_buf()).output();
    assert!(out.diagnostics.is_empty(), "{:?}", out.diagnostics);
    let proto = app_metadata_to_proto(&out.metadata, &[], &[], &[], &out.definitions);
    let cors = proto.data.resources.as_ref().unwrap().gateways["api"]
        .cors
        .clone()
        .unwrap();
    assert_eq!(
        cors,
        encore_parser::metapb::GatewayCors {
            disabled: true,
            ..Default::default()
        }
    );
}

/// One service per language, each declaring a secret documented by a
/// `description` option, one by both a doc comment and the option, one by
/// neither, and a shared one by the option. Python has no doc comment on an assignment, so it has only the
/// first and last. Go also declares two in a group: one with a comment of its
/// own, one without.
fn documented_secrets() -> Vec<FileInput> {
    let service = |name: &str, lang: &str| {
        FileInput::encore_service(
            format!("{name}/encore.service.json"),
            format!(r#"{{ "name": "{name}", "lang": "{lang}" }}"#),
        )
    };
    vec![
        service("gosvc", "go"),
        FileInput::go(
            "gosvc/secrets.go",
            r#"package gosvc

import "sdk.encore.dev/v2/secrets"

var described = secrets.New[string]("Described", secrets.Config{Description: "From the option."})

// From the comment.
var both = secrets.New[string]("Both", secrets.Config{Description: "Not this."})

var plain = secrets.New[string]("Plain")

var goShared = secrets.New[string]("GoShared", secrets.Config{Scope: secrets.Shared, Description: "Shared from the option."})

// From the group.
var (
	// From the entry.
	entry = secrets.New[string]("Entry")

	inGroup = secrets.New[string]("InGroup")
)
"#,
        ),
        service("tssvc", "typescript"),
        FileInput::typescript(
            "tssvc/secrets.ts",
            r#"import { secret } from "@encore.dev/sdk/config";

export const described = secret("Described", { description: "From the option." });

/** From the comment. */
export const both = secret("Both", { description: "Not this." });

export const plain = secret("Plain");

export const tsShared = secret("TsShared", { scope: "shared", description: "Shared from the option." });
"#,
        ),
        service("rssvc", "rust"),
        FileInput::rust(
            "rssvc/src/main.rs",
            r#"use encore::secrets::Secret;

static DESCRIBED: Secret = Secret::new("Described").description("From the option.");

/// From the comment.
static BOTH: Secret = Secret::new("Both").description("Not this.");

static PLAIN: Secret = Secret::new("Plain");

static RS_SHARED: Secret = Secret::new("RsShared")
    .shared()
    .description("Shared from the option.");
"#,
        ),
        service("pysvc", "python"),
        FileInput::python(
            "pysvc/secrets.py",
            r#"from encore.secrets import Secret

DESCRIBED = Secret[str]("Described", description="From the option.")

PLAIN = Secret[str]("Plain")

PY_SHARED = Secret[str]("PyShared", scope="shared", description="Shared from the option.")
"#,
        ),
    ]
}

/// A secret's doc in the metadata is its declaration's doc comment, else its
/// `description` option, in every language.
#[test]
fn a_secret_s_doc_is_its_doc_comment_else_its_description() {
    let (metadata, diagnostics) = parse_app(documented_secrets());
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");

    let proto = app_metadata_to_proto(&metadata, &[], &[], &[], &Default::default()).data;
    let r = proto.resources.as_ref().expect("resources");
    let doc = |key: &str| {
        r.secrets
            .get(key)
            .unwrap_or_else(|| panic!("{key} is not declared: {:#?}", r.secrets))
            .def
            .as_ref()
            .and_then(|def| def.doc.clone())
    };
    for service in ["gosvc", "tssvc", "rssvc", "pysvc"] {
        assert_eq!(
            doc(&format!("{service}.Described")).as_deref(),
            Some("From the option."),
            "{service}"
        );
        assert_eq!(doc(&format!("{service}.Plain")), None, "{service}");
    }
    for service in ["gosvc", "tssvc", "rssvc"] {
        assert_eq!(
            doc(&format!("{service}.Both")).as_deref(),
            Some("From the comment."),
            "{service}"
        );
    }
    // A description and a scope are options of one declaration together.
    use encore_parser::metapb::secret::Scope;
    for name in ["GoShared", "TsShared", "RsShared", "PyShared"] {
        let secret = r
            .secrets
            .values()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("{name} is not declared: {:#?}", r.secrets));
        assert!(
            matches!(secret.scope, Some(Scope::Shared(_))),
            "{name}: {:?}",
            secret.scope
        );
        assert_eq!(
            secret.def.as_ref().and_then(|def| def.doc.as_deref()),
            Some("Shared from the option."),
            "{name}"
        );
    }
    // In a grouped Go declaration an entry's own comment documents it, and an
    // entry without one has the group's.
    assert_eq!(doc("gosvc.Entry").as_deref(), Some("From the entry."));
    assert_eq!(doc("gosvc.InGroup").as_deref(), Some("From the group."));
}

/// The parser reads a description without running the code, so it must be a
/// literal; anything else is refused where it is written, as is an option a
/// secret does not have.
#[test]
fn a_secret_s_description_is_a_literal() {
    let service = |name: &str, lang: &str| {
        FileInput::encore_service(
            format!("{name}/encore.service.json"),
            format!(r#"{{ "name": "{name}", "lang": "{lang}" }}"#),
        )
    };
    let (_, diagnostics) = parse_app(vec![
        service("gosvc", "go"),
        FileInput::go(
            "gosvc/secrets.go",
            "package gosvc\n\nimport \"sdk.encore.dev/v2/secrets\"\n\nconst text = \"x\"\n\nvar a = secrets.New[string](\"A\", secrets.Config{Description: text})\n",
        ),
        service("rssvc", "rust"),
        FileInput::rust(
            "rssvc/src/main.rs",
            "use encore::secrets::Secret;\n\nconst TEXT: &str = \"x\";\n\nstatic A: Secret = Secret::new(\"A\").description(TEXT);\nstatic B: Secret = Secret::new(\"B\").unit(\"s\");\n",
        ),
        service("pysvc", "python"),
        FileInput::python(
            "pysvc/secrets.py",
            "from encore.secrets import Secret\n\nTEXT = \"x\"\n\nA = Secret[str](\"A\", description=TEXT)\nB = Secret[str](\"B\", unit=\"s\")\n",
        ),
        service("tssvc", "typescript"),
        FileInput::typescript(
            "tssvc/secrets.ts",
            "import { secret } from \"@encore.dev/sdk/config\";\n\nconst text = \"x\";\n\nexport const a = secret(\"A\", { description: text });\nexport const b = secret(\"B\", { unit: \"s\" });\n",
        ),
    ]);
    let messages: Vec<&str> = diagnostics.iter().map(|d| d.message.as_str()).collect();
    let count = |needle: &str| messages.iter().filter(|m| m.contains(needle)).count();
    assert_eq!(
        count("the description must be a string literal"),
        3,
        "{messages:#?}"
    );
    assert_eq!(count("is not an option of a secret"), 2, "{messages:#?}");
    // TypeScript's options are read as an object literal, as a metric's are.
    assert_eq!(count("expected string literal"), 1, "{messages:#?}");
    assert_eq!(count("unexpected field"), 1, "{messages:#?}");
}

#[test]
fn optional_secrets_and_required_in_reach_the_metadata() {
    let service = |name: &str, lang: &str| {
        FileInput::encore_service(
            format!("{name}/encore.service.json"),
            format!(r#"{{ "name": "{name}", "lang": "{lang}" }}"#),
        )
    };
    let (metadata, diagnostics) = parse_app(vec![
        service("gosvc", "go"),
        FileInput::go(
            "gosvc/secrets.go",
            r#"package gosvc

import (
	"sdk.encore.dev/v2/env"
	"sdk.encore.dev/v2/secrets"
)

var Opt = secrets.NewOptional[string]("Opt")
var ProdOnly = secrets.NewOptional[string]("ProdOnly", secrets.OptionalConfig{RequiredIn: env.Production})
var Custom = secrets.NewOptional[string]("Custom", secrets.OptionalConfig{Scope: secrets.Shared, RequiredIn: "production | name(staging)"})
"#,
        ),
        service("rssvc", "rust"),
        FileInput::rust(
            "rssvc/src/main.rs",
            r#"use encore::env;
use encore::secrets::OptionalSecret;

static OPT: OptionalSecret = OptionalSecret::new("Opt");
static PROD_ONLY: OptionalSecret = OptionalSecret::new("ProdOnly").required_in(env::PRODUCTION);
static PROD_EXCEPT_CANARY: OptionalSecret = OptionalSecret::new("ProdExceptCanary").required_in("production ~ name(canary)");
"#,
        ),
        service("pysvc", "python"),
        FileInput::python(
            "pysvc/secrets.py",
            r#"from encore.secrets import OptionalSecret

OPT = OptionalSecret[str]("Opt")
PROD_ONLY = OptionalSecret[str]("ProdOnly", required_in="production")
SHARED_REF = OptionalSecret[str].named("Custom")
"#,
        ),
        service("tssvc", "typescript"),
        FileInput::typescript(
            "tssvc/secrets.ts",
            r#"import { optionalSecret } from "@encore.dev/sdk/config";

export const opt = optionalSecret("Opt");
export const prodOnly = optionalSecret("ProdOnly", { requiredIn: "production | name(staging)" });
"#,
        ),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");

    let proto = app_metadata_to_proto(&metadata, &[], &[], &[], &Default::default()).data;
    let secrets = &proto.resources.as_ref().unwrap().secrets;

    for key in ["gosvc.Opt", "rssvc.Opt", "pysvc.Opt", "tssvc.Opt"] {
        let s = secrets.get(key).unwrap_or_else(|| panic!("missing {key}"));
        assert!(s.optional, "{key} should be optional");
        assert!(s.required_in.is_none(), "{key} should have no required_in");
    }

    for key in ["gosvc.ProdOnly", "rssvc.ProdOnly", "pysvc.ProdOnly"] {
        let s = secrets.get(key).unwrap_or_else(|| panic!("missing {key}"));
        assert!(s.optional, "{key} should be optional");
        let req = s.required_in.as_ref().expect("required_in set");
        assert_eq!(req.source, "production");
        let roundtrip = encore_parser::to_proto::envset_from_proto(req).expect("roundtrips");
        assert!(roundtrip.may_match_type(encore_envset::EnvType::Production));
        assert!(!roundtrip.may_match_type(encore_envset::EnvType::Preview));
    }

    let custom = secrets.get("Custom").expect("shared Custom");
    assert!(custom.optional);
    let req = encore_parser::to_proto::envset_from_proto(custom.required_in.as_ref().unwrap())
        .expect("roundtrips");
    assert!(req.matches(&encore_envset::EnvInfo {
        name: "staging",
        env_type: encore_envset::EnvType::Development,
    }));
    assert!(!req.matches(&encore_envset::EnvInfo {
        name: "dev",
        env_type: encore_envset::EnvType::Development,
    }));

    let prod_except_canary = secrets
        .get("rssvc.ProdExceptCanary")
        .expect("rssvc.ProdExceptCanary");
    let prod_set = encore_parser::to_proto::envset_from_proto(
        prod_except_canary.required_in.as_ref().unwrap(),
    )
    .expect("roundtrips");
    assert!(prod_set.matches(&encore_envset::EnvInfo {
        name: "prod",
        env_type: encore_envset::EnvType::Production,
    }));
    assert!(!prod_set.matches(&encore_envset::EnvInfo {
        name: "canary",
        env_type: encore_envset::EnvType::Production,
    }));
}

#[test]
fn invalid_required_in_is_rejected_in_every_language() {
    let service = |name: &str, lang: &str| {
        FileInput::encore_service(
            format!("{name}/encore.service.json"),
            format!(r#"{{ "name": "{name}", "lang": "{lang}" }}"#),
        )
    };
    let (_, diagnostics) = parse_app(vec![
        service("gosvc", "go"),
        FileInput::go(
            "gosvc/secrets.go",
            "package gosvc\nimport \"sdk.encore.dev/v2/secrets\"\nvar a = secrets.NewOptional[string](\"A\", secrets.OptionalConfig{RequiredIn: \"prod\"})\n",
        ),
        service("rssvc", "rust"),
        FileInput::rust(
            "rssvc/src/main.rs",
            "use encore::secrets::OptionalSecret;\nstatic A: OptionalSecret = OptionalSecret::new(\"A\").required_in(\"prod\");\n",
        ),
        service("pysvc", "python"),
        FileInput::python(
            "pysvc/secrets.py",
            "from encore.secrets import OptionalSecret\nA = OptionalSecret[str](\"A\", required_in=\"prod\")\n",
        ),
        service("tssvc", "typescript"),
        FileInput::typescript(
            "tssvc/secrets.ts",
            "import { optionalSecret } from \"@encore.dev/sdk/config\";\nexport const a = optionalSecret(\"A\", { requiredIn: \"prod\" });\n",
        ),
    ]);
    let count = diagnostics
        .iter()
        .filter(|d| d.message.contains("invalid environment set"))
        .count();
    assert_eq!(count, 4, "{diagnostics:#?}");
}

#[test]
fn rust_required_in_verifies_encore_env_resolution() {
    let service = FileInput::encore_service(
        "rssvc/encore.service.json",
        r#"{ "name": "rssvc", "lang": "rust" }"#,
    );

    // Valid forms: qualified, aliased module, aliased constant, glob import,
    // child module with its own glob despite parent shadow, and `use super::env`.
    let (metadata, diagnostics) = parse_app(vec![
        service.clone(),
        FileInput::rust(
            "rssvc/src/main.rs",
            r#"
use encore::secrets::OptionalSecret;
use encore::env;
use encore::env as my_env;
use encore::env::PRODUCTION as PROD;
const PRODUCTION: &str = "not-encore";

static QUALIFIED: OptionalSecret = OptionalSecret::new("Qualified").required_in(encore::env::PRODUCTION);
static ALIASED_MOD: OptionalSecret = OptionalSecret::new("AliasedMod").required_in(my_env::DEPLOYED);
static ALIASED_CONST: OptionalSecret = OptionalSecret::new("AliasedConst").required_in(PROD);

mod inner {
    use encore::secrets::OptionalSecret;
    use encore::env::*;
    static GLOB: OptionalSecret = OptionalSecret::new("Glob").required_in(PRODUCTION);
}

mod super_alias {
    use encore::secrets::OptionalSecret;
    use super::env;
    static SUPER_ENV: OptionalSecret = OptionalSecret::new("SuperEnv").required_in(env::PREVIEW);
}
"#,
        ),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    let proto = app_metadata_to_proto(&metadata, &[], &[], &[], &Default::default()).data;
    let secrets = &proto.resources.as_ref().unwrap().secrets;
    assert_eq!(
        secrets["rssvc.Qualified"]
            .required_in
            .as_ref()
            .unwrap()
            .source,
        "production"
    );
    assert_eq!(
        secrets["rssvc.AliasedMod"]
            .required_in
            .as_ref()
            .unwrap()
            .source,
        "deployed"
    );
    assert_eq!(
        secrets["rssvc.AliasedConst"]
            .required_in
            .as_ref()
            .unwrap()
            .source,
        "production"
    );
    assert_eq!(
        secrets["rssvc.Glob"].required_in.as_ref().unwrap().source,
        "production"
    );
    assert_eq!(
        secrets["rssvc.SuperEnv"]
            .required_in
            .as_ref()
            .unwrap()
            .source,
        "preview"
    );

    // Invalid forms: unrelated module, unimported identifier, shadowed glob, non-encore import.
    let (_, diagnostics) = parse_app(vec![
        service,
        FileInput::rust(
            "rssvc/src/main.rs",
            r#"
use encore::secrets::OptionalSecret;

static UNRELATED: OptionalSecret = OptionalSecret::new("Unrelated").required_in(other::PRODUCTION);
static BARE: OptionalSecret = OptionalSecret::new("Bare").required_in(PRODUCTION);

mod shadowed_const {
    use encore::secrets::OptionalSecret;
    use encore::env::*;
    const PRODUCTION: &str = "development";
    static S: OptionalSecret = OptionalSecret::new("ShadowedConst").required_in(PRODUCTION);
}

mod shadowed_use {
    use encore::secrets::OptionalSecret;
    use encore::env::*;
    use other::PRODUCTION;
    static S: OptionalSecret = OptionalSecret::new("ShadowedUse").required_in(PRODUCTION);
}
"#,
        ),
    ]);
    let count = diagnostics
        .iter()
        .filter(|d| d.message.contains("`encore::env` constant"))
        .count();
    assert_eq!(count, 4, "{diagnostics:#?}");
}

#[test]
fn required_config_field_cannot_reference_optional_secret() {
    let service = FileInput::encore_service(
        "tssvc/encore.service.json",
        r#"{ "name": "tssvc", "lang": "typescript" }"#,
    );

    // Required Secret<"OptKey"> field referencing an optionalSecret("OptKey") is rejected.
    let (_, diagnostics) = parse_app(vec![
        service.clone(),
        FileInput::typescript(
            "tssvc/config.ts",
            r#"
import { config, optionalSecret, type Secret } from "@encore.dev/sdk/config";
export const optKey = optionalSecret("OptKey");
interface Cfg {
    key: Secret<"OptKey">;
}
export const cfg = config<Cfg>("cfg");
"#,
        ),
    ]);
    assert!(
        diagnostics
            .iter()
            .any(|d| d.message.contains("optional secret \"OptKey\"")),
        "{diagnostics:#?}"
    );

    // OptionalSecret<"OptKey">, Secret<"OptKey"> | null, and optional property
    // `Secret<"OptKey">` fields referencing optionalSecret("OptKey") are accepted.
    let (_, diagnostics) = parse_app(vec![
        service,
        FileInput::typescript(
            "tssvc/config.ts",
            r#"
import { config, optionalSecret, type OptionalSecret, type Secret } from "@encore.dev/sdk/config";
export const optKey = optionalSecret("OptKey");
interface Cfg {
    key: OptionalSecret<"OptKey">;
    nullableKey: Secret<"OptKey"> | null;
    optionalKey?: Secret<"OptKey">;
}
export const cfg = config<Cfg>("cfg");
"#,
        ),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
}

#[test]
fn a_buckets_storage_class_lifecycle_and_retention_reach_the_metadata() {
    use encore_parser::metapb::bucket::{LifecycleRule, StorageClass};

    let proto = parse_to_proto(
        r#"
import { Bucket } from "@encore.dev/sdk/storage/objects";
export const uploads = new Bucket("uploads", {
  versioned: true,
  storageClass: "cold",
  lifecycle: [
    { prefix: "logs/", moveToInfrequentAfterDays: 30, moveToColdAfterDays: 90, deleteAfterDays: 365 },
    { keepNoncurrentVersions: 5 },
  ],
  retention: { days: 30 },
  objectRetention: true,
});
export const plain = new Bucket("plain");
"#,
    );
    let r = proto.resources.expect("resources");
    let uploads = &r.buckets["uploads"];
    assert_eq!(uploads.storage_class, StorageClass::Cold as i32);
    assert_eq!(
        uploads.lifecycle,
        vec![
            LifecycleRule {
                prefix: Some("logs/".into()),
                move_to_infrequent_after_days: Some(30),
                move_to_cold_after_days: Some(90),
                delete_after_days: Some(365),
                ..Default::default()
            },
            LifecycleRule {
                keep_noncurrent_versions: Some(5),
                ..Default::default()
            },
        ]
    );
    assert_eq!(uploads.retention_days, Some(30));
    assert!(uploads.object_retention);

    let plain = &r.buckets["plain"];
    assert_eq!(plain.storage_class, StorageClass::Standard as i32);
    assert!(plain.lifecycle.is_empty());
    assert_eq!(plain.retention_days, None);
    assert!(!plain.object_retention);
}

/// A ClickHouse database is a resource of its own in the metadata, beside a
/// Postgres one of the same name, and each use records its access level.
#[test]
fn converts_clickhouse_databases_and_their_usage() {
    use encore_parser::metapb::click_house_database_usage::Operation as Op;
    use encore_parser::{FileRole, parse_app_with_usage};

    let main = r#"use encore::storage::clickhouse::Database;

/// The analytics events.
static EVENTS: Database = Database::new("events").tag("data", "analytics");
static ORDERS: encore::storage::postgres::Database =
    encore::storage::postgres::Database::new("events");

async fn run() {
    EVENTS.read().query("SELECT 1").fetch_all::<u8>().await;
    EVENTS.exec("ALTER TABLE events DELETE WHERE 1").await;
    EVENTS.admin();
}

fn main() {}
"#;
    let parsed = parse_app_with_usage(vec![
        FileInput::app_manifest(native_path("/app/encore.app.json"), "{}"),
        FileInput::encore_service(
            native_path("/app/api/encore.service.json"),
            r#"{ "name": "api", "lang": "rust" }"#,
        ),
        FileInput::new(
            native_path("/app/api/Cargo.toml"),
            "[package]\nname = \"api\"\nversion = \"0.1.0\"\n",
            FileRole::CargoToml,
        ),
        FileInput::rust(native_path("/app/api/src/main.rs"), main),
    ]);
    let diagnostics = &parsed.diagnostics;
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");

    let proto = parsed.to_proto().data;
    let r = proto.resources.as_ref().expect("resources");
    assert!(r.sql_databases.contains_key("events"));
    let events = &r.clickhouse_databases["events"];
    assert_eq!(events.name, "events");
    let def = events.def.as_ref().expect("a def");
    assert_eq!(def.doc.as_deref(), Some("The analytics events."));
    assert_eq!(def.tags.get("data").map(String::as_str), Some("analytics"));
    assert!(def.migrations.is_empty());
    assert!(def.migrations_dir.is_none());
    assert!(def.defined_at.is_some());

    let used = &r.services["api"]
        .def
        .as_ref()
        .expect("a def")
        .resource_usage
        .as_ref()
        .expect("usage")
        .clickhouse_databases;
    assert_eq!(used.len(), 1, "{used:#?}");
    assert_eq!(used[0].database, "events");
    let operations: Vec<Vec<i32>> = used[0]
        .records
        .iter()
        .map(|record| record.operations.clone())
        .collect();
    assert_eq!(
        operations,
        [
            vec![Op::ReadAccess as i32],
            vec![Op::ReadAccess as i32, Op::WriteAccess as i32],
            vec![
                Op::ReadAccess as i32,
                Op::WriteAccess as i32,
                Op::AdminAccess as i32
            ],
        ]
    );
}
