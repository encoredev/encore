use std::collections::BTreeMap;

use encore_gotypes::testing::{TestDatabase, TestWorkspace};

use crate::model::*;
use crate::{Analysis, ServiceKey, analyze};

fn run(files: &[(&str, &str)], service: &str, dir: &str) -> Analysis {
    let db = TestDatabase::new();
    let mut ws = TestWorkspace::new();
    for &(path, text) in files {
        ws = ws.file(path, text);
    }
    let (ws, _) = ws.build(&db);
    let key = ServiceKey::new(&db, service.to_string(), format!("/app/{dir}"));
    analyze(&db, ws, key).clone()
}

fn ok(files: &[(&str, &str)], service: &str, dir: &str) -> ServiceApi {
    let a = run(files, service, dir);
    assert!(
        a.diagnostics.is_empty(),
        "diagnostics: {:#?}",
        a.diagnostics
    );
    a.api
}

#[test]
fn describes_go127_and_go128_declarative_service_trees() {
    let go127 = r#"package users

import (
	"context"
	"net/http"

	"framework.encore.dev/v2/api"
)

type Service struct{}

type GetParams struct {
	ID     int64  `path:"id"`
	Locale string `header:"Accept-Language"`
	Fields []string
}

type User struct {
	ID       int64  `json:"id"`
	Name     string `json:"name"`
	Greeting string `header:"X-Greeting"`
}

// Get returns a user.
func (s *Service) Get(ctx context.Context, p *GetParams) (*User, error) { return nil, nil }

// Delete removes a user.
func (s *Service) Delete(ctx context.Context, p *GetParams) error { return nil }

// Webhook handles callbacks.
func (s *Service) Webhook(w http.ResponseWriter, r *http.Request) {}

var API = api.Service[*Service]{
	Use: []api.Middleware{logging},
	Intercept: []api.AnyInterceptor{audit},
	Routes: api.Routes[*Service]{
		"GET /users/{id}": {
			Expose: []string{"api"},
			Tags:   api.Tags{"access": "public", "tier": "edge"},
			Intercept: []api.AnyInterceptor{cache},
			Handle: api.Handler((*Service).Get, redact, enrich),
		},
		"POST /webhooks/{provider}": {
			Expose: []string{"api"},
			Handle: api.Raw((*Service).Webhook),
		},
	},
	Groups: api.Groups[*Service]{
		"/admin": {
			Intercept: []api.AnyInterceptor{authorize},
			Expose: []string{"admin"},
			Tags:   api.Tags{"access": "admin", "tier": "internal"},
			Routes: api.Routes[*Service]{
				"DELETE /users/{id}": {
					Tags:   api.Tags{"tier": "destructive"},
					Handle: api.NoResp((*Service).Delete, check),
				},
			},
		},
	},
}
"#;

    let go128 = r#"package users

import (
	"context"
	"net/http"

	"framework.encore.dev/v2/api"
)

type Service struct{}

type GetParams struct {
	ID     int64  `path:"id"`
	Locale string `header:"Accept-Language"`
	Fields []string
}

type User struct {
	ID       int64  `json:"id"`
	Name     string `json:"name"`
	Greeting string `header:"X-Greeting"`
}

// Get returns a user.
func (s *Service) Get(ctx context.Context, p *GetParams) (*User, error) { return nil, nil }

// Delete removes a user.
func (s *Service) Delete(ctx context.Context, p *GetParams) error { return nil }

// Webhook handles callbacks.
func (s *Service) Webhook(w http.ResponseWriter, r *http.Request) {}

var API = api.Service[*Service]{
	Use: {logging},
	Routes: {
		"GET /users/{id}": {
			Expose: {"api"},
			Tags:   {"access": "public", "tier": "edge"},
			Handle: api.Handler((*Service).Get),
		},
		"POST /webhooks/{provider}": {
			Expose: {"api"},
			Handle: api.Raw((*Service).Webhook),
		},
	},
	Groups: {
		"/admin": {
			Expose: {"admin"},
			Tags:   {"access": "admin", "tier": "internal"},
			Routes: {
				"DELETE /users/{id}": {
					Tags:   {"tier": "destructive"},
					Handle: api.NoResp((*Service).Delete),
				},
			},
		},
	},
}
"#;

    let a127 = ok(&[("users/users.go", go127)], "users", "users");
    let a128 = ok(&[("users/users.go", go128)], "users", "users");
    assert_eq!(
        a127, a128,
        "Go 1.27 and Go 1.28 syntax must produce identical APIs"
    );

    assert_eq!(a127.endpoints.len(), 3);
    assert_eq!(a127.program, Program::None);

    let get = &a127.endpoints[0];
    assert_eq!(get.name, "Get");
    assert_eq!(get.doc.as_deref(), Some("Get returns a user."));
    assert_eq!(get.path.template(), "/users/{id}");
    assert_eq!(get.methods, ["GET"]);
    assert_eq!(get.expose, Expose::Gateways(vec!["api".into()]));
    assert_eq!(
        get.tags,
        BTreeMap::from([
            ("access".into(), "public".into()),
            ("tier".into(), "edge".into()),
        ])
    );
    assert_eq!(get.handler.qualified(), "example.com/users.Service.Get");

    let hook = &a127.endpoints[1];
    assert_eq!(hook.name, "Webhook");
    assert!(hook.raw);
    assert_eq!(hook.path.template(), "/webhooks/{provider}");
    assert_eq!(hook.methods, ["POST"]);
    assert_eq!(hook.body_limit, Some(2 << 20));

    let del = &a127.endpoints[2];
    assert_eq!(del.name, "Delete");
    assert_eq!(del.doc.as_deref(), Some("Delete removes a user."));
    assert_eq!(del.path.template(), "/admin/users/{id}");
    assert_eq!(del.methods, ["DELETE"]);
    assert_eq!(del.expose, Expose::Gateways(vec!["admin".into()]));
    // Child tag overrides parent group tag while preserving inherited keys.
    assert_eq!(
        del.tags,
        BTreeMap::from([
            ("access".into(), "admin".into()),
            ("tier".into(), "destructive".into()),
        ])
    );
}

