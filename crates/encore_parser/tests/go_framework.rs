//! The Go API Framework (ADR 0023): a service's declarative `api.Service[S]`
//! tree, as the parser describes it — its endpoint inventory, the `EncoreApi`
//! in the metadata, the routes the runtime binds its handlers by, effective
//! tags, policy facts, and what it reports wrong.

use std::collections::BTreeMap;
use std::path::Path;

use encore_parser::go_workspace::{GoMirror, golist_facts};
use encore_parser::ir::{Diagnostic, ErrorCode};
use encore_parser::queries::{self, FileRole, SourceFile, Workspace};
use encore_parser::{AppProto, Database, apipb, app_metadata_to_proto, schemapb};
use salsa::Setter;

const SERVICE: &str = r#"{ "name": "users", "lang": "go", "type": "encore-api" }"#;

/// A Go app at `/app` (module `example.com/app`) with the service `users`,
/// whose `users.go` is `src`, plus `extra` files.
struct App {
    db: Database,
    ws: Workspace,
    mirror: GoMirror,
    files: BTreeMap<String, SourceFile>,
    texts: BTreeMap<u32, String>,
}

impl App {
    fn new(src: &str, extra: &[(&str, &str)]) -> App {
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
            ("go.mod", "module example.com/app\n\ngo 1.27\n"),
            ("users/encore.service.json", SERVICE),
            ("users/users.go", src),
            ("gateway/encore.gateway.json", r#"{ "name": "api" }"#),
        ];
        all.extend_from_slice(extra);
        let mut texts = BTreeMap::new();
        let mut files = BTreeMap::new();
        let inputs: Vec<SourceFile> = all
            .iter()
            .enumerate()
            .map(|(i, (path, text))| {
                let role = if path.ends_with("encore.service.json") {
                    FileRole::EncoreService
                } else if path.ends_with("encore.gateway.json") {
                    FileRole::EncoreGateway
                } else if path.ends_with("go.mod") {
                    FileRole::GoMod
                } else {
                    FileRole::Go
                };
                texts.insert(i as u32, text.to_string());
                let path = format!("/app/{path}");
                let sf = SourceFile::new(&db, path.clone(), text.to_string(), role, i as u32);
                files.insert(path, sf);
                sf
            })
            .collect();
        let mirror = GoMirror::new(&mut db, &inputs, golist_facts::runtime_modules());
        let ws = Workspace::new(&db, inputs, Some(mirror.ws));
        App {
            db,
            ws,
            mirror,
            files,
            texts,
        }
    }

    fn edit(&mut self, path: &str, text: &str) {
        let path = format!("/app/{path}");
        self.mirror.set_text(&mut self.db, &path, text);
        self.files[&path]
            .set_text(&mut self.db)
            .to(text.to_string());
    }

    fn diagnostics(&self) -> Vec<Diagnostic> {
        queries::diagnostics(&self.db, self.ws)
    }

    /// The diagnostics, as `line: message`.
    fn errors(&self) -> Vec<String> {
        self.diagnostics()
            .iter()
            .map(|d| match d.range {
                Some(r) => {
                    let text = &self.texts[&r.file_id];
                    let line = text[..r.lo as usize].matches('\n').count() + 1;
                    format!("{line}: {}", d.message)
                }
                None => d.message.clone(),
            })
            .collect()
    }

    fn proto(&self) -> AppProto {
        let meta = queries::app_metadata(&self.db, self.ws);
        let records = encore_parser::usage::usage_records(&self.db, self.ws);
        let definitions = encore_parser::definitions::definitions(&self.db, self.ws);
        app_metadata_to_proto(&meta, records, &[], &[], definitions)
    }
}

const USERS: &str = r#"package users

import (
	"context"

	"framework.encore.dev/v2/api"
)

type Service struct{}

var API = api.Service[*Service]{
	Routes: api.Routes[*Service]{
		"GET /users/{id}": {
			Expose: []string{"api"},
			Tags:   api.Tags{"team": "identity"},
			Handle: api.Handler((*Service).Get),
		},
		"/users.Create": {
			Handle: api.Handler((*Service).Create),
		},
	},
}

