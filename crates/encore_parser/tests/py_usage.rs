//! Python resource usage (ADR 0004): every reference to a Bind — in its own
//! module, imported by name or through a module, re-exported by a package —
//! resolves to the resource it names and the operations it performs,
//! attributed to the service whose directory holds it; or it is rejected with
//! a diagnostic.

use std::collections::BTreeMap;

use salsa::Setter;

use encore_parser::Database;
use encore_parser::ir::{Diagnostic, ErrorCode, Operation, Resource, ServiceUsage};
use encore_parser::queries::{self, FileRole, SourceFile, Workspace};
use encore_parser::testing::{executed_queries, native_path};
use encore_parser::usage::{app_usage, usage_records};

use Operation::*;

/// A Python app at `/app` with a `pyproject.toml` at its root: `files` as
/// (path under /app, contents). Paths ending in `encore.service.json` are
/// service configs, and those ending in `encore.app.json` the app manifest.
struct App {
    db: Database,
    ws: Workspace,
    files: BTreeMap<String, SourceFile>,
}

impl App {
    fn new(files: &[(&str, &str)]) -> App {
        let db = Database::with_event_log();
        let mut all = vec![("pyproject.toml", "[project]\nname = \"app\"\n")];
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
                } else if path.ends_with("pyproject.toml") {
                    FileRole::PyProject
                } else {
                    FileRole::Python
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
    format!(r#"{{ "name": "{name}", "lang": "python" }}"#)
}

/// A bucket declared outside any service, as shared library code may.
const STORAGE: &str =
    "from encore.storage.objects import Bucket\n\nuploads = Bucket(\"uploads\")\n";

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
        ("shared/__init__.py", ""),
        ("shared/storage.py", STORAGE),
        ("users/encore.service.json", &users),
        (
            "users/db.py",
            "from encore.storage import postgres\n\nDB = postgres.Database(\"users\")\n",
        ),
        (
            "users/main.py",
            r#"from shared.storage import uploads
from db import DB


async def save(data):
    await DB.exec("insert into users default values")
    await uploads.upload("avatar", data)
    return DB.connection_string
"#,
        ),
        ("billing/encore.service.json", &billing),
        (
            "billing/main.py",
            r#"import shared.storage


async def invoice():
    return await shared.storage.uploads.download("invoice")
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
fn locals_and_parameters_that_shadow_a_bind_are_not_usages() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/db.py",
            r#"from encore.storage.postgres import Database

DB = Database("users")


def local():
    DB = {"exec": 1}
    return DB["exec"]


def parameter(DB):
    return DB.exec()


def comprehension(items):
    return [DB.exec() for DB in items]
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
            "users/db.py",
            r#"from encore.storage.postgres import Database

DB = Database("users")

alias = DB


def helper(db):
    pass


def uses():
    helper(DB)
    query = DB.query
    return getattr(DB, "exec"), query
"#,
        ),
    ]);
    let diags = app.diagnostics();
    let invalid: Vec<&Diagnostic> = diags
        .iter()
        .filter(|d| d.code == ErrorCode::InvalidResourceUsage)
        .collect();
    assert_eq!(invalid.len(), 4, "{diags:#?}");
}

#[test]
fn a_usage_outside_any_service_is_rejected() {
    let app = App::new(&[
        ("shared/__init__.py", ""),
        ("shared/storage.py", STORAGE),
        (
            "lib/save.py",
            "from shared.storage import uploads\n\n\nasync def save(data):\n    await uploads.upload(\"x\", data)\n",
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
            "users/db.py",
            "from encore.storage.postgres import Database\n\nDB = Database(\"users\")\n",
        ),
        ("billing/encore.service.json", &billing),
        (
            "billing/main.py",
            r#"from encore.storage.objects import Bucket
from encore.storage.postgres import Database

users = Database.named("users")
missing = Bucket.named("nope")


async def charge():
    await users.exec("update users set paid = true")
"#,
        ),
    ]);
    assert_eq!(
        app.ops()["billing"],
        ops([("users", &[DatabaseRead, DatabaseWrite])])
    );
    assert_eq!(app.codes(), vec![ErrorCode::UnknownNamedResource]);
}