#[test]
fn supports_interface_receivers_in_a_separate_subpackage() {
    let api_pkg = r#"package usersapi

import (
	"context"

	"framework.encore.dev/v2/api"
)

type GetParams struct {
	ID int64 `path:"id"`
}

type User struct {
	ID int64 `json:"id"`
}

type Handler interface {
	// Get returns a user by id.
	Get(ctx context.Context, p *GetParams) (*User, error)
}

var API = api.Service[Handler]{
	Routes: {
		"GET /users/{id}": {
			Expose: {"api"},
			Tags:   {"access": "public"},
			Handle: api.Handler(Handler.Get),
		},
	},
}
"#;
    let main_pkg = r#"package main

func main() {}
"#;
    let api = ok(
        &[("users/api/api.go", api_pkg), ("users/main.go", main_pkg)],
        "users",
        "users",
    );
    assert_eq!(api.endpoints.len(), 1);
    let ep = &api.endpoints[0];
    assert_eq!(ep.name, "Get");
    assert_eq!(ep.doc.as_deref(), Some("Get returns a user by id."));
    assert_eq!(ep.path.template(), "/users/{id}");
    assert_eq!(ep.handler.qualified(), "example.com/users/api.Handler.Get");
}

#[test]
fn supports_stateless_functions_and_sub_groups() {
    let admin_pkg = r#"package admin

import (
	"context"

	"framework.encore.dev/v2/api"
)

type Admin struct{}

// Purge clears cache entries.
func (a *Admin) Purge(ctx context.Context) error { return nil }

var Routes = api.Group[*Admin]{
	Tags: {"role": "admin"},
	Routes: {
		"POST /purge": {Handle: api.Void((*Admin).Purge)},
	},
}
"#;
    let users_pkg = r#"package main

import (
	"context"

	"example.com/users/admin"
	"framework.encore.dev/v2/api"
)

type Service struct {
	admin *admin.Admin
}

func (s *Service) Admin() *admin.Admin { return s.admin }

// Ping checks liveness.
func (s *Service) Ping(ctx context.Context) error { return nil }

var API = api.Service[*Service]{
	Expose: {"api"},
	Routes: {
		"/ping": {
			Expose: {}, // explicit override to internal-only
			Handle: api.Void((*Service).Ping),
		},
	},
	Groups: {
		"/admin": api.Sub((*Service).Admin, admin.Routes),
	},
}

func main() {}
"#;
    let api = ok(
        &[
            ("users/admin/admin.go", admin_pkg),
            ("users/main.go", users_pkg),
        ],
        "users",
        "users",
    );
    assert_eq!(api.endpoints.len(), 2);
    let ping = &api.endpoints[0];
    assert_eq!(ping.name, "Ping");
    assert_eq!(ping.methods, ["GET", "POST"]);
    assert_eq!(ping.expose, Expose::None);
    assert_eq!(ping.handler.qualified(), "main.Service.Ping");

    let purge = &api.endpoints[1];
    assert_eq!(purge.name, "Purge");
    assert_eq!(purge.path.template(), "/admin/purge");
    assert_eq!(purge.expose, Expose::Gateways(vec!["api".into()]));
    assert_eq!(
        purge.tags,
        BTreeMap::from([("role".into(), "admin".into())])
    );

    // Stateless service with plain package functions.
    let stateless = r#"package main

import (
	"context"

	"framework.encore.dev/v2/api"
)

type HealthResp struct {
	OK bool `json:"ok"`
}

// Health reports liveness.
func Health(ctx context.Context) (*HealthResp, error) { return nil, nil }

var API = api.Stateless{
	Routes: {
		"GET /health": {Expose: {"api"}, Handle: api.FuncNoReq(Health, cache)},
	},
}
"#;
    let sapi = ok(&[("health/main.go", stateless)], "health", "health");
    assert_eq!(sapi.endpoints.len(), 1);
    assert_eq!(sapi.endpoints[0].name, "Health");
    assert_eq!(sapi.endpoints[0].handler.qualified(), "main.Health");
}