type GetParams struct {
	ID     int64  `path:"id"`
	Locale string `header:"Accept-Language" encore:"sensitive"`
}

// User is a user.
type User struct {
	ID   int64  `json:"id"`
	Name string `json:"name" encore:"sensitive"`
}

// Get returns a user.
func (s *Service) Get(ctx context.Context, p *GetParams) (*User, error) {
	return &User{ID: p.ID}, nil
}

type CreateParams struct {
	Name string `json:"name"`
}

func (s *Service) Create(ctx context.Context, p *CreateParams) (*User, error) {
	return nil, nil
}
"#;

fn encore_api(proto: &AppProto) -> &apipb::EncoreApi {
    let svc = &proto.data.resources.as_ref().unwrap().services["users"];
    match svc.api_specs[0].spec.as_ref() {
        Some(apipb::api_spec::Spec::Encore(api)) => api,
        other => panic!("not an EncoreApi: {other:#?}"),
    }
}

#[test]
fn endpoints_reach_the_metadata_typed() {
    let app = App::new(USERS, &[]);
    assert!(app.errors().is_empty(), "{:#?}", app.errors());
    let proto = app.proto();
    let api = encore_api(&proto);
    let names: Vec<&str> = api.endpoints.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["Get", "Create"]);

    let get = &api.endpoints[0];
    let def = get.def.as_ref().unwrap();
    assert_eq!(def.handler, "example.com/app/users.Service.Get");
    assert_eq!(def.doc.as_deref(), Some("Get returns a user."));
    assert_eq!(
        def.kv_tags.get("team").map(String::as_str),
        Some("identity")
    );
    assert!(def.defined_at.is_some(), "defined_at is set");
    let Some(apipb::endpoint::Encoding::TypedHttp(http)) = &get.encoding else {
        panic!("typed: {:#?}", get.encoding)
    };
    let segments = &http.path.as_ref().unwrap().segments;
    assert_eq!(segments[1].value, "id");
    assert!(segments[1].value_schema.is_some(), "the parameter's type");
    assert_eq!(http.request[0].methods, ["GET"]);
    let header = http.request[0].header.as_ref().unwrap();
    assert_eq!(header.fields[0].name, "Accept-Language");
    assert!(header.fields[0].schema.as_ref().unwrap().sensitive);
    assert_eq!(header.fields[0].src_name.as_deref(), Some("Locale"));

    // The response body refers to `User`'s TypeDef, by an id unique in the
    // repo.
    let body = http.response.as_ref().unwrap().response.as_ref().unwrap();
    let Some(apipb::http_body::Body::Json(schema)) = &body.body else {
        panic!()
    };
    let Some(schemapb::schema::Schema::Ref(r)) = &schema.schema else {
        panic!("a ref: {schema:#?}")
    };
    let type_defs = &proto.repo.type_set.as_ref().unwrap().type_defs;
    let user = type_defs.iter().find(|t| t.id == r.type_id).unwrap();
    assert_eq!(user.name, "User");
    let Some(schemapb::schema::Schema::Struct(fields)) = &user.schema.as_ref().unwrap().schema
    else {
        panic!("expected a struct");
    };
    let sensitive = |name: &str| {
        fields
            .fields
            .iter()
            .find(|field| field.name == name)
            .unwrap()
            .schema
            .as_ref()
            .unwrap()
            .sensitive
    };
    assert!(sensitive("name"));
    assert!(!sensitive("id"));
    assert_eq!(user.doc, "User is a user.");
}