#[test]
fn a_bind_re_exported_by_a_package_is_the_same_bind() {
    let users = service("users");
    let app = App::new(&[
        (
            "shared/__init__.py",
            "from .storage import uploads as files\n",
        ),
        ("shared/storage.py", STORAGE),
        ("users/encore.service.json", &users),
        (
            "users/main.py",
            "from shared import files\n\n\nasync def clean():\n    await files.remove(\"old\")\n",
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(app.ops()["users"], ops([("uploads", &[DeleteObject])]));
}

#[test]
fn a_subscription_receives_for_its_service() {
    let users = service("users");
    let mailer = service("mailer");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/topics.py",
            "from encore.pubsub import Topic\n\nsignups = Topic(\"signups\")\n",
        ),
        ("mailer/encore.service.json", &mailer),
        (
            "mailer/main.py",
            r#"from encore.pubsub import Subscription
from users.topics import signups


async def handle(event):
    pass


welcome = Subscription(signups, "welcome", handler=handle)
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
            "users/main.py",
            "from encore.secrets import Secret\n\nAPI_KEY = Secret[str](\"APIKey\")\n\n\ndef key():\n    return API_KEY.value\n",
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(app.ops()["users"], ops([("APIKey", &[ReadSecret])]));
}

#[test]
fn resources_must_be_module_level_assignments() {
    let app = App::new(&[(
        "lib/misplaced.py",
        r#"from encore.storage.objects import Bucket


def wrap(x):
    return x


if True:
    conditional = Bucket("conditional")

wrapped = wrap(Bucket("wrapped"))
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
    let main = "from shared.storage import uploads\n\n\nasync def save(data):\n    await uploads.upload(\"a\", data)\n";
    let mut app = App::new(&[
        ("shared/__init__.py", ""),
        ("shared/storage.py", STORAGE),
        ("users/encore.service.json", &users),
        ("users/main.py", main),
    ]);
    let _ = app.usage();
    let _ = usage_records(&app.db, app.ws);
    app.db.take_events();

    app.edit("users/main.py", &main.replace("async def", "\n\nasync def"));
    let _ = app.usage();
    let records = usage_records(&app.db, app.ws).clone();
    let ran = executed_queries(&app.db, &app.db.take_events());
    let count = |name: &str| ran.iter().filter(|q| *q == name).count();
    assert_eq!(count("py_resolved_uses"), 0, "{ran:?}");
    assert_eq!(count("app_usage"), 0, "{ran:?}");
    assert_eq!(count("usage_records"), 1, "{ran:?}");
    assert_eq!(
        records[0].location.line_start, 7,
        "the record moved with it"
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
            "users/topics.py",
            "from encore.pubsub import Topic\n\nsignups = Topic(\"signups\")\n",
        ),
        ("mailer/encore.service.json", &mailer),
        (
            "mailer/main.py",
            r#"from encore.pubsub import Subscription, Topic

new_users = Topic.named("signups")


async def handle(event):
    pass


welcome = Subscription(new_users, "welcome", handler=handle)


async def resend():
    await new_users.publish({})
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
fn a_named_resources_name_must_be_a_string_literal() {
    let mailer = service("mailer");
    let app = App::new(&[
        ("mailer/encore.service.json", &mailer),
        (
            "mailer/main.py",
            "from encore.pubsub import Topic\n\nNAME = \"signups\"\n\nnew_users = Topic.named(NAME)\n",
        ),
    ]);
    assert_eq!(app.codes(), vec![ErrorCode::InvalidConstructorArguments]);
}

#[test]
fn a_named_call_must_be_the_value_of_a_module_level_variable() {
    let mailer = service("mailer");
    let app = App::new(&[
        (
            "lib/buckets.py",
            "from encore.storage.objects import Bucket\n\navatars = Bucket(\"avatars\")\n",
        ),
        ("mailer/encore.service.json", &mailer),
        (
            "mailer/main.py",
            r#"from encore import pubsub
from encore.storage.objects import Bucket


def wrap(x):
    return x


async def send():
    signups = pubsub.Topic.named("signups")
    await signups.publish({})


class Mailer:
    uploads = Bucket.named("uploads")


if True:
    conditional = Bucket.named("conditional")

wrapped = wrap(Bucket.named("wrapped"))

Bucket.named("unbound")

# Still a Bind: an annotated module-level assignment.
avatars: Bucket = Bucket.named("avatars")
"#,
        ),
    ]);
    let diags = app.diagnostics();
    assert_eq!(
        app.codes(),
        vec![ErrorCode::InvalidResourceBinding; 5],
        "{diags:#?}"
    );
    assert!(
        diags[0]
            .message
            .contains("`Topic.named` must be the value of a module-level variable"),
        "{diags:#?}"
    );
}

#[test]
fn global_secret_reads_and_dynamic_uses_are_untracked() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "lib/keys.py",
            "from encore.secrets import Secret\nKEY = Secret[str](\"ApiKey\", scope=\"global\")\n",
        ),
        (
            "users/main.py",
            r#"from lib.keys import KEY
from encore.secrets import Secret
TRACKED = Secret[str]("TrackedKey", scope="shared")

def read(consume):
    consume(KEY)
    return KEY.value, TRACKED.value
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(app.ops()["users"], ops([("TrackedKey", &[ReadSecret])]));
}

/// A shared secret is declared once in the app; another Python service, which
/// cannot import the declaring one's modules, reads it by name. Its reads are
/// its service's: that is what gives it the secret's value at runtime.
#[test]
fn a_named_shared_secret_is_read_by_the_binding_service() {
    let users = service("users");
    let mailer = service("mailer");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/secrets.py",
            "from encore.secrets import Secret\n\nSUPPORT = Secret[str](\"SupportEmail\", scope=\"shared\")\n\n\ndef support():\n    return SUPPORT.value\n",
        ),
        ("mailer/encore.service.json", &mailer),
        (
            "mailer/main.py",
            r#"from encore import secrets

SUPPORT = secrets.Secret[str].named("SupportEmail")


def sender():
    return SUPPORT.value
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(app.ops()["mailer"], ops([("SupportEmail", &[ReadSecret])]));
    assert_eq!(app.ops()["users"], ops([("SupportEmail", &[ReadSecret])]));
    let mailer_reads: Vec<_> = usage_records(&app.db, app.ws)
        .iter()
        .filter(|r| r.service == "mailer")
        .map(|r| (r.resource.name.clone(), r.operations.clone()))
        .collect();
    assert_eq!(
        mailer_reads,
        [("SupportEmail".to_string(), vec![ReadSecret])]
    );
}

/// `Secret[str].named` binds a shared secret only: a service's own secret is
/// that service's, and a global one is not read through a Bind.
#[test]
fn a_named_secret_must_name_a_declared_shared_secret() {
    let users = service("users");
    let mailer = service("mailer");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/secrets.py",
            "from encore.secrets import Secret\n\nOWN = Secret[str](\"Own\")\nEVERYWHERE = Secret[str](\"Everywhere\", scope=\"global\")\n",
        ),
        ("mailer/encore.service.json", &mailer),
        (
            "mailer/main.py",
            r#"from encore.secrets import Secret

OWN = Secret[str].named("Own")
EVERYWHERE = Secret[str].named("Everywhere")
MISSING = Secret[str].named("Missing")


def read():
    return OWN.value, EVERYWHERE.value, MISSING.value


def misplaced():
    return Secret[str].named("Own")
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
                InvalidResourceBinding,
                "`Secret.named` must be the value of a module-level variable".to_string()
            ),
            (
                UnknownNamedResource,
                "no secret named \"Missing\" is declared in this app".to_string()
            ),
            (
                UnknownNamedResource,
                "secret \"Everywhere\" has global scope, but `named` can only bind shared \
                 secrets; change its scope to shared"
                    .to_string()
            ),
            (
                UnknownNamedResource,
                "secret \"Own\" belongs to service \"users\"; `named` can only bind shared secrets"
                    .to_string()
            ),
        ]
    );
}

#[test]
fn a_generic_named_ordered_topic_supports_publish_and_subscribe() {
    let users = service("users");
    let mailer = service("mailer");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/topics.py",
            "from encore.pubsub import OrderedTopic\nsignups = OrderedTopic[dict[str, int]](\"signups\")\n",
        ),
        ("mailer/encore.service.json", &mailer),
        (
            "mailer/main.py",
            r#"from encore.pubsub import Subscription, OrderedTopic as Ordered
new_users = Ordered[dict[str, int]].named("signups")

async def handle(event):
    pass

welcome = Subscription[dict[str, int]](new_users, "welcome", handler=handle)

async def resend():
    await new_users.publish({"id": 1}, ordering_key="user-1")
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
fn redis_sdk_commands_and_handles_record_permissions() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/main.py",
            r#"from encore.storage.redis import Database

strings = Database("strings")
hashes = Database("hashes")
reads = Database("reads")
writes = Database("writes")
external = Database("external")

async def use_resources():
    await strings.string.get("key")
    await hashes.hash.hset("key", ("field", b"value"))
    reader = reads.read(primary=True)
    writer = writes.write()
    url = external.connection_string.split(":")
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["users"],
        ops([
            ("strings", &[RedisStringRead]),
            ("hashes", &[RedisHashWrite]),
            ("reads", &[RedisRead]),
            ("writes", &[RedisRead, RedisWrite]),
            ("external", &[RedisRead, RedisWrite]),
        ])
    );
}

#[test]
fn redis_fastapi_dependencies_record_handle_permissions() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/resources.py",
            r#"from encore.storage.redis import Database
reads = Database("reads")
writes = Database("writes")
"#,
        ),
        (
            "users/dependencies.py",
            r#"from typing import Annotated
from encore.storage.redis import DatabaseRef, ReadOnlyDatabaseRef
from fastapi import Depends
from users.resources import reads, writes

async def redis_read() -> ReadOnlyDatabaseRef:
    return reads.read()

async def redis_write() -> DatabaseRef:
    return writes.write()

RedisReader = Annotated[ReadOnlyDatabaseRef, Depends(redis_read)]
RedisWriter = Annotated[DatabaseRef, Depends(redis_write)]
"#,
        ),
        (
            "users/router.py",
            r#"from fastapi import APIRouter
from users.dependencies import RedisReader, RedisWriter

router = APIRouter()

@router.get("/{key}")
async def read_value(key: str, db: RedisReader):
    return await db.string.get[str](key)

@router.put("/{key}")
async def store_value(key: str, value: str, db: RedisWriter):
    await db.string.set(key, value)
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["users"],
        ops([
            ("reads", &[RedisRead]),
            ("writes", &[RedisRead, RedisWrite]),
        ])
    );
}

#[test]
fn redis_family_properties_require_a_direct_command() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/main.py",
            r#"from encore.storage.redis import Database

sessions = Database("sessions")

def use():
    strings = sessions.string
    helper(sessions.hash)
    sessions.string.unknown("key")
"#,
        ),
    ]);
    let diags = app.diagnostics();
    assert_eq!(diags.len(), 3, "{diags:#?}");
    assert!(
        diags
            .iter()
            .all(|d| d.code == ErrorCode::InvalidResourceUsage)
    );
}

