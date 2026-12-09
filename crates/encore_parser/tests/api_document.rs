//! The OpenAPI document `encore gen openapi` writes (ADR 0024): services'
//! framework endpoints and OpenAPI specs merged into one, as the services
//! serve them or as a gateway exposes them.

use std::collections::BTreeSet;
use std::fs;

use encore_parser::AppMetadata;
use encore_parser::api_document::{self, ApiDocument, Error, Request};
use encore_parser::session::ParseSession;
use serde_json::{Value, json};

/// `users`, a TypeScript framework service whose `get` its `api.expose`
/// routes on the gateway `api`.
const USERS: &str = r#"{ "name": "users", "lang": "typescript", "type": "encore-api",
    "api": { "expose": [{ "gateway": "api", "path": "/users/{id}" }] } }"#;

const USERS_TS: &str = r#"
import { api, Header } from "@encore.dev/framework";

interface GetParams {
  id: number;
  locale?: Header<"Accept-Language">;
}

/** A user. */
export interface User {
  id: number;
  name: string;
}

/** Get returns a user. It is cached. */
export const get = api(
  { method: "GET", path: "/users/:id", tags: { access: "admin" } },
  async (p: GetParams): Promise<User> => { throw new Error(); },
);

interface CreateParams { name: string }

export const create = api(
  { method: "POST", path: "/users" },
  async (p: CreateParams): Promise<User> => { throw new Error(); },
);
"#;

const USERS_INDEX: &str = r#"
import { Service } from "@encore.dev/framework";

export default new Service("users");
"#;

/// `billing`, a service with an OpenAPI document, whose `listInvoices` its
/// `api.expose` routes on `api` under `/billing`.
const BILLING: &str = r#"{ "name": "billing", "lang": "go",
    "api": {
      "specs": [{ "type": "openapi", "spec": "openapi.yaml" }, { "type": "graphql", "name": "graph", "schema": "schema.graphql" }],
      "expose": [
        { "gateway": "api", "src": "/billing/invoices", "dst": "/invoices" },
        { "gateway": "api", "src": "/billing/{id}/pdf", "dst": "/invoices/{id}/pdf" }
      ]
    } }"#;

const BILLING_OPENAPI: &str = r##"
openapi: 3.0.3
info: { title: Billing, version: "1" }
security: [{ key: [] }]
tags: [{ name: money, description: Where it goes }]
paths:
  /invoices:
    parameters:
      - { name: X-Tenant, in: header, required: true, schema: { type: string } }
    get:
      operationId: listInvoices
      tags: [money]
      responses:
        "200":
          description: The invoices.
          content:
            application/json:
              schema: { type: array, items: { $ref: "#/components/schemas/Invoice" } }
    post:
      operationId: createInvoice
      security: []
      responses:
        "200": { description: Made., content: { application/json: { schema: { $ref: "#/components/schemas/User" } } } }
  /invoices/{invoiceId}/pdf:
    get:
      operationId: getPdf
      parameters: [{ name: invoiceId, in: path, required: true, schema: { type: string } }]
      responses: { "200": { description: The PDF. } }
components:
  securitySchemes:
    key: { type: apiKey, in: header, name: X-Key }
  schemas:
    Invoice:
      type: object
      properties: { owner: { $ref: "#/components/schemas/User" } }
    User: { type: object, properties: { email: { type: string } } }
"##;

