//! Python Request Context fields (ADR 0009): `reqctx.Field[T]` declarations
//! anywhere in the app, `reqctx.Field[T].named` Binds, used freely and not
//! tracked, what is validated, and the metadata; and a field declared in Go
//! and referenced from Python.

use std::collections::BTreeMap;
use std::path::Path;

use encore_parser::go_workspace::{GoMirror, golist_facts};
use encore_parser::ir::{Diagnostic, ErrorCode, Operation, Resource};
use encore_parser::queries::{self, FileRole, SourceFile, Workspace};
use encore_parser::usage::{app_usage, usage_records};
use encore_parser::{Database, app_metadata_to_proto, metapb};
use serde_json::{Value, json};

/// An app at `/app`: `files` as (path under /app, contents), plus a go.mod.
/// Roles follow the file names.
struct App {
    db: Database,
    ws: Workspace,
    _mirror: GoMirror,
}

impl App {
    fn new(files: &[(&str, &str)]) -> App {
        // SAFETY: each test sets the same value before it parses; another test's
        // thread may read the environment meanwhile, as it could before edition 2024.
        unsafe {
            std::env::set_var(
                "ENCORE_SDK_PATH",
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sdk/go"),
            );
        }
        let mut db = Database::with_event_log();
        let mut all = vec![
            ("go.mod", "module example.com/app\n\ngo 1.22\n"),
            // The app root is where Python imports of shared modules start.
            ("encore.app.json", r#"{ "id": "app" }"#),
        ];
        all.extend_from_slice(files);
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
                } else if path.ends_with(".py") {
                    FileRole::Python
                } else {
                    FileRole::Go
                };
                SourceFile::new(
                    &db,
                    format!("/app/{path}"),
                    text.to_string(),
                    role,
                    i as u32,
                )
            })
            .collect();
        let mirror = GoMirror::new(&mut db, &inputs, golist_facts::runtime_modules());
        let ws = Workspace::new(&db, inputs, Some(mirror.ws));
        App {
            db,
            ws,
            _mirror: mirror,
        }
    }

    fn diagnostics(&self) -> Vec<Diagnostic> {
        queries::diagnostics(&self.db, self.ws)
    }

    /// The context fields, by name.
    fn fields(&self) -> BTreeMap<String, encore_parser::ir::ContextField> {
        queries::app_metadata(&self.db, self.ws)
            .resources
            .iter()
            .filter_map(|r| match &r.resource {
                Resource::ContextField(f) => Some((f.name.clone(), f.clone())),
                _ => None,
            })
            .collect()
    }

    /// `service → field → operations`.
    fn ops(&self) -> BTreeMap<String, BTreeMap<String, Vec<Operation>>> {
        app_usage(&self.db, self.ws)
            .iter()
            .map(|s| {
                let fields = s
                    .resources
                    .iter()
                    .map(|r| (r.resource.name.clone(), r.operations.clone()))
                    .collect();
                (s.service.clone(), fields)
            })
            .collect()
    }

    fn proto(&self) -> metapb::Data {
        let meta = queries::app_metadata(&self.db, self.ws);
        let definitions = encore_parser::definitions::definitions(&self.db, self.ws);
        let records = usage_records(&self.db, self.ws);
        app_metadata_to_proto(&meta, records, &[], &[], definitions).data
    }
}