#[test]
fn routes_carry_the_handler_tags_and_exposure_for_runtime() {
    let mut app = App::new(USERS, &[]);
    app.edit(
        "users/encore.service.json",
        r#"{ "name": "users", "lang": "go", "type": "encore-api",
             "tags": { "env": "prod", "team": "platform" } }"#,
    );
    assert!(app.errors().is_empty(), "{:#?}", app.errors());

    let proto = app.proto();
    let routes = encore_parser::routes::from_meta(&proto.data, proto.repo.type_set.as_ref());
    let users = &routes.services["users"];
    let get = users.iter().find(|r| r.path == "/users/{id}").unwrap();
    assert_eq!(get.methods, ["GET"]);
    let endpoint = get.endpoint.as_ref().unwrap();
    assert_eq!(endpoint.name, "Get");
    assert_eq!(endpoint.handler, "example.com/app/users.Service.Get");
    // The body limit the runtime enforces, the default's.
    assert_eq!(endpoint.body_limit, Some(2 << 20));
    // Endpoint tags override service tags; inherited service tags remain.
    assert_eq!(
        endpoint.tags,
        BTreeMap::from([
            ("env".to_string(), "prod".to_string()),
            ("team".to_string(), "identity".to_string()),
        ])
    );
    assert_eq!(endpoint.exposed_on, ["api"]);
    assert!(!endpoint.raw);
    assert!(!endpoint.stream);

    let create_meta = users.iter().find(|r| r.path == "/users.Create").unwrap();
    assert_eq!(
        create_meta.endpoint.as_ref().unwrap().tags,
        BTreeMap::from([
            ("env".to_string(), "prod".to_string()),
            ("team".to_string(), "platform".to_string()),
        ])
    );

    // From the parse too, as `declared_routes` carries endpoint-own tags.
    let meta = queries::app_metadata(&app.db, app.ws);
    let api = meta
        .service_apis
        .iter()
        .find(|a| a.service == "users")
        .unwrap();
    let declared = encore_parser::routes::declared_routes(api);
    let get_decl = declared.iter().find(|r| r.path == "/users/{id}").unwrap();
    assert_eq!(
        get_decl.endpoint.as_ref().unwrap().tags,
        BTreeMap::from([("team".to_string(), "identity".to_string())])
    );
    let create = declared.iter().find(|r| r.path == "/users.Create").unwrap();
    assert_eq!(create.methods, ["POST"]);
    let create_ep = create.endpoint.as_ref().unwrap();
    assert_eq!(create_ep.handler, "example.com/app/users.Service.Create");
    assert_eq!(create_ep.body_limit, Some(2 << 20));
    assert!(create_ep.tags.is_empty());
    assert!(create_ep.exposed_on.is_empty());

    // Policy model receives both endpoint-own tags and effective tags.
    let model = encore_parser::policy::build(&app.db, app.ws);
    let policy_get = model
        .app
        .endpoints
        .iter()
        .find(|e| e.service.as_ref().is_some_and(|s| s.name == "users") && e.name == "Get")
        .unwrap();
    assert_eq!(
        policy_get.tags,
        BTreeMap::from([("team".to_string(), "identity".to_string())])
    );
    assert_eq!(
        policy_get.effective_tags,
        BTreeMap::from([
            ("env".to_string(), "prod".to_string()),
            ("team".to_string(), "identity".to_string()),
        ])
    );
}

/// A typed endpoint with a Sensitive Value in each place a field travels, a
/// Sensitive Endpoint, and a raw one.
const PAYMENTS: &str = r#"package users

import (
	"context"
	"net/http"

	"framework.encore.dev/v2/api"
)

type Service struct{}

var API = api.Service[*Service]{
	Routes: api.Routes[*Service]{
		"POST /accounts/{account}/pay": {Handle: api.Handler((*Service).Pay)},
		"/cards": {
			Methods: []string{"GET", "POST"},
			Handle:  api.Handler((*Service).Find),
		},
		"/users.Login": {
			Sensitive: true,
			Handle:    api.NoResp((*Service).Login),
		},
		"/hook": {Handle: api.Raw((*Service).Hook)},
	},
}

type Card struct {
	Number string `json:"number" encore:"sensitive"`
	Brand  string `json:"brand"`
}

type Page[T any] struct {
	Items []T    `json:"items"`
	Next  string `json:"next"`
}

type PayParams struct {
	Account string            `path:"account" encore:"sensitive"`
	Key     string            `header:"X-Api-Key" encore:"sensitive"`
	OTP     string            `query:"otp" encore:"sensitive"`
	Session string            `cookie:"session" encore:"sensitive"`
	Cards   Page[Card]        `json:"cards"`
	Notes   map[string]string `json:"notes" encore:"sensitive"`
	Amount  int64             `json:"amount"`
}