/// The app of `users`, `billing` and the gateway `api`, and `extra` files,
/// as `(path, contents)`.
fn app(extra: &[(&str, &str)]) -> AppMetadata {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut files = vec![
        ("encore.app.json", r#"{ "id": "my-app" }"#),
        ("users/encore.service.json", USERS),
        ("users/index.ts", USERS_INDEX),
        ("users/users.ts", USERS_TS),
        ("billing/encore.service.json", BILLING),
        ("billing/openapi.yaml", BILLING_OPENAPI),
        ("billing/schema.graphql", "type Query { a: Int }"),
        ("gateway/encore.gateway.json", r#"{ "name": "api" }"#),
    ];
    files.extend_from_slice(extra);
    for (rel, contents) in files {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }
    let out = ParseSession::seed(root.to_path_buf()).output();
    assert!(out.diagnostics.is_empty(), "{:#?}", out.diagnostics);
    out.metadata
}

fn services(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|s| s.to_string()).collect()
}

fn document(
    meta: &AppMetadata,
    names: &[&str],
    gateway: Option<&str>,
) -> Result<(Value, Vec<String>), Error> {
    let services = services(names);
    let ApiDocument { document, notes } = api_document::document(
        meta,
        &Request {
            title: "my-app",
            services: &services,
            gateway,
        },
    )?;
    Ok((serde_json::to_value(document).unwrap(), notes))
}

/// The operations of `doc`, as `(METHOD path, operationId)`.
fn operations(doc: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (path, item) in doc["paths"].as_object().unwrap() {
        for (method, op) in item.as_object().unwrap() {
            out.push((
                format!("{} {path}", method.to_ascii_uppercase()),
                op["operationId"].as_str().unwrap_or_default().to_string(),
            ));
        }
    }
    out.sort();
    out
}

#[test]
fn the_services_own_apis_merge_into_one_document() {
    let meta = app(&[]);
    let (doc, notes) = document(&meta, &["users", "billing"], None).unwrap();
    assert_eq!(doc["openapi"], "3.1.0");
    assert_eq!(doc["info"]["title"], "my-app");
    assert_eq!(
        operations(&doc),
        [
            ("GET /invoices".into(), "billing.listInvoices".into()),
            (
                "GET /invoices/{invoiceId}/pdf".into(),
                "billing.getPdf".into()
            ),
            ("GET /users/{id}".into(), "users.get".into()),
            ("POST /invoices".into(), "billing.createInvoice".into()),
            ("POST /users".into(), "users.create".into()),
        ]
    );
    // Each service is a tag, then any OpenAPI spec operation tags (Encore
    // key/value policy tags on framework endpoints are not emitted as OpenAPI
    // operation tags).
    let tags: Vec<&str> = doc["tags"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(tags, ["billing", "users", "money"]);
    assert_eq!(doc["tags"][2]["description"], "Where it goes");

    let get = &doc["paths"]["/users/{id}"]["get"];
    assert_eq!(get["tags"], json!(["users"]));
    assert_eq!(get["summary"], "Get returns a user.");
    assert_eq!(
        get["responses"]["200"]["content"]["application/json"]["schema"],
        json!({ "$ref": "#/components/schemas/users.User" })
    );
    assert_eq!(
        get["responses"]["default"],
        json!({ "$ref": "#/components/responses/APIError" })
    );
    assert_eq!(
        doc["components"]["responses"]["APIError"]["content"]["application/json"]["schema"]["required"],
        json!(["code", "message"])
    );

    // A spec's components are its service's, and so are its references.
    let schemas = doc["components"]["schemas"].as_object().unwrap();
    let mut names: Vec<&str> = schemas.keys().map(String::as_str).collect();
    names.sort();
    assert_eq!(
        names,
        [
            "billing.Invoice",
            "billing.User",
            "users.CreateParams",
            "users.User"
        ]
    );
    assert_eq!(
        schemas["billing.Invoice"]["properties"]["owner"],
        json!({ "$ref": "#/components/schemas/billing.User" })
    );
    // An OpenAPI spec's errors are its own.
    let list = &doc["paths"]["/invoices"]["get"];
    assert!(list["responses"].get("default").is_none());

    // What a spec says of all its operations, or a path's, is each one's.
    assert_eq!(list["security"], json!([{ "billing.key": [] }]));
    assert_eq!(doc["paths"]["/invoices"]["post"]["security"], json!([]));
    assert_eq!(list["parameters"][0]["name"], "X-Tenant");
    assert!(doc["paths"]["/invoices"].get("parameters").is_none());
    assert!(doc["components"]["securitySchemes"]["billing.key"].is_object());

    assert_eq!(
        notes,
        [r#"billing: its GraphQL API "graph" is left out: it has no OpenAPI document"#]
    );
}

#[test]
fn a_gateway_has_what_it_exposes_where_it_takes_it() {
    let meta = app(&[]);
    let (doc, notes) = document(&meta, &["users", "billing"], Some("api")).unwrap();
    assert_eq!(
        operations(&doc),
        [
            (
                "GET /billing/invoices".into(),
                "billing.listInvoices".into()
            ),
            // A rewrite's path names its parameters as the operation does.
            (
                "GET /billing/{invoiceId}/pdf".into(),
                "billing.getPdf".into()
            ),
            ("GET /users/{id}".into(), "users.get".into()),
            (
                "POST /billing/invoices".into(),
                "billing.createInvoice".into()
            ),
        ]
    );
    // The GraphQL API isn't exposed: there is nothing to say of it.
    assert_eq!(notes, Vec::<String>::new());
}

#[test]
fn the_services_selected_are_the_ones_described() {
    let meta = app(&[]);
    let (doc, _) = document(&meta, &["users"], None).unwrap();
    assert_eq!(
        operations(&doc),
        [
            ("GET /users/{id}".into(), "users.get".into()),
            ("POST /users".into(), "users.create".into()),
        ]
    );
    assert!(doc["components"].get("securitySchemes").is_none());
}

#[test]
fn two_services_at_one_path_and_method_are_an_error() {
    let meta = app(&[
        (
            "accounts/encore.service.json",
            r#"{ "name": "accounts", "lang": "typescript", "type": "encore-api" }"#,
        ),
        (
            "accounts/index.ts",
            r#"import { Service } from "@encore.dev/framework"; export default new Service("accounts");"#,
        ),
        (
            "accounts/accounts.ts",
            r#"
import { api } from "@encore.dev/framework";
export const make = api({ method: "POST", path: "/users" }, async (): Promise<void> => {});
"#,
        ),
    ]);
    let err = document(&meta, &["accounts", "users"], None).unwrap_err();
    assert_eq!(
        err,
        Error::Collision {
            what: "POST /users".into(),
            first: "accounts".into(),
            second: "users".into(),
        }
    );
    assert!(
        err.to_string().contains("--gateway"),
        "the error says how to avoid it: {err}"
    );
}

#[test]
fn an_unknown_gateway_is_an_error_naming_the_known() {
    let meta = app(&[]);
    let err = document(&meta, &["users"], Some("public")).unwrap_err();
    assert_eq!(
        err.to_string(),
        r#"the app has no gateway named "public" (it has: api)"#
    );
}

#[test]
fn nothing_to_describe_is_an_error() {
    let meta = app(&[]);
    let err = document(&meta, &["nosuch"], None).unwrap_err();
    assert!(matches!(err, Error::Empty(_)), "{err:?}");
}
