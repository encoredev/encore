//! Runs generated Python clients: a service package with an OpenAPI, a
//! GraphQL and a gRPC module, called by `python/run_clients.py` against local
//! servers through the module functions and `AsyncClient`, under the Python
//! SDK (`sdk/py/infra`).
//!
//! It needs the SDK's environment with its dev dependencies, and its native
//! runtime built (`cargo xtask build-py-runtime`). The interpreter is
//! `ENCORE_TEST_PYTHON`, else the SDK's `.venv` (`uv sync --project
//! sdk/py/infra`); without one, or without the runtime, the test is skipped
//! with a note.

use std::path::{Path, PathBuf};
use std::process::Command;

use encore_clientgen::{
    GeneratedFile, Lang, Options, Request, SpecInput, SpecKind, generate, generate_with,
    python_clients_init, python_package_init,
};

#[path = "support/plugins.rs"]
mod plugins;
#[path = "support/python.rs"]
mod python;

const OPENAPI: &str = r##"{
  "openapi": "3.0.3",
  "info": { "title": "Shop", "version": "1" },
  "paths": {
    "/products/{sku}": {
      "get": {
        "operationId": "getProduct",
        "parameters": [{ "name": "sku", "in": "path", "required": true, "schema": { "type": "string" } }],
        "responses": { "200": { "description": "ok", "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Product" } } } } }
      }
    },
    "/products": {
      "get": {
        "operationId": "listProducts",
        "parameters": [
          { "name": "limit", "in": "query", "schema": { "type": "integer" } },
          { "name": "timeout", "in": "query", "schema": { "type": "integer" } },
          { "name": "X-Tenant", "in": "header", "schema": { "type": "string" } }
        ],
        "responses": { "200": { "description": "ok", "content": { "application/json": { "schema": { "type": "array", "items": { "$ref": "#/components/schemas/Product" } } } } } }
      },
      "post": {
        "operationId": "createProduct",
        "requestBody": { "required": true, "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Product" } } } },
        "responses": { "200": { "description": "ok", "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Product" } } } } }
      }
    }
  },
  "components": {
    "schemas": {
      "Product": {
        "type": "object",
        "required": ["sku", "name"],
        "properties": { "sku": { "type": "string" }, "name": { "type": "string" } }
      }
    }
  }
}"##;

const SDL: &str = r#"
type Product {
  sku: String!
  name: String!
}

type Query {
  products(skus: [String!]!, timeout: Int): [Product!]!
  fail: String
}
"#;