type Receipt struct {
	ID    string `json:"id"`
	Token string `header:"X-Receipt-Token" encore:"sensitive"`
	Card  *Card  `json:"card"`
}

func (s *Service) Pay(ctx context.Context, p *PayParams) (*Receipt, error) {
	return nil, nil
}

type FindParams struct {
	Brand string `json:"brand"`
	PIN   string `json:"pin" encore:"sensitive"`
}

// A field with no tag is in the body of a POST and the query string of a GET.
func (s *Service) Find(ctx context.Context, p *FindParams) (*Page[string], error) {
	return nil, nil
}

func (s *Service) Login(ctx context.Context, p *FindParams) error {
	return nil
}

func (s *Service) Hook(w http.ResponseWriter, req *http.Request) {}
"#;

#[test]
fn routes_redact_the_fields_marked_sensitive() {
    use encore_lib::runtimepb::endpoint::Recording;
    use encore_lib::runtimepb::redaction_rules::Rules;
    use encore_lib::runtimepb::{JsonRules, Redaction, RedactionRules, Sensitive};
    use encore_runtimecfg::scrub::{Path, fields};

    let app = App::new(PAYMENTS, &[]);
    assert!(app.errors().is_empty(), "{:#?}", app.errors());
    let proto = app.proto();
    let routes = encore_parser::routes::from_meta(&proto.data, proto.repo.type_set.as_ref());
    assert!(routes.unread.is_empty(), "{:?}", routes.unread);
    let recording = |path: &str| {
        let route = routes.services["users"].iter().find(|r| r.path == path);
        route.unwrap().endpoint.as_ref().unwrap().recording.clone()
    };
    let json = |paths: Vec<Path>| {
        vec![RedactionRules {
            rules: Some(Rules::Json(JsonRules { paths })),
        }]
    };

    // Each field where it travels: a body's by its path, a generic type's
    // through its argument, and a parameter's whole.
    assert_eq!(
        recording("/accounts/{account}/pay"),
        Some(Recording::Redaction(Redaction {
            request: json(vec![
                fields(&["cards", "items", "number"]),
                fields(&["notes"])
            ]),
            response: json(vec![fields(&["card", "number"])]),
            request_headers: vec!["x-api-key".into()],
            response_headers: vec!["x-receipt-token".into()],
            query: vec!["otp".into()],
            path_params: vec!["account".into()],
            cookies: vec!["session".into()],
        }))
    );
    // Both places an untagged field is read from; the response marks
    // nothing, so it is recorded as sent.
    assert_eq!(
        recording("/cards"),
        Some(Recording::Redaction(Redaction {
            request: json(vec![fields(&["pin"])]),
            query: vec!["pin".into()],
            ..Default::default()
        }))
    );
    assert_eq!(
        recording("/users.Login"),
        Some(Recording::Sensitive(Sensitive {}))
    );
    // No schema describes what a raw endpoint reads, and raw is flagged.
    assert_eq!(recording("/hook"), None);
    let hook = routes.services["users"]
        .iter()
        .find(|r| r.path == "/hook")
        .unwrap();
    assert!(hook.endpoint.as_ref().unwrap().raw);
    // A raw endpoint's body is limited too, which its service enforces.
    assert_eq!(hook.endpoint.as_ref().unwrap().body_limit, Some(2 << 20));

    // The parse's inventory says which endpoints have Sensitive Values,
    // which is what an app's policies read.
    let api = queries::app_metadata(&app.db, app.ws)
        .service_apis
        .into_iter()
        .find(|a| a.service == "users")
        .unwrap();
    let marked: Vec<(&str, bool)> = api
        .specs
        .iter()
        .flat_map(|s| &s.endpoints)
        .map(|e| (e.name.as_str(), e.redaction.is_some()))
        .collect();
    assert_eq!(
        marked,
        [
            ("Pay", true),
            ("Find", true),
            ("Login", false),
            ("Hook", false)
        ]
    );
    // And yields a typed endpoint's routes as the metadata does.
    let declared = encore_parser::routes::declared_routes(&api);
    for path in ["/accounts/{account}/pay", "/cards", "/users.Login"] {
        let route = declared.iter().find(|r| r.path == path).unwrap();
        assert_eq!(
            route.endpoint.as_ref().unwrap().recording,
            recording(path),
            "{path}"
        );
    }
}