#[test]
fn imported_redis_sdk_commands_are_resolved() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        ("shared/__init__.py", ""),
        (
            "shared/storage.py",
            "from encore.storage.redis import Database\nsessions = Database(\"sessions\")\n",
        ),
        (
            "users/main.py",
            r#"from shared.storage import sessions

async def save():
    await sessions.string.set("key", b"value")
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(app.ops()["users"], ops([("sessions", &[RedisStringWrite])]));
}

#[test]
fn redis_exported_by_storage_package_records_permissions() {
    for (import, constructor) in [
        ("from encore import storage", "storage.redis.Database"),
        (
            "from encore import storage as store",
            "store.redis.Database",
        ),
        ("import encore.storage", "encore.storage.redis.Database"),
        ("import encore.storage as store", "store.redis.Database"),
    ] {
        let users = service("users");
        let source = format!(
            r#"{import}
sessions = {constructor}("sessions")

async def use():
    await sessions.string.get("key")
    await sessions.hash.hset("key", ("field", b"value"))
"#
        );
        let app = App::new(&[
            ("users/encore.service.json", &users),
            ("users/main.py", &source),
        ]);
        assert_eq!(app.diagnostics(), Vec::new(), "{import}");
        assert_eq!(
            app.ops()["users"],
            ops([("sessions", &[RedisStringRead, RedisHashWrite])]),
            "{import}"
        );
    }
}

#[test]
fn typed_redis_commands_record_permissions() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        ("shared/__init__.py", ""),
        (
            "shared/storage.py",
            "from encore.storage.redis import Database\nsessions = Database(\"sessions\")\n",
        ),
        (
            "users/main.py",
            r#"from shared.storage import sessions
from shared import storage

async def use():
    await sessions.string.get[str]("key")
    await storage.sessions.string.set[int]("counter", 2, get=True)
    await sessions.hash.hgetall[str]("hash")
    await sessions.list.lpop[int]("list")
    await sessions.set.smembers[str]("set")
    await sessions.sorted_set.zrange[str]("sorted", 0, -1)
    await sessions.geo.geosearch[str]("geo", member="place", radius=1)
    await sessions.stream.xread[int](("stream", "0-0"))
    await sessions.pubsub.subscribe[str]("events")
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["users"],
        ops([(
            "sessions",
            &[
                RedisStringRead,
                RedisStringWrite,
                RedisHashRead,
                RedisListWrite,
                RedisSetRead,
                RedisSortedSetRead,
                RedisGeoRead,
                RedisStreamRead,
                RedisSubscribe,
            ]
        )])
    );
}

#[test]
fn typed_redis_commands_cannot_escape_or_hide_unknown_commands() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/main.py",
            r#"from encore.storage.redis import Database
sessions = Database("sessions")

def use():
    command = sessions.string.get[str]
    helper(sessions.string.get[str])
    sessions.string.unknown[str]("key")