const QUERIES: &[encore_clientgen::GraphQlDocument<'static>] =
    &[encore_clientgen::GraphQlDocument {
        path: "queries/shop.graphql",
        source: r#"
query Products($skus: [String!]!, $timeout: Int) {
  products(skus: $skus, timeout: $timeout) {
    sku
    name
  }
}

query Fail {
  fail
}
"#,
    }];

const PROTO: &str = r#"
syntax = "proto3";
package shop.v1;

import "google/protobuf/any.proto";
import "google/protobuf/wrappers.proto";
import "shop/v1/legacy.proto";

message GetItemRequest { string sku = 1; }
message Item {
  string sku = 1;
  int64 stock = 2;
}
message WatchRequest {
  repeated string skus = 1;
  // How long the server waits before each item after the first.
  int64 pause_ms = 2;
}
message Count { int64 count = 1; }

enum Kind {
  KIND_UNSPECIFIED = 0;
  KIND_MUG = 1;
}

// Fields named like what a generated class's body uses, the floats JSON
// has no number for, an enum, an Any and a proto2 message.
message Values {
  string field = 1;
  string classmethod = 2;
  double d = 3;
  float f = 4;
  repeated double ds = 5;
  map<string, double> by_name = 6;
  google.protobuf.DoubleValue maybe_d = 7;
  Kind kind = 8;
  google.protobuf.Any packed = 9;
  Legacy legacy = 10;
}

// Only ever in an Any, or an error's details: no RPC names it.
message Note { string text = 1; }

service ShopService {
  rpc GetItem(GetItemRequest) returns (Item);
  rpc Watch(WatchRequest) returns (stream Item);
  rpc Upload(stream Item) returns (Count);
  rpc Echo(stream Item) returns (stream Item);
  rpc Mirror(Values) returns (Values);
}
"#;

/// Explicit presence and declared defaults, which proto3 cannot declare.
const LEGACY_PROTO: &str = r#"
syntax = "proto2";
package shop.v1;

message Legacy {
  optional int32 n = 1 [default = 5];
  optional string s = 2 [default = "x"];
  optional int32 z = 3;
  optional string quoted = 4 [default = "say \"hé\"\n\\"];
  optional bytes raw = 5 [default = "\000\377\""];
  optional double inf = 6 [default = -inf];
  optional float nan = 7 [default = nan];
  optional bool yes = 8 [default = true];
  optional Size size = 9 [default = SIZE_LARGE];
  optional uint64 big = 10 [default = 18446744073709551615];
}

enum Size {
  SIZE_SMALL = 1;
  SIZE_LARGE = 2;
}
"#;

fn descriptor_set() -> Vec<u8> {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("shop/v1");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("shop.proto"), PROTO).unwrap();
    std::fs::write(dir.join("legacy.proto"), LEGACY_PROTO).unwrap();
    let mut compiler = protox::Compiler::new([root.path()]).unwrap();
    compiler.include_imports(true);
    compiler.include_source_info(false);
    compiler.open_files(["shop/v1/shop.proto"]).unwrap();
    compiler.encode_file_descriptor_set()
}

/// The Python clients of `service`, for each `(api name, spec)`, with the
/// package's `__init__.py`, and the files they share, which the daemon puts
/// in `encore_gen` itself (the gRPC messages' modules, in `protos/`).
fn package(
    service: &str,
    specs: &[(&str, SpecInput<'_>)],
) -> (Vec<GeneratedFile>, Vec<GeneratedFile>) {
    let plugins = plugins::staged();
    let mut files = Vec::new();
    let mut shared = Vec::new();
    let mut modules = Vec::new();
    for (name, spec) in specs {
        let client = generate_with(
            &Request {
                lang: Lang::Python,
                service_name: service,
                spec: *spec,
                options: Options {
                    api_name: Some(name.to_string()),
                    ..Default::default()
                },
            },
            &plugins,
        )
        .unwrap();
        files.extend(client.files);
        shared.extend(client.shared);
        modules.push((name.to_string(), spec.kind()));
    }
    files.push(python_package_init(service, &modules));
    (files, shared)
}

#[test]
fn package_init_snapshot() {
    let modules = [
        ("openapi".to_string(), SpecKind::OpenApi),
        ("storefront".to_string(), SpecKind::GraphQl),
        ("grpc".to_string(), SpecKind::Grpc),
        ("internal".to_string(), SpecKind::Grpc),
    ];
    let init = python_package_init("catalog", &modules);
    assert_eq!(init.path, "catalog/__init__.py");
    python::compile(std::slice::from_ref(&init));
    insta::assert_snapshot!("python_package_init", init.contents);
}

#[test]
fn clients_are_named_after_their_api_entry() {
    let name = |lang, api_name: Option<&str>| {
        let client = generate(&Request {
            lang,
            service_name: "catalog",
            spec: SpecInput::GraphQl {
                sdl: SDL,
                path: "/graphql",
                documents: QUERIES,
            },
            options: Options {
                api_name: api_name.map(str::to_string),
                ..Default::default()
            },
        })
        .unwrap();
        client.files[0].path.clone()
    };
    // Python, Rust and TypeScript nest a module in the service's package or
    // module; Go names a package after the service and the entry.
    assert_eq!(name(Lang::Python, Some("internal")), "catalog/internal.py");
    assert_eq!(name(Lang::Rust, Some("internal")), "catalog/internal.rs");
    assert_eq!(
        name(Lang::TypeScript, Some("internal")),
        "catalog/internal.ts"
    );
    assert_eq!(name(Lang::Go, Some("internal")), "cataloginternal.go");
    // An entry without a name is named after its kind.
    assert_eq!(name(Lang::Python, None), "catalog/graphql.py");
    assert_eq!(name(Lang::Rust, None), "catalog/graphql.rs");
    assert_eq!(name(Lang::TypeScript, None), "catalog/graphql.ts");
    assert_eq!(name(Lang::Go, None), "cataloggraphql.go");
    // A keyword is no module name: Python's is suffixed, Rust's raw
    // (`r#type`, in `type.rs`).
    assert_eq!(name(Lang::Python, Some("import")), "catalog/import_.py");
    assert_eq!(name(Lang::Rust, Some("type")), "catalog/type.rs");
    assert_eq!(name(Lang::Rust, Some("my-api")), "catalog/my_api.rs");
}

/// The repository root.
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The interpreter to run the clients with, and why there is none.
fn sdk_python(sdk: &Path) -> Result<PathBuf, String> {
    let python = match std::env::var_os("ENCORE_TEST_PYTHON") {
        Some(p) => PathBuf::from(p),
        None => sdk.join(".venv/bin/python"),
    };
    if !python.exists() {
        return Err(format!(
            "no {} (set ENCORE_TEST_PYTHON, or run `uv sync --project sdk/py/infra`)",
            python.display()
        ));
    }
    let built = std::fs::read_dir(sdk.join("encore"))
        .unwrap()
        .flatten()
        .any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("_encore_runtime")
        });
    if !built
        && std::env::var_os("ENCORE_PYTHON_RUNTIME_LIB").is_none()
        && std::env::var_os("ENCORE_PYTHON_RUNTIME_DIR").is_none()
    {
        return Err("the Python runtime is not built (cargo xtask build-py-runtime)".into());
    }
    Ok(python)
}