fn service(name: &str) -> String {
    format!(r#"{{ "name": "{name}", "lang": "python" }}"#)
}

/// Fields declared in a module outside every service, as shared code
/// declares them.
const AUTH: &str = r#"from dataclasses import dataclass

from encore import reqctx


@dataclass
class UserInfo:
    """Who a request is made for."""

    id: str
    admin: bool = False


#: The signed-in user.
user = reqctx.Field[UserInfo]("user", pubsub=True)

tenant = reqctx.Field[str]("tenant-id", trace=True)
"#;

#[test]
fn a_field_declared_outside_any_service_has_its_config_and_schema() {
    let app = App::new(&[("shared/auth.py", AUTH)]);
    assert!(app.diagnostics().is_empty(), "{:#?}", app.diagnostics());

    let fields = app.fields();
    let user = &fields["user"];
    assert!(user.pubsub);
    assert!(!user.trace);
    let schema: Value = serde_json::from_str(user.json_schema.as_deref().unwrap()).unwrap();
    assert_eq!(schema["type"], "object", "{schema:#}");
    assert_eq!(
        schema["properties"]["id"],
        json!({ "type": "string" }),
        "{schema:#}"
    );
    assert_eq!(
        schema["properties"]["admin"]["type"], "boolean",
        "{schema:#}"
    );
    assert_eq!(schema["required"], json!(["id"]), "{schema:#}");
    let tenant = &fields["tenant-id"];
    assert!(!tenant.pubsub);
    assert!(tenant.trace);
    let schema: Value = serde_json::from_str(tenant.json_schema.as_deref().unwrap()).unwrap();
    assert_eq!(schema["type"], "string");

    let proto = app.proto();
    let r = proto.resources.as_ref().unwrap();
    let user = &r.context_fields["user"];
    assert!(user.pubsub && !user.trace);
    assert!(user.def.as_ref().unwrap().defined_at.is_some());
}

#[test]
fn a_field_is_used_freely_and_only_its_declaration_is_tracked() {
    let users = service("users");
    let app = App::new(&[
        ("shared/auth.py", AUTH),
        ("users/encore.service.json", &users),
        (
            "users/main.py",
            r#"from shared import auth
from shared.auth import UserInfo

FIELDS = {"user": auth.user}


def whoami():
    return auth.user.get()


async def as_system(call):
    with auth.user.set(UserInfo(id="system")):
        with auth.tenant.unset():
            await call()


def read(field):
    return field.get()


def authenticate(req):
    # As a gateway Middleware passes a field to its request.
    req.set(auth.user, UserInfo(id="u1"))
    return read(auth.tenant), auth.user.name, FIELDS
"#,
        ),
    ]);
    assert!(app.diagnostics().is_empty(), "{:#?}", app.diagnostics());
    // No usage is recorded: a field grants nothing.
    assert!(app.ops().get("users").is_none_or(BTreeMap::is_empty));
    let proto = app.proto();
    let r = proto.resources.as_ref().unwrap();
    assert!(r.context_fields.contains_key("user"));
}

#[test]
fn a_named_field_is_used_by_its_name() {
    let billing = service("billing");
    let app = App::new(&[
        ("shared/auth.py", AUTH),
        ("billing/encore.service.json", &billing),
        (
            "billing/main.py",
            r#"from typing import TypedDict

from typing_extensions import NotRequired

from encore import reqctx


class Customer(TypedDict):
    """The user, as billing sees them."""

    id: str
    admin: NotRequired[bool]


user = reqctx.Field[Customer].named("user")


def charge():
    return user.get()
"#,
        ),
    ]);
    // Another type of the same shape is the same field.
    assert!(app.diagnostics().is_empty(), "{:#?}", app.diagnostics());
}

#[test]
fn a_named_field_of_another_shape_or_name_is_rejected() {
    let billing = service("billing");
    let app = App::new(&[
        ("shared/auth.py", AUTH),
        ("billing/encore.service.json", &billing),
        (
            "billing/main.py",
            r#"from dataclasses import dataclass

from encore import reqctx


@dataclass
class Customer:
    id: int


user = reqctx.Field[Customer].named("user")

plan = reqctx.Field[str].named("plan")
"#,
        ),
    ]);
    let diagnostics = app.diagnostics();
    assert_eq!(diagnostics.len(), 2, "{diagnostics:#?}");
    assert!(
        diagnostics
            .iter()
            .all(|d| d.code == ErrorCode::UnknownNamedResource)
    );
    assert!(
        diagnostics
            .iter()
            .any(|d| d.message.contains("\"user\"") && d.message.contains("differ")),
        "{diagnostics:#?}"
    );
    assert!(
        diagnostics
            .iter()
            .any(|d| d.message.contains("no context field named \"plan\"")),
        "{diagnostics:#?}"
    );
}

#[test]
fn a_field_declared_in_go_is_referenced_from_python() {
    let billing = service("billing");
    let app = App::new(&[
        (
            "auth/auth.go",
            r#"package auth

import "sdk.encore.dev/v2/reqctx"

type UserInfo struct {
	ID    string `json:"id"`
	Admin bool   `json:"admin,omitempty"`
}

var User = reqctx.NewField[UserInfo]("user", reqctx.FieldConfig{})
"#,
        ),
        ("billing/encore.service.json", &billing),
        (
            "billing/main.py",
            r#"from dataclasses import dataclass

from encore import reqctx


@dataclass
class Customer:
    id: str
    admin: bool = False


user = reqctx.Field[Customer].named("user")


def charge():
    return user.get()
"#,
        ),
    ]);
    assert!(app.diagnostics().is_empty(), "{:#?}", app.diagnostics());
}

#[test]
fn declarations_are_validated() {
    let app = App::new(&[(
        "shared/auth.py",
        r#"from dataclasses import dataclass

from encore import reqctx
from encore.secrets import Secret

flag = True


@dataclass
class Keyed:
    key: Secret[str]


a = reqctx.Field[str]("TenantID")
b = reqctx.Field[str]("user")
c = reqctx.Field[str]("user")
d = reqctx.Field[str]("plan", pubsub=flag)
e = reqctx.Field[Keyed]("keyed")
f = reqctx.Field("untyped")
g = reqctx.Field[str]("opts", messages=True)


def local():
    return reqctx.Field[str]("inner")
"#,
    )]);
    let diagnostics = app.diagnostics();
    let by_code = |code| {
        diagnostics
            .iter()
            .filter(|d| d.code == code)
            .map(|d| d.message.as_str())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        by_code(ErrorCode::InvalidResourceName).len(),
        1,
        "{diagnostics:#?}"
    );
    assert_eq!(
        by_code(ErrorCode::DuplicateResource),
        [
            "context field \"user\" is already defined; declare it once, and bind it elsewhere \
          with `reqctx.Field[T].named(\"user\")`"
        ],
        "{diagnostics:#?}"
    );
    let ctor = by_code(ErrorCode::InvalidConstructorArguments);
    assert!(
        ctor.iter()
            .any(|m| m.contains("`pubsub` must be a boolean literal (`True` or `False`)")),
        "{diagnostics:#?}"
    );
    assert!(
        ctor.iter()
            .any(|m| m.contains("must name its value's type")),
        "{diagnostics:#?}"
    );
    assert!(
        ctor.iter().any(|m| m.contains("no option `messages`")),
        "{diagnostics:#?}"
    );
    assert_eq!(
        by_code(ErrorCode::InvalidResourceBinding).len(),
        1,
        "{diagnostics:#?}"
    );
    assert!(
        by_code(ErrorCode::UnsupportedConfigType)
            .iter()
            .any(|m| m.contains("cannot read a secret")),
        "{diagnostics:#?}"
    );
    assert_eq!(diagnostics.len(), 7, "{diagnostics:#?}");
}