"#,
        ),
    ]);
    let diags = app.diagnostics();
    assert_eq!(diags.len(), 3, "{diags:#?}");
    assert!(
        diags
            .iter()
            .all(|d| d.code == ErrorCode::InvalidResourceUsage)
    );
}

#[test]
fn postgres_handles_select_permissions_at_creation() {
    for (expression, expected) in [
        ("DB.read()", vec![DatabaseRead]),
        ("DB.read(primary=True)", vec![DatabaseRead]),
        ("DB.read(True)", vec![DatabaseRead]),
        ("DB.write()", vec![DatabaseRead, DatabaseWrite]),
        (
            "DB.admin()",
            vec![DatabaseRead, DatabaseWrite, DatabaseAdmin],
        ),
    ] {
        let svc = service("users");
        let source = format!(
            r#"from encore.storage.postgres import Database, Queryable
DB = Database("users")
handle = {expression}
alias = handle
query = alias.query

def helper(db: Queryable):
    return db.query("SELECT 1").one()

async def uses():
    await helper(handle)
    await helper({expression})
    await {expression}.query("SELECT 1").one()
    return {expression}.connection_string
"#
        );
        let app = App::new(&[
            ("users/encore.service.json", &svc),
            ("users/main.py", &source),
        ]);
        assert!(
            app.diagnostics().is_empty(),
            "{expression}: {:#?}",
            app.diagnostics()
        );
        assert_eq!(
            app.ops()["users"],
            ops([("users", expected.as_slice())]),
            "{expression}"
        );
    }
}

#[test]
fn postgres_direct_operations_require_writer_access() {
    for expression in [
        "DB.query('SELECT 1')",
        "DB.query('SELECT 1').one()",
        "DB.query('SELECT 1').all()",
        "DB.exec('SELECT 1')",
        "DB.begin()",
        "DB.acquire()",
        "DB.connection_string",
    ] {
        let svc = service("users");
        let source = format!(
            "from encore.storage.postgres import Database\nDB = Database(\"users\")\ndef use():\n    return {expression}\n"
        );
        let app = App::new(&[
            ("users/encore.service.json", &svc),
            ("users/main.py", &source),
        ]);
        assert!(app.diagnostics().is_empty(), "{:#?}", app.diagnostics());
        assert_eq!(
            app.ops()["users"],
            ops([("users", &[DatabaseRead, DatabaseWrite][..])]),
            "{expression}"
        );
    }
}

#[test]
fn streaming_object_operations_infer_permissions() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/main.py",
            r#"from encore.storage.objects import Bucket
uploads = Bucket("uploads")

async def copy(chunks):
    await uploads.upload_stream("input", chunks)
    async for chunk in await uploads.download("output"):
        pass
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["users"],
        ops([("uploads", &[ReadObjectContents, WriteObject])])
    );
}

#[test]
fn recording_to_a_metric_is_recorded_where_its_scope_reaches() {
    let users = service("users");
    let billing = service("billing");
    let app = App::new(&[
        ("shared/__init__.py", ""),
        (
            "shared/telemetry.py",
            "from encore import metrics\n\n\
             SIGNUPS = metrics.Counter(\"signups\", scope=\"shared\")\n\
             REQUESTS = metrics.Counter(\"requests\", scope=\"global\")\n",
        ),
        ("users/encore.service.json", &users),
        (
            "users/metrics.py",
            r#"from typing import TypedDict

from encore import metrics


class Outcome(TypedDict):
    status: int


LOGINS = metrics.Counter("logins")
LATENCY = metrics.HistogramGroup[Outcome]("latency")
"#,
        ),
        (
            "users/main.py",
            r#"from shared.telemetry import SIGNUPS, REQUESTS
from metrics import LOGINS, LATENCY


def count(counter):
    counter.increment()


def login():
    LOGINS.increment()
    LATENCY.with_labels({"status": 200}).record(0.5)
    REQUESTS.increment()
    # Handed to other code by reference, a metric is recorded to there.
    count(SIGNUPS.ref())
"#,
        ),
        ("billing/encore.service.json", &billing),
        (
            "billing/main.py",
            "import shared.telemetry\n\n\n\
             def invoice():\n    shared.telemetry.SIGNUPS.ref().increment()\n",
        ),
    ]);

    assert_eq!(app.diagnostics(), Vec::new());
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
    assert_eq!(got["billing"], ops([("signups", &[RecordMetric])]));
}

#[test]
fn a_python_service_metric_is_recorded_to_by_its_service_only() {
    let users = service("users");
    let billing = service("billing");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/metrics.py",
            "from encore import metrics\n\nLOGINS = metrics.Counter(\"logins\")\n",
        ),
        ("billing/encore.service.json", &billing),
        (
            "billing/main.py",
            "from users.metrics import LOGINS\n\n\n\
             def invoice():\n    LOGINS.increment()\n",
        ),
    ]);
    let diagnostics = app.diagnostics();
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert_eq!(diagnostics[0].code, ErrorCode::InvalidResourceUsage);
    assert!(
        diagnostics[0]
            .message
            .contains("\"logins\" belongs to service \"users\""),
        "{}",
        diagnostics[0].message
    );
}