#[test]
fn generated_clients_call_services() {
    let fds = descriptor_set();
    let services = vec!["shop.v1.ShopService".to_string()];
    let (shop, shared) = package(
        "shop",
        &[
            ("openapi", SpecInput::OpenApi { json: OPENAPI }),
            (
                "storefront",
                SpecInput::GraphQl {
                    sdl: SDL,
                    path: "/graphql",
                    documents: QUERIES,
                },
            ),
            (
                "grpc",
                SpecInput::Grpc {
                    descriptor_set: &fds,
                    services: &services,
                },
            ),
        ],
    );
    // A service the runtime does not know, as under `encore test`.
    let (ghost, _) = package(
        "ghost",
        &[("openapi", SpecInput::OpenApi { json: OPENAPI })],
    );
    python::compile(&shop);
    python::compile(&shared);

    let sdk = repo_root().join("sdk/py/infra");
    let python = match sdk_python(&sdk) {
        Ok(python) => python,
        Err(why) => {
            eprintln!("skipping the run of the generated clients: {why}");
            return;
        }
    };

    let dir = tempfile::tempdir().unwrap();
    let clients = dir.path().join("encore_gen/clients");
    python::write(&clients, &shop);
    python::write(&clients, &ghost);
    python::write(&dir.path().join("encore_gen"), &shared);
    // As the daemon writes them.
    std::fs::write(dir.path().join("encore_gen/__init__.py"), "").unwrap();
    std::fs::write(
        clients.join("__init__.py"),
        python_clients_init(&["shop", "ghost"]),
    )
    .unwrap();

    let driver = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/python/run_clients.py");
    let path = std::env::join_paths([dir.path(), &sdk, &sdk.join("tests")]).unwrap();
    let out = Command::new(&python)
        .arg(&driver)
        .env("PYTHONPATH", path)
        .env_remove("ENCORE_RUNTIME_CONFIG")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.trim_end().ends_with("ok"),
        "the generated clients failed:\n{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
