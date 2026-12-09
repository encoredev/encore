//! Snapshot tests for the OpenAPI client generators: one fixture spec
//! exercising path/query/header params, JSON and raw bodies, $refs, nested
//! and hoisted objects, enums, oneOf, allOf, both nullability styles, and
//! int64/date-time/byte formats, generated for all four languages.

use encore_clientgen::{GeneratedClient, Lang, Options, Request, SpecInput, generate};

#[path = "support/fixtures.rs"]
mod fixtures;
#[path = "support/python.rs"]
mod python;

use fixtures::OPENAPI_SPEC as SPEC;

fn client_for(lang: Lang) -> GeneratedClient {
    generate(&Request {
        lang,
        service_name: "users",
        spec: SpecInput::OpenApi { json: SPEC },
        options: Options::default(),
    })
    .expect("generate")
}

#[test]
fn go_client() {
    let out = client_for(Lang::Go);
    assert_eq!(out.files.len(), 1);
    // A package named after the service and its `api` entry, the spec's
    // kind when the entry has no name.
    assert_eq!(out.files[0].path, "usersopenapi.go");
    insta::assert_snapshot!("openapi_go_client", out.files[0].contents);
}

#[test]
fn typescript_client() {
    let out = client_for(Lang::TypeScript);
    assert_eq!(out.files.len(), 1);
    // A module of the service's module, named after the spec's kind when its
    // `api` entry has no name.
    assert_eq!(out.files[0].path, "users/openapi.ts");
    insta::assert_snapshot!("openapi_ts_client", out.files[0].contents);
}

#[test]
fn rust_client() {
    let out = client_for(Lang::Rust);
    assert_eq!(out.files.len(), 1);
    // A module of the service's module, named after the spec's kind when
    // its `api` entry has no name.
    assert_eq!(out.files[0].path, "users/openapi.rs");
    insta::assert_snapshot!("openapi_rust_client", out.files[0].contents);
}

#[test]
fn python_client() {
    let out = client_for(Lang::Python);
    assert_eq!(out.files.len(), 1);
    // A module of the service's package, named after the spec's kind when
    // its `api` entry has no name.
    assert_eq!(out.files[0].path, "users/openapi.py");
    python::compile(&out.files);
    insta::assert_snapshot!("openapi_python_client", out.files[0].contents);
}

#[test]
fn rust_output_parses() {
    let out = client_for(Lang::Rust);
    syn::parse_file(&out.files[0].contents).expect("generated Rust parses");
}

/// An operation with a required header and a body of any JSON, as Go
/// generates it.
fn presence_client(lang: Lang) -> String {
    const SPEC: &str = r#"{
      "openapi": "3.0.3",
      "info": {"title": "t", "version": "1"},
      "paths": {"/events": {"post": {
        "operationId": "record",
        "parameters": [{"name": "X-Tenant", "in": "header", "required": true, "schema": {"type": "string"}}],
        "requestBody": {"required": true, "content": {"application/json": {"schema": {}}}},
        "responses": {"204": {"description": "ok"}}
      }}}
    }"#;
    let out = generate(&Request {
        lang,
        service_name: "events",
        spec: SpecInput::OpenApi { json: SPEC },
        options: Options::default(),
    })
    .expect("generate");
    out.files[0].contents.clone()
}

#[test]
fn go_keeps_the_fraction_of_a_second_in_date_time_params() {
    const SPEC: &str = r#"{
      "openapi": "3.0.3",
      "info": {"title": "t", "version": "1"},
      "paths": {"/events/{at}": {"get": {
        "operationId": "list",
        "parameters": [
          {"name": "at", "in": "path", "required": true, "schema": {"type": "string", "format": "date-time"}},
          {"name": "since", "in": "query", "required": true, "schema": {"type": "string", "format": "date-time"}},
          {"name": "until", "in": "query", "schema": {"type": "string", "format": "date-time"}},
          {"name": "X-Seen", "in": "header", "required": true, "schema": {"type": "string", "format": "date-time"}}
        ],
        "responses": {"204": {"description": "ok"}}
      }}}
    }"#;
    let out = generate(&Request {
        lang: Lang::Go,
        service_name: "events",
        spec: SpecInput::OpenApi { json: SPEC },
        options: Options::default(),
    })
    .expect("generate");
    let go = &out.files[0].contents;
    // The path, both queries and the header: `time.RFC3339` would send a
    // time to the second, and the server would read a different instant.
    assert_eq!(go.matches(".Format(time.RFC3339Nano)").count(), 4, "{go}");
    assert!(!go.contains("Format(time.RFC3339)"), "{go}");
}