/// A service binds a shared or global metric declared elsewhere by name; its
/// recordings are its own.
#[test]
fn a_python_named_metric_is_recorded_to_by_the_binding_service() {
    let users = service("users");
    let payments = service("payments");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/metrics.py",
            r#"from typing import TypedDict

from encore import metrics


class Served(TypedDict):
    source: str


LOGINS = metrics.Counter("logins")
SERVED = metrics.CounterGroup[Served]("served", scope="shared", unit="{greeting}")
"#,
        ),
        ("payments/encore.service.json", &payments),
        (
            "payments/main.py",
            r#"from typing import TypedDict

from encore.metrics import Counter, CounterGroup, Histogram


class Served(TypedDict):
    source: str


class Tier(TypedDict):
    tier: str


SERVED = CounterGroup[Served].named("served")
WRONG_KIND = Histogram.named("served")
WRONG_LABELS = CounterGroup[Tier].named("served")
OWN = Counter.named("logins")
OPTIONS = Counter.named("requests", unit="s")


def pay():
    SERVED.with_labels({"source": "card"}).increment()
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
                "metric \"served\" is bound by name as a histogram, but was declared as a \
                 shared counter group"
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
            "users/main.py",
            r#"from typing import TypedDict

from encore import metrics


class Served(TypedDict):
    source: str


SERVED = metrics.CounterGroup[Served]("served", scope="shared")
"#,
        ),
        ("payments/encore.service.json", &payments),
        (
            "payments/main.py",
            r#"from encore.metrics import CounterGroup


class Plain:
    source: str


SERVED = CounterGroup[Plain].named("served")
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
            "label type `Plain` for metric \"served\" is not a TypedDict or dataclass in \
             scope; declare `Plain` as a class deriving from `TypedDict`, or a dataclass"
                .to_string()
        )]
    );
}

/// The messages of the diagnostics with `code`.
fn messages(app: &App, code: ErrorCode) -> Vec<String> {
    app.diagnostics()
        .into_iter()
        .filter(|d| d.code == code)
        .map(|d| d.message)
        .collect()
}

/// A topic and an ordered one, declared by the `users` service.
const TOPICS: &str = r#"from dataclasses import dataclass

from encore import pubsub


@dataclass
class Signup:
    id: int


signups = pubsub.Topic[Signup]("signups")
changes = pubsub.OrderedTopic[Signup]("changes")
"#;

#[test]
fn publishing_a_batch_publishes_and_names_are_plain_reads() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        ("users/topics.py", TOPICS),
        (
            "users/main.py",
            r#"from encore.pubsub import Subscription
from topics import signups, changes


async def handle(event):
    pass


welcome = Subscription(signups, "welcome", handler=handle)


async def signup(events):
    await signups.publish_batch(events)
    await changes.publish_batch(events)
    return signups.name, changes.name, welcome.name
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["users"],
        ops([
            ("changes", &[Publish]),
            ("signups", &[Publish]),
            ("signups.welcome", &[Receive]),
        ])
    );
}

#[test]
fn publishing_is_recorded_and_reading_it_back_or_delivering_it_in_a_test_is_not() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        ("users/topics.py", TOPICS),
        (
            "users/main.py",
            r#"from dataclasses import dataclass

from encore import pubsub, testing
from encore.config import Config
from encore.secrets import Secret
from encore.testing import deliver
from topics import signups, changes

quiet = pubsub.Topic("quiet")
api_key = Secret[str]("APIKey")


@dataclass
class Limits:
    max_items: int


limits = Config[Limits]("limits")


async def handle(event):
    pass


welcome = pubsub.Subscription(quiet, "welcome", handler=handle)


async def signup(event):
    await signups.publish(event)
    await changes.publish(event, ordering_key="ada")


async def test_signup():
    # Granted nothing: a test reads what it published itself.
    testing.published(quiet)
    testing.published(signups)
    # Or hands it to a subscription: nothing either.
    await testing.deliver(welcome)
    await deliver(welcome)
    # A test's own value for a secret or a config is not a read of it.
    testing.set_secret(api_key, "for the test")
    testing.set_config(limits, Limits(max_items=1))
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

#[test]
fn a_topic_reference_asks_for_publishing_however_the_permission_is_imported() {
    let spellings = [
        ("a", "from encore import pubsub", "pubsub.Publisher"),
        ("b", "from encore import pubsub", "pubsub.Publisher[Signup]"),
        ("c", "from encore.pubsub import Publisher", "Publisher"),
        ("d", "from encore.pubsub import Publisher as P", "P[Signup]"),
        ("e", "import encore.pubsub", "encore.pubsub.Publisher"),
        ("f", "import encore.pubsub as ps", "ps.Publisher[Signup]"),
    ];
    let users = service("users");
    let mut files: Vec<(String, String)> = vec![
        ("users/encore.service.json".into(), users),
        ("users/topics.py".into(), TOPICS.into()),
        // Library code takes the handle, whatever service hands it over.
        ("lib/__init__.py".into(), String::new()),
        (
            "lib/notify.py".into(),
            "async def notify(publisher, event):\n    await publisher.publish(event)\n".into(),
        ),
    ];
    for (svc, import, perm) in spellings {
        files.push((format!("{svc}/encore.service.json"), service(svc)));
        files.push((
            format!("{svc}/main.py"),
            format!(
                "{import}\nfrom encore.pubsub import Topic\nfrom lib.notify import notify\nfrom users.topics import Signup\n\n\
                 signups = Topic[Signup].named(\"signups\")\n\
                 publisher = signups.ref({perm})\n\n\n\
                 async def signup(event):\n    await notify(publisher, event)\n    await notify(signups.ref({perm}), event)\n"
            ),
        ));
    }
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str()))
        .collect();
    let app = App::new(&files);
    assert_eq!(app.diagnostics(), Vec::new());
    let got = app.ops();
    for (svc, _, perm) in spellings {
        assert_eq!(got[svc], ops([("signups", &[Publish])]), "{perm}");
    }
}