#[test]
fn an_endpoint_exposed_on_a_named_gateway_is_routed_there() {
    let app = App::new(USERS, &[]);
    assert!(app.errors().is_empty(), "{:#?}", app.errors());
    let meta = queries::app_metadata(&app.db, app.ws);
    let routes: Vec<(&str, &str, &str)> = meta
        .routes_of("api")
        .map(|r| (r.src.as_str(), r.dst.as_str(), r.service.as_str()))
        .collect();
    assert_eq!(routes, [("/users/{id}", "/users/{id}", "users")]);
    let proto = app.proto();
    let gateways = &proto.data.resources.as_ref().unwrap().gateways;
    let api = &gateways["api"];
    let paths: Vec<&str> = api.routes.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(paths, ["/users/{id}"], "only Get is exposed");
    assert_eq!(api.routes[0].methods, ["GET", "HEAD"], "only Get's methods");
    assert!(api.routes[0].service_path.is_empty(), "no rewrite");

    // Its endpoint is exposed there, at its own path.
    let api = meta
        .service_apis
        .iter()
        .find(|a| a.service == "users")
        .unwrap();
    let get = api
        .specs
        .iter()
        .flat_map(|s| &s.endpoints)
        .find(|e| e.name == "Get")
        .unwrap();
    assert_eq!(get.exposed_on, ["api"]);
    assert_eq!(get.exposed[0].path.as_deref(), Some("/users/{id}"));
}

/// `users.go` with an extra route entry inserted into `Routes` and extra method
/// declarations appended.
fn users_with(route_entry: &str, method: &str) -> String {
    let with_route = USERS.replace(
        "\t\t\"/users.Create\": {",
        &format!("\t\t{route_entry}\n\t\t\"/users.Create\": {{"),
    );
    format!("{with_route}\n{method}")
}

/// The methods of each of the routes `gateway` has in the metadata, by path.
fn gateway_methods(app: &App, gateway: &str) -> Vec<(String, Vec<String>)> {
    let proto = app.proto();
    proto.data.resources.as_ref().unwrap().gateways[gateway]
        .routes
        .iter()
        .map(|r| (r.path.clone(), r.methods.clone()))
        .collect()
}

#[test]
fn a_private_method_at_an_exposed_path_stays_private() {
    let app = App::new(
        &users_with(
            r#""DELETE /users/{id}": {Handle: api.NoResp((*Service).Delete)},"#,
            "func (s *Service) Delete(ctx context.Context, p *GetParams) error { return nil }\n",
        ),
        &[],
    );
    assert!(app.errors().is_empty(), "{:#?}", app.errors());
    assert_eq!(
        gateway_methods(&app, "api"),
        [(
            "/users/{id}".to_string(),
            vec!["GET".to_string(), "HEAD".to_string()]
        )]
    );
    let meta = queries::app_metadata(&app.db, app.ws);
    let delete = meta
        .service_apis
        .iter()
        .flat_map(|a| &a.specs)
        .flat_map(|s| &s.endpoints)
        .find(|e| e.name == "Delete")
        .unwrap();
    assert!(delete.exposed_on.is_empty(), "{:?}", delete.exposed_on);
}

#[test]
fn endpoints_exposed_at_one_path_share_its_route() {
    let app = App::new(
        &users_with(
            r#""PUT /users/{id}": {Expose: []string{"api"}, Handle: api.NoResp((*Service).Put)},"#,
            "func (s *Service) Put(ctx context.Context, p *GetParams) error { return nil }\n",
        ),
        &[],
    );
    assert!(app.errors().is_empty(), "{:#?}", app.errors());
    assert_eq!(
        gateway_methods(&app, "api"),
        [(
            "/users/{id}".to_string(),
            vec!["GET".to_string(), "HEAD".to_string(), "PUT".to_string()]
        )]
    );
}

const ADMIN_ROUTE_PRIVATE: &str = r#""GET /users/admin": {Handle: api.NoReq((*Service).Admin)},"#;
const ADMIN_ROUTE_EXPOSED: &str =
    r#""GET /users/admin": {Expose: []string{"api"}, Handle: api.NoReq((*Service).Admin)},"#;