#[test]
fn go_sends_an_empty_required_header() {
    let go = presence_client(Lang::Go);
    // An empty value is one: only a nil input lacks the header.
    assert!(!go.contains("in.XTenant == \"\""), "{go}");
    assert!(go.contains("header.Set(\"X-Tenant\", in.XTenant)"), "{go}");
}

#[test]
fn go_sends_a_nil_body_of_any_json_as_null() {
    let go = presence_client(Lang::Go);
    assert!(go.contains("Body    any"), "{go}");
    assert!(go.contains("clientrt.NullJSON(in.Body),"), "{go}");
}

#[test]
fn typescript_and_python_send_an_unset_body_of_any_json_as_null() {
    let ts = presence_client(Lang::TypeScript);
    assert!(ts.contains("json: body ?? null,"), "{ts}");
    let py = presence_client(Lang::Python);
    assert!(py.contains("content=_clients.json_body(body)"), "{py}");
}

#[test]
fn typescript_names_query_and_header_params() {
    // A path parameter stays positional; the query and header ones, the
    // required ones too, are keys of the options, which are then required,
    // as Python's keyword-only arguments are.
    let spec = r#"{
      "openapi": "3.0.3",
      "info": {"title": "orgs", "version": "1"},
      "paths": {
        "/orgs/{org}/users": {
          "get": {
            "operationId": "searchUsers",
            "parameters": [
              {"name": "org", "in": "path", "required": true, "schema": {"type": "string"}},
              {"name": "q", "in": "query", "required": true, "schema": {"type": "string"}},
              {"name": "limit", "in": "query", "schema": {"type": "integer"}},
              {"name": "X-Tenant", "in": "header", "required": true, "schema": {"type": "string"}}
            ],
            "responses": {"204": {"description": "none"}}
          }
        }
      }
    }"#;
    let out = generate(&Request {
        lang: Lang::TypeScript,
        service_name: "orgs",
        spec: SpecInput::OpenApi { json: spec },
        options: Options::default(),
    })
    .expect("generate");
    let ts = &out.files[0].contents;
    for want in [
        "searchUsers(org: string, options: SearchUsersOptions): Promise<void> {",
        "query: [[\"q\", options.q], [\"limit\", options.limit]],",
        "headers: [[\"X-Tenant\", options.xTenant]],",
        "  q: string;\n",
        "  limit?: number;\n",
        "  xTenant: string;\n",
    ] {
        assert!(ts.contains(want), "missing {want:?} in:\n{ts}");
    }
}

#[test]
fn byte_parameters_are_sent_in_base64() {
    const SPEC: &str = r#"{
      "openapi": "3.0.3",
      "info": {"title": "files", "version": "1"},
      "paths": {"/files": {"get": {
        "operationId": "getFile",
        "parameters": [
          {"name": "digest", "in": "query", "required": true, "schema": {"type": "string", "format": "byte"}},
          {"name": "salt", "in": "query", "schema": {"type": "string", "format": "byte"}},
          {"name": "X-Sig", "in": "header", "schema": {"type": "string", "format": "byte"}}
        ],
        "responses": {"204": {"description": "ok"}}
      }}}
    }"#;
    let client = |lang| {
        generate(&Request {
            lang,
            service_name: "files",
            spec: SpecInput::OpenApi { json: SPEC },
            options: Options::default(),
        })
        .expect("generate")
        .files[0]
            .contents
            .clone()
    };
    // As OpenAPI's byte format is, not JSON's quoted string.
    let go = client(Lang::Go);
    assert!(
        go.contains("base64.StdEncoding.EncodeToString(in.Digest)"),
        "{go}"
    );
    // An optional one left nil is left out; a non-nil empty one is a value.
    for field in ["Salt", "XSig"] {
        assert!(go.contains(&format!("if in.{field} != nil {{")), "{go}");
    }
    // Python's param_text sends bytes in base64.
    let py = client(Lang::Python);
    assert!(py.contains("digest: bytes"), "{py}");
}
