//! Go Request Context fields (ADR 0009): `reqctx.NewField[T]` declarations
//! anywhere in the app, `reqctx.Named[T]` Binds, used freely and not tracked,
//! what is validated, and the metadata.
//!
//! Types resolve through the Go semantic layer, against the repo's Go SDK, as
//! a session resolves them against the installed one.

use std::collections::BTreeMap;
use std::path::Path;

use encore_parser::go_workspace::{GoMirror, golist_facts};
use encore_parser::ir::{Diagnostic, ErrorCode, Operation, Resource};
use encore_parser::queries::{self, FileRole, SourceFile, Workspace};
use encore_parser::usage::{app_usage, usage_records};
use encore_parser::{Database, app_metadata_to_proto, metapb};
use serde_json::{Value, json};

/// A Go app at `/app`: `files` as (path under /app, contents), plus a go.mod.
/// Paths ending in `encore.service.json` are service configs.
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
        let mut all = vec![("go.mod", "module example.com/app\n\ngo 1.22\n")];
        all.extend_from_slice(files);
        let inputs: Vec<SourceFile> = all
            .iter()
            .enumerate()
            .map(|(i, (path, text))| {
                let role = if path.ends_with("encore.service.json") {
                    FileRole::EncoreService
                } else if path.ends_with("go.mod") {
                    FileRole::GoMod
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
    format!(r#"{{ "name": "{name}", "lang": "go" }}"#)
}

/// A field declared in a package outside every service, as shared code
/// declares one.
const AUTH: &str = r#"package auth

import "sdk.encore.dev/v2/reqctx"

// UserInfo is who a request is made for.
type UserInfo struct {
	ID    string `json:"id"`
	Admin bool   `json:"admin,omitempty"`
}

// User is the signed-in user.
var User = reqctx.NewField[UserInfo]("user", reqctx.FieldConfig{PubSub: true})

var Tenant = reqctx.NewField[string]("tenant-id", reqctx.FieldConfig{Trace: true})
"#;

#[test]
fn a_field_declared_outside_any_service_has_its_config_and_schema() {
    let app = App::new(&[("auth/auth.go", AUTH)]);
    assert!(app.diagnostics().is_empty(), "{:#?}", app.diagnostics());

    let fields = app.fields();
    let user = &fields["user"];
    assert!(user.pubsub);
    assert!(!user.trace);
    let schema: Value = serde_json::from_str(user.json_schema.as_deref().unwrap()).unwrap();
    assert_eq!(
        schema,
        json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "description": "UserInfo is who a request is made for.",
            "type": "object",
            "properties": {
                "id": { "type": "string" },
                "admin": { "type": "boolean" },
            },
            "required": ["id"],
            "additionalProperties": false,
        })
    );
    let tenant = &fields["tenant-id"];
    assert!(!tenant.pubsub);
    assert!(tenant.trace);
    let schema: Value = serde_json::from_str(tenant.json_schema.as_deref().unwrap()).unwrap();
    assert_eq!(schema["type"], "string");

    let proto = app.proto();
    let r = proto.resources.as_ref().unwrap();
    let user = &r.context_fields["user"];
    assert!(user.pubsub && !user.trace);
    assert!(user.json_schema.contains("\"id\""), "{}", user.json_schema);
    let def = user.def.as_ref().unwrap();
    assert_eq!(def.doc.as_deref(), Some("User is the signed-in user."));
    assert!(def.defined_at.is_some());
}

#[test]
fn a_field_is_used_freely_and_only_its_declaration_is_tracked() {
    let users = service("users");
    let edge = r#"{ "name": "edge", "lang": "go", "gateway": {} }"#;
    let app = App::new(&[
        ("auth/auth.go", AUTH),
        (
            "auth/helpers.go",
            r#"package auth

import "context"

func UserID(ctx context.Context) string {
	u, _ := User.Get(ctx)
	return u.ID
}
"#,
        ),
        ("users/encore.service.json", &users),
        (
            "users/users.go",
            r#"package users

import (
	"context"

	"example.com/app/auth"
	"sdk.encore.dev/v2/reqctx"
)

var fields = []any{auth.User, auth.Tenant}

func get[T any](ctx context.Context, f *reqctx.Field[T]) T {
	v, _ := f.Get(ctx)
	return v
}

func Whoami(ctx context.Context) string {
	u, _ := auth.User.Get(ctx)
	return u.ID + auth.UserID(ctx) + get(ctx, auth.Tenant) + auth.User.Name()
}

func AsSystem(ctx context.Context) context.Context {
	return auth.Tenant.Without(auth.User.With(ctx, auth.UserInfo{ID: "system"}))
}
"#,
        ),
        ("edge/encore.service.json", edge),
        (
            "edge/edge.go",
            r#"package edge

import (
	"net/http"

	"example.com/app/auth"
	"sdk.encore.dev/v2/gateway"
)

func authenticate(req *http.Request) {
	gateway.Set(req, auth.User, auth.UserInfo{ID: "u1"})
	_, _ = gateway.Get(req, auth.Tenant)
}
"#,
        ),
    ]);
    assert!(app.diagnostics().is_empty(), "{:#?}", app.diagnostics());
    // No usage is recorded: a field grants nothing.
    assert!(
        app.ops().values().all(BTreeMap::is_empty),
        "{:#?}",
        app.ops()
    );
    let proto = app.proto();
    let r = proto.resources.as_ref().unwrap();
    assert!(r.context_fields.contains_key("user"));
}

#[test]
fn a_named_field_is_used_by_its_name() {
    let billing = service("billing");
    let app = App::new(&[
        ("auth/auth.go", AUTH),
        ("billing/encore.service.json", &billing),
        (
            "billing/billing.go",
            r#"package billing

import (
	"context"

	"sdk.encore.dev/v2/reqctx"
)

// Customer is the user, as billing sees them.
type Customer struct {
	// The user's id, as billing keys accounts by it.
	ID    string `json:"id"`
	Admin bool   `json:"admin,omitempty"`
}

var User = reqctx.Named[Customer]("user")

func Charge(ctx context.Context) string {
	c, _ := User.Get(ctx)
	return c.ID
}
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
        ("auth/auth.go", AUTH),
        ("billing/encore.service.json", &billing),
        (
            "billing/billing.go",
            r#"package billing

import "sdk.encore.dev/v2/reqctx"

type Customer struct {
	ID int `json:"id"`
}

var User = reqctx.Named[Customer]("user")

var Plan = reqctx.Named[string]("plan")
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
fn declarations_are_validated() {
    let app = App::new(&[(
        "auth/auth.go",
        r#"package auth

import (
	"sdk.encore.dev/v2/reqctx"
	"sdk.encore.dev/v2/secrets"
)

var flag = true

type Keyed struct {
	Key *secrets.Secret[string] `json:"key" config:"secret=Key"`
}

var A = reqctx.NewField[string]("TenantID", reqctx.FieldConfig{})
var B = reqctx.NewField[string]("user", reqctx.FieldConfig{})
var C = reqctx.NewField[string]("user", reqctx.FieldConfig{})
var D = reqctx.NewField[string]("plan", reqctx.FieldConfig{PubSub: flag})
var E = reqctx.NewField[Keyed]("keyed", reqctx.FieldConfig{})
var F = reqctx.NewField[chan int]("channel", reqctx.FieldConfig{})

func local() {
	_ = reqctx.NewField[string]("inner", reqctx.FieldConfig{})
}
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
          with `reqctx.Named[T](\"user\")`"
        ],
        "{diagnostics:#?}"
    );
    assert!(
        by_code(ErrorCode::InvalidConstructorArguments)
            .iter()
            .any(|m| m.contains("FieldConfig.PubSub")),
        "{diagnostics:#?}"
    );
    assert_eq!(
        by_code(ErrorCode::InvalidResourceBinding).len(),
        1,
        "{diagnostics:#?}"
    );
    let unsupported = by_code(ErrorCode::UnsupportedConfigType);
    assert!(
        unsupported
            .iter()
            .any(|m| m.contains("cannot read a secret")),
        "{diagnostics:#?}"
    );
    assert!(
        unsupported
            .iter()
            .any(|m| m.contains("can't be in a context field")),
        "{diagnostics:#?}"
    );
    assert_eq!(diagnostics.len(), 6, "{diagnostics:#?}");
}