const ADMIN_METHOD: &str =
    "func (s *Service) Admin(ctx context.Context) (*User, error) { return nil, nil }\n";

#[test]
fn a_private_endpoint_an_exposed_path_takes_is_diagnosed() {
    // The gateway sends `/users/admin`, and `/users/%61dmin`, to the service
    // as `Get`'s, and the service serves it as `Admin`.
    let app = App::new(&users_with(ADMIN_ROUTE_PRIVATE, ADMIN_METHOD), &[]);
    let diags = app.diagnostics();
    assert_eq!(diags.len(), 1, "{:#?}", app.errors());
    assert_eq!(diags[0].code, ErrorCode::InvalidExposeRule);
    assert!(
        diags[0].message.contains(
            "endpoint \"Admin\" of service \"users\" is private, but gateway \"api\" would send it \
             requests: endpoint \"Get\" exposes GET /users/{id} there, which takes /users/admin too"
        ),
        "{}",
        diags[0].message
    );

    // Exposed there too, it is fine.
    let mut app = app;
    app.edit(
        "users/users.go",
        &users_with(ADMIN_ROUTE_EXPOSED, ADMIN_METHOD),
    );
    assert!(app.errors().is_empty(), "{:#?}", app.errors());
}

#[test]
fn a_more_general_private_endpoint_is_not_taken() {
    // `/users/me` is exposed and `/users/{id}` private: the service routes
    // a request for `/users/me` to the literal, never to `Get`.
    let app = App::new(
        &USERS
            .replace("\t\t\tExpose: []string{\"api\"},\n", "")
            .replace(
                "\"/users.Create\": {",
                "\"GET /users/me\": {\n\t\t\tExpose: []string{\"api\"},",
            ),
        &[],
    );
    assert!(app.errors().is_empty(), "{:#?}", app.errors());
    assert_eq!(
        gateway_methods(&app, "api"),
        [(
            "/users/me".to_string(),
            vec!["GET".to_string(), "HEAD".to_string()]
        )]
    );
}

#[test]
fn a_config_rule_routing_the_path_whole_exposes_it_all() {
    let mut app = App::new(&users_with(ADMIN_ROUTE_PRIVATE, ADMIN_METHOD), &[]);
    app.edit(
        "gateway/encore.gateway.json",
        r#"{ "name": "api", "expose": [{ "service": "users", "path": "/users/{id}" }] }"#,
    );
    assert!(app.errors().is_empty(), "{:#?}", app.errors());
    assert_eq!(
        gateway_methods(&app, "api"),
        [("/users/{id}".to_string(), Vec::new())]
    );
}

#[test]
fn a_config_rule_naming_the_parameter_otherwise_is_the_same_route() {
    let mut app = App::new(USERS, &[]);
    app.edit(
        "gateway/encore.gateway.json",
        r#"{ "name": "api", "expose": [{ "service": "users", "path": "/users/{userId}" }] }"#,
    );
    assert!(app.errors().is_empty(), "{:#?}", app.errors());
    assert_eq!(
        gateway_methods(&app, "api"),
        [("/users/{id}".to_string(), Vec::new())]
    );
}

#[test]
fn problems_are_reported_at_the_route() {
    let app = App::new(
        r#"package users

import (
	"context"

	"framework.encore.dev/v2/api"
)

type Service struct{}

var API = api.Service[*Service]{
	Routes: api.Routes[*Service]{
		"/x/{id}": {Handle: api.Void((*Service).Broken)},
	},
}

func (s *Service) Broken(ctx context.Context) error { return nil }
"#,
        &[],
    );
    let diags = app.diagnostics();
    assert_eq!(diags.len(), 1, "{:#?}", app.errors());
    assert_eq!(diags[0].code, ErrorCode::InvalidEndpoint);
    assert!(
        app.errors()[0].starts_with("13: the path parameter {id}"),
        "{:#?}",
        app.errors()
    );
    // The broken endpoint is left out.
    assert!(encore_api(&app.proto()).endpoints.is_empty());
}