#[test]
fn a_reference_asks_for_a_combination_the_app_declares() {
    let users = service("users");
    let orders = service("orders");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        ("users/topics.py", TOPICS),
        (
            "shared/__init__.py",
            "from .perms import Notifier as SharedNotifier\n",
        ),
        (
            "shared/perms.py",
            r#"import typing

from encore import pubsub


class Publishing(pubsub.Publisher, typing.Protocol):
    """Publishes to a topic."""


@typing.runtime_checkable
class Notifier(Publishing, pubsub.Publisher, typing.Protocol):
    pass
"#,
        ),
        (
            "users/main.py",
            r#"from typing import Protocol

from encore import pubsub
from topics import signups, changes, Signup


class Announcer(pubsub.Publisher[Signup], Protocol): ...


class Changer(pubsub.OrderedPublisher[Signup], Protocol):
    """Publishes changes."""
    ...


announcer = signups.ref(Announcer)
changer = changes.ref(Changer)
"#,
        ),
        ("orders/encore.service.json", &orders),
        (
            "orders/main.py",
            r#"from encore.pubsub import Topic
from shared import SharedNotifier
from shared.perms import Notifier
from .perms import Local

signups = Topic.named("signups")
notifier = signups.ref(Notifier)
shared = signups.ref(SharedNotifier)
local = signups.ref(Local)
"#,
        ),
        (
            "orders/perms.py",
            "from typing_extensions import Protocol\nfrom shared.perms import Notifier\n\n\nclass Local(Notifier, Protocol): ...\n",
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    let got = app.ops();
    assert_eq!(
        got["users"],
        ops([("changes", &[Publish]), ("signups", &[Publish])])
    );
    assert_eq!(got["orders"], ops([("signups", &[Publish])]));
}

#[test]
fn a_reference_that_does_not_name_one_permission_is_rejected() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        ("users/topics.py", TOPICS),
        (
            "users/main.py",
            r#"from typing import Protocol

from encore import pubsub
from topics import signups, changes, Signup


class NotProtocol(pubsub.Publisher):
    pass


class WithMethod(pubsub.Publisher, Protocol):
    def extra(self) -> None: ...


class UnknownBase(dict, Protocol): ...


class Nested(UnknownBase, Protocol): ...


several = signups.ref(pubsub.Publisher, NotProtocol)
none = signups.ref()
ordered_none = changes.ref()
not_protocol = signups.ref(NotProtocol)
with_method = signups.ref(WithMethod)
unknown_base = signups.ref(Nested)
not_a_class = signups.ref(Signup)
not_a_permission = signups.ref(pubsub.Topic)
unordered = changes.ref(pubsub.Publisher)
ordered = signups.ref(pubsub.OrderedPublisher[Signup])
"#,
        ),
    ]);
    let found = messages(&app, ErrorCode::InvalidResourceRef);
    let expected = [
        "a reference takes one permission: to ask for several, declare \
         `class Name(pubsub.Publisher, NotProtocol, Protocol): ...` and pass `Name`",
        "a reference must state the permission it grants, as `ref(pubsub.Publisher)`",
        "a reference must state the permission it grants, as `ref(pubsub.OrderedPublisher)`",
        "`NotProtocol` is not a `Protocol`: declare it `class NotProtocol(…, Protocol): ...`, \
         with `Protocol` from `typing`",
        "`WithMethod` declares members of its own",
        "`UnknownBase`'s base `dict` is not a permission",
        "`Signup` declares members of its own",
        "`Topic` is not a valid resource reference permission",
        "topic \"changes\" is ordered: a reference to it asks for `pubsub.OrderedPublisher`, \
         not `Publisher`",
        "topic \"signups\" is not ordered: a reference to it asks for `pubsub.Publisher`, not \
         `OrderedPublisher`",
    ];
    assert_eq!(found.len(), expected.len(), "{found:#?}");
    for (got, want) in found.iter().zip(expected) {
        assert!(
            got.starts_with(want),
            "{got:?} does not start with {want:?}"
        );
    }
    // Nothing is granted by a reference that is rejected.
    assert_eq!(app.ops().get("users"), None);
}

#[test]
fn edits_that_leave_references_alone_do_not_re_derive_permissions() {
    let users = service("users");
    let perms = "from typing import Protocol\n\nfrom encore import pubsub\n\n\nclass Notifier(pubsub.Publisher, Protocol): ...\n";
    let main = "from perms import Notifier\nfrom topics import signups\n\nnotifier = signups.ref(Notifier)\n";
    let mut app = App::new(&[
        ("users/encore.service.json", &users),
        ("users/topics.py", TOPICS),
        ("users/perms.py", perms),
        ("users/main.py", main),
    ]);
    assert_eq!(app.ops()["users"], ops([("signups", &[Publish])]));
    app.db.take_events();

    app.edit(
        "users/perms.py",
        &perms.replace("\n\nclass", "\n\n\n\nclass"),
    );
    app.edit(
        "users/main.py",
        &main.replace("\nnotifier", "\n\n\nnotifier"),
    );
    assert_eq!(app.ops()["users"], ops([("signups", &[Publish])]));
    let ran = executed_queries(&app.db, &app.db.take_events());
    let count = |name: &str| ran.iter().filter(|q| *q == name).count();
    assert_eq!(count("py_resolved_uses"), 0, "{ran:?}");
    assert_eq!(count("app_usage"), 0, "{ran:?}");
}

/// A command the app names itself is granted what Redis says of it, read from
/// its name, which must be a string literal.
#[test]
fn a_raw_redis_command_is_granted_what_its_name_says() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/main.py",
            r#"from encore.storage.redis import Database

hot = Database("hot")
docs = Database("docs")

async def use_resources(name: str):
    await hot.command("OBJECT").arg("FREQ").key("k").invoke()
    await docs.json.get("doc")
    await hot.command("KEYS").arg("*").invoke()
    await hot.command(name).invoke()
"#,
        ),
    ]);
    let diags = app.diagnostics();
    let messages: Vec<&str> = diags.iter().map(|d| d.message.as_str()).collect();
    assert_eq!(messages.len(), 2, "{diags:#?}");
    assert!(
        messages[0].contains("`KEYS` cannot be sent"),
        "{messages:#?}"
    );
    assert!(messages[1].contains("string literal"), "{messages:#?}");
    assert_eq!(
        app.ops()["users"],
        ops([("hot", &[RedisGenericRead]), ("docs", &[RedisJsonRead])])
    );
}