#[test]
fn rejects_missing_handlers_and_interceptors_on_raw_and_stream_adapters() {
    for call in [
        "api.Func()",
        "api.FuncRaw(H, extra)",
        "api.FuncStreamOut(H, extra)",
    ] {
        let src = format!(
            r#"package users
import "framework.encore.dev/v2/api"
var API = api.Stateless{{Routes: {{"/test": {{Handle: {call}}}}}}}
"#
        );
        let a = run(&[("users/users.go", &src)], "users", "users");
        assert!(
            a.diagnostics
                .iter()
                .any(|d| d.message.contains("expects a handler")),
            "{call}: {:#?}",
            a.diagnostics
        );
    }
}

#[test]
fn reports_legacy_directives_and_missing_or_duplicate_service_vars() {
    let legacy = r#"package users

import "context"

type Service struct{}

//encore:api expose=api
func (s *Service) Get(ctx context.Context) error { return nil }
"#;
    let a = run(&[("users/users.go", legacy)], "users", "users");
    assert!(
        a.diagnostics.iter().any(|d| d
            .message
            .contains("`//encore:api` directives have been replaced")),
        "{:#?}",
        a.diagnostics
    );

    let none = "package users\ntype Service struct{}\n";
    let a = run(&[("users/users.go", none)], "users", "users");
    assert!(
        a.diagnostics
            .iter()
            .any(|d| d.message.contains("declares no `api.Service`")),
        "{:#?}",
        a.diagnostics
    );

    let two = r#"package users

import (
	"context"
	"framework.encore.dev/v2/api"
)

type Service struct{}
func (s *Service) A(ctx context.Context) error { return nil }
func (s *Service) B(ctx context.Context) error { return nil }

var API1 = api.Service[*Service]{Routes: {"GET /a": {Handle: api.Void((*Service).A)}}}
var API2 = api.Service[*Service]{Routes: {"GET /b": {Handle: api.Void((*Service).B)}}}
"#;
    let a = run(&[("users/users.go", two)], "users", "users");
    assert!(
        a.diagnostics
            .iter()
            .any(|d| d.message.contains("declares more than one `api.Service`")),
        "{:#?}",
        a.diagnostics
    );
}

#[test]
fn empty_methods_slice_uses_endpoint_defaults() {
    let src = r#"package users

import (
	"context"
	"net/http"

	"framework.encore.dev/v2/api"
)

type Service struct{}
type Req struct { Name string }
type Msg struct { Text string }

func (s *Service) WithReq(ctx context.Context, p *Req) error { return nil }
func (s *Service) NoReq(ctx context.Context) error { return nil }
func (s *Service) Hook(w http.ResponseWriter, r *http.Request) {}
func (s *Service) Feed(ctx context.Context, st *api.StreamOut[Msg]) error { return nil }

var API = api.Service[*Service]{
	Routes: {
		"/with-req": {Methods: []string{}, Handle: api.NoResp((*Service).WithReq)},
		"/no-req":   {Methods: []string{}, Handle: api.Void((*Service).NoReq)},
		"/hook":     {Methods: []string{}, Handle: api.Raw((*Service).Hook)},
		"/feed":     {Methods: []string{}, Handle: api.HandleStreamOut((*Service).Feed)},
	},
}
"#;
    let parsed = ok(&[("users/users.go", src)], "users", "users");
    assert_eq!(parsed.endpoints.len(), 4);

    let by_name = |name: &str| {
        parsed
            .endpoints
            .iter()
            .find(|e| e.name == name)
            .unwrap_or_else(|| panic!("missing endpoint {name}"))
    };
    assert_eq!(by_name("WithReq").methods, ["POST"]);
    assert_eq!(by_name("NoReq").methods, ["GET", "POST"]);
    assert_eq!(
        by_name("Hook").methods,
        [
            "DELETE", "GET", "HEAD", "OPTIONS", "PATCH", "POST", "PUT", "TRACE"
        ]
    );
    assert_eq!(by_name("Feed").methods, ["GET"]);
}