#[test]
fn invalid_endpoint_tags_are_diagnosed() {
    let app = App::new(
        &USERS.replace(
            r#"Tags:   api.Tags{"team": "identity"},"#,
            r#"Tags:   api.Tags{"BadKey": "identity"},"#,
        ),
        &[],
    );
    let diags = app.diagnostics();
    assert!(
        diags.iter().any(|d| d.code == ErrorCode::InvalidTags),
        "{:#?}",
        diags
    );
}

#[test]
fn separate_api_package_with_interface_receiver_and_go128_literals() {
    let app = App::new(
        r#"package users

import "context"

type Service struct{}

func (s *Service) Get(ctx context.Context) error { return nil }
"#,
        &[(
            "users/api/api.go",
            r#"package usersapi

import (
	"context"

	"framework.encore.dev/v2/api"
)

type Handler interface {
	// Get pings the service.
	Get(ctx context.Context) error
}

var API = api.Service[Handler]{
	Expose: {"api"},
	Tags:   {"domain": "accounts"},
	Routes: {
		"GET /ping": {Handle: api.Void(Handler.Get)},
	},
}
"#,
        )],
    );
    assert!(app.errors().is_empty(), "{:#?}", app.errors());
    let proto = app.proto();
    let api = encore_api(&proto);
    assert_eq!(api.endpoints.len(), 1);
    let ep = &api.endpoints[0];
    assert_eq!(ep.name, "Get");
    let def = ep.def.as_ref().unwrap();
    assert_eq!(def.handler, "example.com/app/users/api.Handler.Get");
    assert_eq!(def.doc.as_deref(), Some("Get pings the service."));
    assert_eq!(
        def.kv_tags.get("domain").map(String::as_str),
        Some("accounts")
    );
}

#[test]
fn only_a_go_service_may_declare_the_framework() {
    let mut app = App::new(USERS, &[]);
    app.edit(
        "users/encore.service.json",
        r#"{ "name": "users", "lang": "python", "type": "encore-api" }"#,
    );
    let errors = app.errors();
    assert!(
        errors
            .iter()
            .any(|e| e.contains("available for Go and TypeScript")),
        "{errors:#?}"
    );
}

#[test]
fn the_framework_documents_the_api_beside_the_listed_entries() {
    let mut app = App::new(USERS, &[]);
    app.edit(
        "users/encore.service.json",
        r#"{ "name": "users", "lang": "go", "type": "encore-api",
             "api": {"specs": [{"type": "http", "prefix": "/legacy"}]} }"#,
    );
    assert!(app.errors().is_empty(), "{:#?}", app.errors());
    let proto = app.proto();
    let specs = &proto.data.resources.as_ref().unwrap().services["users"].api_specs;
    // The listed entry keeps its position; the framework's comes after it.
    assert!(
        matches!(specs[0].spec, Some(apipb::api_spec::Spec::Http(_))),
        "{specs:#?}"
    );
    match &specs[1].spec {
        Some(apipb::api_spec::Spec::Encore(api)) => {
            let names: Vec<&str> = api.endpoints.iter().map(|e| e.name.as_str()).collect();
            assert_eq!(names, ["Get", "Create"]);
        }
        other => panic!("not an EncoreApi: {other:#?}"),
    }
}