/// A Redis database bound by name is the declared one, and its batches,
/// connections and scripts are granted every family; its new commands their
/// own.
#[test]
fn redis_named_databases_batches_and_new_commands_record_permissions() {
    let users = service("users");
    let billing = service("billing");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/main.py",
            r#"from encore.storage.redis import Database

sessions = Database("sessions")
queues = Database("queues")
visits = Database("visits")

async def use_resources():
    await queues.list.blpop("jobs", timeout=1)
    await queues.sorted_set.bzmpop("z", which="min", timeout=1)
    await visits.hyperloglog.pfadd("day", "u")
    await visits.bitmap.bitfield("b").get("u8", 0).invoke()
    async for _ in visits.generic.scan_iter():
        pass
    pipe = sessions.pipeline()
"#,
        ),
        ("billing/encore.service.json", &billing),
        (
            "billing/main.py",
            r#"from encore.storage.redis import Database

sessions = Database.named("sessions")

async def use():
    await sessions.string.get("k")
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["users"],
        ops([
            ("queues", &[RedisListWrite, RedisSortedSetWrite]),
            ("sessions", &[RedisRead, RedisWrite]),
            (
                "visits",
                &[RedisGenericRead, RedisBitmapWrite, RedisHyperLogLogWrite]
            ),
        ])
    );
    assert_eq!(
        app.ops()["billing"],
        ops([("sessions", &[RedisStringRead])])
    );
}

#[test]
fn the_new_bucket_methods_record_their_operations() {
    let users = service("users");
    let app = App::new(&[
        ("shared/__init__.py", ""),
        ("shared/storage.py", STORAGE),
        ("users/encore.service.json", &users),
        (
            "users/main.py",
            r#"from datetime import datetime

from shared.storage import uploads


async def run():
    async for v in uploads.list_versions(prefix="a"):
        pass
    await uploads.update_attrs("a", cache_control="no-store")
    await uploads.extend_retention("a", datetime.now())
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
fn the_if_match_methods_record_operations_of_their_own() {
    let users = service("users");
    let billing = service("billing");
    let app = App::new(&[
        ("shared/__init__.py", ""),
        ("shared/storage.py", STORAGE),
        ("users/encore.service.json", &users),
        (
            "users/main.py",
            r#"from shared.storage import uploads


async def run():
    attrs = await uploads.attrs("a")
    await uploads.upload_if_match("a", b"x", attrs, content_type="text/plain")
    await uploads.remove_if_match("b", attrs)
"#,
        ),
        ("billing/encore.service.json", &billing),
        (
            "billing/main.py",
            r#"from shared.storage import uploads


async def run(attrs):
    await uploads.upload_if_match("a", b"x", attrs)
"#,
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    let got = app.ops();
    assert_eq!(
        got["users"],
        ops([(
            "uploads",
            &[GetObjectMetadata, WriteObjectIfMatch, DeleteObjectIfMatch]
        )])
    );
    // A revision-matched write implies no plain write: the platform grants
    // what each needs.
    assert_eq!(got["billing"], ops([("uploads", &[WriteObjectIfMatch])]));
}

#[test]
fn an_if_match_reference_asks_for_only_its_operation() {
    let users = service("users");
    let billing = service("billing");
    let app = App::new(&[
        ("shared/__init__.py", ""),
        ("shared/storage.py", STORAGE),
        ("users/encore.service.json", &users),
        (
            "users/main.py",
            "from encore.storage import objects\nfrom shared.storage import uploads\n\n\
             store = uploads.ref(objects.IfMatchUploader)\n",
        ),
        ("billing/encore.service.json", &billing),
        (
            "billing/main.py",
            "from encore.storage.objects import IfMatchRemover\n\
             from shared.storage import uploads\n\n\
             store = uploads.ref(IfMatchRemover)\n",
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    let got = app.ops();
    assert_eq!(got["users"], ops([("uploads", &[WriteObjectIfMatch])]));
    assert_eq!(got["billing"], ops([("uploads", &[DeleteObjectIfMatch])]));
}

#[test]
fn a_bucket_reference_asks_for_one_permission_however_it_is_imported() {
    let spellings = [
        (
            "a",
            "from encore.storage import objects",
            "objects.Uploader",
        ),
        (
            "b",
            "from encore.storage.objects import Uploader",
            "Uploader",
        ),
        ("c", "from encore.storage.objects import Uploader as U", "U"),
        (
            "d",
            "import encore.storage.objects",
            "encore.storage.objects.Uploader",
        ),
        ("e", "import encore.storage.objects as obj", "obj.Uploader"),
    ];
    let mut files: Vec<(String, String)> = vec![
        ("shared/__init__.py".into(), String::new()),
        ("shared/storage.py".into(), STORAGE.into()),
    ];
    for (svc, import, perm) in spellings {
        files.push((format!("{svc}/encore.service.json"), service(svc)));
        files.push((
            format!("{svc}/main.py"),
            format!(
                "{import}\nfrom shared.storage import uploads\n\nstore = uploads.ref({perm})\n"
            ),
        ));
    }
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str()))
        .collect();
    let app = App::new(&files);
    assert_eq!(app.diagnostics(), Vec::new());
    let got = app.ops();
    for (svc, _, perm) in spellings {
        assert_eq!(got[svc], ops([("uploads", &[WriteObject])]), "{perm}");
    }
}

#[test]
fn a_bucket_reference_asks_for_a_combination_the_app_declares() {
    let users = service("users");
    let billing = service("billing");
    let app = App::new(&[
        ("shared/__init__.py", ""),
        ("shared/storage.py", STORAGE),
        (
            "shared/perms.py",
            r#"from typing import Protocol

from encore.storage import objects


class Cleaner(objects.Lister, objects.Remover, Protocol):
    """Lists and removes."""
"#,
        ),
        ("users/encore.service.json", &users),
        (
            "users/main.py",
            r#"from typing import Protocol

from encore.storage import objects
from shared.perms import Cleaner
from shared.storage import uploads


class Editor(Cleaner, objects.AttrsUpdater, Protocol): ...


cleaner = uploads.ref(Cleaner)
editor = uploads.ref(Editor)
"#,
        ),
        ("billing/encore.service.json", &billing),
        (
            "billing/main.py",
            "from encore.storage import objects\nfrom shared.storage import uploads\n\n\
             everything = uploads.ref(objects.ReadWriter)\n",
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    let got = app.ops();
    assert_eq!(
        got["users"],
        ops([(
            "uploads",
            &[ListObjects, UpdateObjectMetadata, DeleteObject]
        )])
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
                SignedUploadUrl,
                SignedDownloadUrl
            ]
        )])
    );
}

#[test]
fn a_bucket_reference_that_does_not_name_one_permission_is_rejected() {
    let users = service("users");
    let app = App::new(&[
        ("shared/__init__.py", ""),
        ("shared/storage.py", STORAGE),
        ("users/encore.service.json", &users),
        (
            "users/main.py",
            r#"from encore import pubsub
from encore.storage import objects
from shared.storage import uploads

several = uploads.ref(objects.Uploader, objects.Lister)
none = uploads.ref()
unreadable = uploads.ref(objects.Uploader | objects.Lister)
not_a_bucket_permission = uploads.ref(pubsub.Publisher)
"#,
        ),
    ]);
    let found = messages(&app, ErrorCode::InvalidResourceRef);
    let expected = [
        "a reference takes one permission: to ask for several, declare \
         `class Name(objects.Uploader, objects.Lister, Protocol): ...` and pass `Name`",
        "a reference must state the permission it grants, as `ref(objects.Uploader)`",
        "a reference's argument must be a permission of the SDK (`objects.Uploader`, \
         `pubsub.Publisher`, …)",
        "`Publisher` is not a valid permission for a bucket",
    ];
    assert_eq!(found.len(), expected.len(), "{found:#?}");
    for (got, want) in found.iter().zip(expected) {
        assert!(
            got.starts_with(want),
            "{got:?} does not start with {want:?}"
        );
    }
    assert_eq!(app.ops().get("users"), None);
}

#[test]
fn clickhouse_handles_select_their_access_levels() {
    for (expression, expected) in [
        ("EVENTS.read()", vec![ClickHouseRead]),
        ("EVENTS.write()", vec![ClickHouseRead, ClickHouseWrite]),
        (
            "EVENTS.admin()",
            vec![ClickHouseRead, ClickHouseWrite, ClickHouseAdmin],
        ),
        (
            "EVENTS.query('SELECT 1')",
            vec![ClickHouseRead, ClickHouseWrite],
        ),
        (
            "EVENTS.query('SELECT 1').all()",
            vec![ClickHouseRead, ClickHouseWrite],
        ),
        (
            "EVENTS.exec('SELECT 1')",
            vec![ClickHouseRead, ClickHouseWrite],
        ),
        (
            "EVENTS.insert('events', [])",
            vec![ClickHouseRead, ClickHouseWrite],
        ),
        (
            "EVENTS.connection_string",
            vec![ClickHouseRead, ClickHouseWrite],
        ),
    ] {
        let svc = service("users");
        let source = format!(
            "from encore.storage import clickhouse\n\
             EVENTS = clickhouse.Database(\"events\", migrations=\"./migrations\")\n\
             def use():\n    return {expression}\n"
        );
        let app = App::new(&[
            ("users/encore.service.json", &svc),
            ("users/main.py", &source),
        ]);
        assert!(
            app.diagnostics().is_empty(),
            "{expression}: {:#?}",
            app.diagnostics()
        );
        assert_eq!(
            app.ops()["users"],
            ops([("events", expected.as_slice())]),
            "{expression}"
        );
    }
}

#[test]
fn a_named_clickhouse_database_is_used_as_the_declared_one() {
    let users = service("users");
    let reports = service("reports");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/main.py",
            "from encore.storage.clickhouse import Database\nEVENTS = Database(\"events\")\n",
        ),
        ("reports/encore.service.json", &reports),
        (
            "reports/main.py",
            "from encore.storage.clickhouse import Database\n\
             EVENTS = Database.named(\"events\")\n\
             def report():\n    return EVENTS.read()\n",
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(
        app.ops()["reports"],
        ops([("events", &[ClickHouseRead][..])])
    );
}
/// A cron job routed from its path, as `encore.cron`'s documentation shows.
const CLEANUP: &str = r#"from encore import cron
from fastapi import FastAPI, Request

app = FastAPI()

CLEANUP = cron.Job("cleanup", path="/internal/cleanup", title="Nightly cleanup", every="24h")


@app.post(CLEANUP.path)
async def cleanup(request: Request) -> None:
    pass
"#;

#[test]
fn a_cron_jobs_route_may_be_declared_from_its_path() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        ("users/jobs.py", CLEANUP),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    // A job's properties are what it was declared with: reading one grants
    // nothing, so nothing is recorded.
    assert_eq!(app.ops().get("users"), None);
}

#[test]
fn every_property_of_a_cron_job_may_be_read_from_anywhere() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        ("users/jobs.py", CLEANUP),
        (
            "users/info.py",
            "from users.jobs import CLEANUP\n\n\ndef info():\n    return CLEANUP.name, CLEANUP.path, CLEANUP.title, CLEANUP.every, CLEANUP.schedule\n",
        ),
        // Outside any service, as an admin tool listing the jobs might.
        (
            "admin/jobs.py",
            "from users.jobs import CLEANUP\n\nJOBS = [{\"name\": CLEANUP.name, \"path\": CLEANUP.path}]\n",
        ),
    ]);
    assert_eq!(app.diagnostics(), Vec::new());
    assert_eq!(app.ops().get("users"), None);
}

#[test]
fn a_cron_jobs_unknown_attribute_is_still_rejected() {
    let users = service("users");
    let app = App::new(&[
        ("users/encore.service.json", &users),
        (
            "users/jobs.py",
            "from encore import cron\n\nCLEANUP = cron.Job(\"cleanup\", path=\"/internal/cleanup\", every=\"24h\")\n\n\ndef uses():\n    return CLEANUP._path, CLEANUP.tags\n",
        ),
    ]);
    let diags = app.diagnostics();
    let messages: Vec<&str> = diags
        .iter()
        .filter(|d| d.code == ErrorCode::InvalidResourceUsage)
        .map(|d| d.message.as_str())
        .collect();
    assert_eq!(messages.len(), 2, "{diags:#?}");
    for name in ["_path", "tags"] {
        assert!(
            messages
                .iter()
                .any(|m| m.contains(&format!("`{name}` must be called")) && m.contains("cron job")),
            "{messages:#?}"
        );
    }
}