#[test]
fn the_framework_is_a_type_not_an_api_entry() {
    let mut app = App::new(USERS, &[]);
    app.edit(
        "users/encore.service.json",
        r#"{ "name": "users", "lang": "go", "api": {"specs": [{"type": "encore"}]} }"#,
    );
    let errors = app.errors();
    assert!(
        errors
            .iter()
            .any(|e| e.contains(r#"set "type": "encore-api""#)),
        "{errors:#?}"
    );

    app.edit(
        "users/encore.service.json",
        r#"{ "name": "users", "lang": "go", "type": "encore" }"#,
    );
    let errors = app.errors();
    assert!(
        errors
            .iter()
            .any(|e| e.contains(r#"unknown "type" "encore""#)),
        "{errors:#?}"
    );
}

#[test]
fn a_body_edit_leaves_the_api_alone() {
    let mut app = App::new(USERS, &[]);
    let _ = queries::app_metadata(&app.db, app.ws);
    app.db.take_events();

    // Change Get's body only.
    app.edit(
        "users/users.go",
        &USERS.replace(
            "return &User{ID: p.ID}, nil",
            "return &User{ID: p.ID + 1}, nil",
        ),
    );
    let _ = queries::app_metadata(&app.db, app.ws);
    let events = app.db.take_events();
    let ran = encore_parser::testing::executed_queries(&app.db, &events);
    // The analysis re-ran, and backdated before service_api.
    assert!(
        ran.iter().any(|q| q == "analyze" || q == "framework_api"),
        "{ran:#?}"
    );
    assert!(
        !ran.iter().any(|q| q == "service_api"),
        "service_api re-ran: {ran:#?}"
    );
}

#[test]
fn json_v2_details_reach_the_metadata() {
    let app = App::new(
        r#"package users

import (
	"context"

	"framework.encore.dev/v2/api"
)

type Service struct{}

var API = api.Service[*Service]{
	Routes: api.Routes[*Service]{
		"/users.Get": {Handle: api.NoReq((*Service).Get)},
	},
}

type Item struct {
	ID    int64             `json:"id,string"`
	Hash  [4]byte           `json:"hash"`
	Tags  []string          `json:"tags"`
	Pair  [2]int            `json:"pair"`
	Note  string            `json:"note,omitempty"`
	Extra map[string]string `json:",embed"`
}

func (s *Service) Get(ctx context.Context) (*Item, error) { return nil, nil }
"#,
        &[],
    );
    assert!(app.errors().is_empty(), "{:#?}", app.errors());
    let proto = app.proto();
    let type_defs = &proto.repo.type_set.as_ref().unwrap().type_defs;
    let item = type_defs.iter().find(|t| t.name == "Item").unwrap();
    let Some(schemapb::schema::Schema::Struct(s)) = item.schema.as_ref().unwrap().schema.as_ref()
    else {
        panic!("{item:#?}")
    };
    let field = |name: &str| {
        s.fields
            .iter()
            .find(|f| f.name == name)
            .unwrap_or_else(|| panic!("{name}: {s:#?}"))
    };
    let kind = |name: &str| field(name).schema.as_ref().unwrap().schema.clone().unwrap();
    use schemapb::schema::Schema as S;
    assert!(matches!(kind("id"), S::Int(i) if i.stringified));
    assert!(matches!(kind("hash"), S::Bytes(b) if b.length == Some(4)));
    assert!(matches!(kind("tags"), S::Array(a) if a.length.is_none()));
    assert!(matches!(kind("pair"), S::Array(a) if a.length == Some(2)));
    assert!(field("note").optional);
    assert!(!field("tags").optional);
    // The embedded map takes every other member.
    assert!(s.additional_properties);
    assert!(matches!(
        s.additional.as_ref().unwrap().schema.as_ref().unwrap(),
        S::String(_)
    ));
}

#[test]
fn the_go_fixture_parses_cleanly() {
    // SAFETY: same ENCORE_SDK_PATH as App::new.
    unsafe {
        std::env::set_var(
            "ENCORE_SDK_PATH",
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../sdk/go"),
        );
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/go/api-framework");
    let root = root.canonicalize().unwrap();
    let session = encore_parser::ParseSession::seed(root);
    let out = session.output();
    assert!(out.diagnostics.is_empty(), "{:#?}", out.diagnostics);

    let names_of = |service: &str| -> Vec<String> {
        out.metadata
            .service_apis
            .iter()
            .find(|a| a.service == service)
            .unwrap()
            .specs
            .iter()
            .flat_map(|s| &s.endpoints)
            .map(|e| e.name.clone())
            .collect()
    };
    assert_eq!(
        names_of("users"),
        [
            "Get",
            "Create",
            "Login",
            "File",
            "List",
            "Count",
            "Ping",
            "Hook",
            "Tag",
            "Remember",
            "Recall",
            "Chat",
            "Sum",
            "Countdown",
            "purge"
        ]
    );
    assert_eq!(
        names_of("orders"),
        ["Place", "List", "Customers", "Streams", "Healthz"]
    );
}
