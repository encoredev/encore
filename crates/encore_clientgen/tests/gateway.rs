//! Snapshot tests for the per-gateway TypeScript client: what the parser
//! hands it as exposed, across all three spec kinds, per-service namespaces,
//! the SDK-coupled shell resolving its base URL through the SDK, and the
//! member-collision diagnostic.

use encore_clientgen::gateway::{
    GatewayClientRequest, GatewayService, GatewaySpec, generate_gateway_client,
};
use encore_clientgen::{Error, GraphQlDocument, SpecInput};

/// users: an OpenAPI document as the parser hands it for "api", with only
/// the operations exposed there. `ReindexRequest` is the request type of an
/// operation that isn't, which must be pruned from the output.
const USERS_OPENAPI: &str = r##"{
  "openapi": "3.0.3",
  "info": {"title": "Users", "version": "1.0"},
  "paths": {
    "/users/{id}": {
      "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "integer", "format": "int64"}}],
      "get": {
        "operationId": "getUser",
        "summary": "Fetch a user by id.",
        "responses": {"200": {"description": "ok", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/User"}}}}}
      }
    },
    "/users": {
      "get": {
        "operationId": "listUsers",
        "parameters": [
          {"name": "limit", "in": "query", "schema": {"type": "integer"}},
          {"name": "signal", "in": "query", "description": "Named like the abort signal call option, so its key is signal_.", "schema": {"type": "string"}},
          {"name": "X-Request-ID", "in": "header", "schema": {"type": "string"}}
        ],
        "responses": {"200": {"description": "ok", "content": {"application/json": {"schema": {"type": "array", "items": {"$ref": "#/components/schemas/User"}}}}}}
      },
      "post": {
        "operationId": "createUser",
        "requestBody": {"required": true, "content": {"application/json": {"schema": {"$ref": "#/components/schemas/CreateUser"}}}},
        "responses": {"201": {"description": "created", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/User"}}}}}
      }
    },
    "/users/{id}/events": {
      "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "integer", "format": "int64"}}],
      "get": {
        "operationId": "watchUser",
        "summary": "Streams the user's change events.",
        "responses": {"200": {"description": "events", "content": {"text/event-stream": {"schema": {"$ref": "#/components/schemas/UserEvent"}}}}}
      }
    }
  },
  "components": {"schemas": {
    "User": {
      "type": "object",
      "required": ["id", "name"],
      "properties": {"id": {"type": "integer", "format": "int64"}, "name": {"type": "string"}}
    },
    "CreateUser": {
      "type": "object",
      "required": ["name"],
      "properties": {"name": {"type": "string"}}
    },
    "ReindexRequest": {
      "type": "object",
      "description": "Internal shape; must not leak into the gateway client.",
      "properties": {"shard": {"type": "string"}}
    },
    "UserEvent": {
      "type": "object",
      "required": ["kind"],
      "properties": {"kind": {"type": "string"}}
    }
  }}
}"##;

/// users also mounts a GraphQL schema (the caller passing it means it's
/// exposed).
const USERS_GRAPHQL: &str = r#"
type Query {
  "The user's display name."
  displayName(id: ID!): String!
}

type Mutation {
  rename(id: ID!, name: String!): String!
}

type Subscription {
  "Emits whenever the user is renamed."
  onRename(id: ID!): String!
}
"#;

const USERS_GRAPHQL_QUERIES: &[GraphQlDocument<'static>] = &[GraphQlDocument {
    path: "queries/users.graphql",
    source: r#"
# The user's display name.
query DisplayName($id: ID!) {
  displayName(id: $id)
}

mutation Rename($id: ID!, $name: String!) {
  rename(id: $id, name: $name)
}

# Emits whenever the user is renamed.
subscription OnRename($id: ID!) {
  onRename(id: $id)
}
"#,
}];

/// shop: a proto of two services, of which only ProductService's GetProduct
/// and WatchProducts are exposed. AdminService stays internal.
const SHOP_PROTO: &str = r#"
syntax = "proto3";
package shop.v1;

message GetProductRequest { string id = 1; }
message Product {
  string id = 1;
  string name = 2;
  int64 price_cents = 3;
}
message ResetRequest { string scope = 1; }
message ResetResponse { bool ok = 1; }

service ProductService {
  // Fetches a product.
  rpc GetProduct(GetProductRequest) returns (Product);
  // Streams every product.
  rpc WatchProducts(GetProductRequest) returns (stream Product);
  rpc Reindex(ResetRequest) returns (ResetResponse);
}

service AdminService {
  rpc Purge(ResetRequest) returns (ResetResponse);
}
"#;

/// The shop methods exposed on "api".
const SHOP_METHODS: &[&str] = &[
    "shop.v1.ProductService.GetProduct",
    "shop.v1.ProductService.WatchProducts",
];

/// A gRPC spec of `services`, exposing `methods`.
fn grpc<'a>(fds: &'a [u8], services: &'a [String], methods: &'a [String]) -> GatewaySpec<'a> {
    GatewaySpec {
        input: SpecInput::Grpc {
            descriptor_set: fds,
            services,
        },
        grpc_methods: Some(methods),
    }
}

fn compile_proto(source: &str) -> Vec<u8> {
    use encore_clientgen::annotations::grpc::{PROTO_IMPORT_PATH, PROTO_SOURCE};

    struct Resolver {
        source: String,
    }
    impl protox::file::FileResolver for Resolver {
        fn open_file(&self, name: &str) -> Result<protox::file::File, protox::Error> {
            match name {
                "shop.proto" => protox::file::File::from_source(name, &self.source),
                PROTO_IMPORT_PATH => protox::file::File::from_source(name, PROTO_SOURCE),
                _ => Err(protox::Error::file_not_found(name)),
            }
        }
    }
    let mut resolver = protox::file::ChainFileResolver::new();
    resolver.add(Resolver {
        source: source.to_string(),
    });
    resolver.add(protox::file::GoogleFileResolver::new());
    let mut compiler = protox::Compiler::with_file_resolver(resolver);
    compiler.include_imports(true);
    compiler.open_file("shop.proto").unwrap();
    compiler.encode_file_descriptor_set()
}

#[test]
fn gateway_ts_client() {
    let shop_fds = compile_proto(SHOP_PROTO);
    let shop_services = vec!["shop.v1.ProductService".to_string()];
    let shop_methods: Vec<String> = SHOP_METHODS.iter().map(|m| m.to_string()).collect();
    let out = generate_gateway_client(&GatewayClientRequest {
        gateway: "api",
        system_test: false,
        services: vec![
            GatewayService {
                name: "shop",
                specs: vec![grpc(&shop_fds, &shop_services, &shop_methods)],
            },
            GatewayService {
                name: "users",
                specs: vec![
                    SpecInput::OpenApi {
                        json: USERS_OPENAPI,
                    }
                    .into(),
                    SpecInput::GraphQl {
                        sdl: USERS_GRAPHQL,
                        path: "/graphql",
                        documents: USERS_GRAPHQL_QUERIES,
                    }
                    .into(),
                ],
            },
            // Nothing of it exposed: it must be absent.
            GatewayService {
                name: "billing",
                specs: Vec::new(),
            },
        ],
    })
    .expect("generate");

    assert_eq!(out.files.len(), 1);
    assert_eq!(out.files[0].path, "api.ts");
    let ts = &out.files[0].contents;

    // Unexposed surfaces stay out: the service, the methods, and the types
    // only unexposed operations reference.
    assert!(!ts.contains("billing"), "unexposed service leaked");
    assert!(!ts.contains("ReindexRequest"), "internal type leaked");
    assert!(
        !ts.contains("AdminService"),
        "unexposed gRPC service leaked"
    );

    // The embedded descriptor set is pruned: decode it back out of the
    // generated source and check what a browser would actually receive.
    let pool = embedded_descriptor_pool(ts);
    let files: Vec<String> = pool.files().map(|f| f.name().to_string()).collect();
    assert_eq!(files, ["shop.proto"], "imports must be pruned: {files:?}");
    let services: Vec<String> = pool.services().map(|s| s.full_name().to_string()).collect();
    assert_eq!(services, ["shop.v1.ProductService"]);
    let methods: Vec<String> = pool
        .services()
        .next()
        .unwrap()
        .methods()
        .map(|m| m.name().to_string())
        .collect();
    assert_eq!(
        methods,
        ["GetProduct", "WatchProducts"],
        "Reindex must be pruned"
    );
    assert!(pool.get_message_by_name("shop.v1.ResetRequest").is_none());

    // Paths go out exactly as given: the gateway's, which the parser puts in
    // the document. A service segment in front of the path 404s; the `users`
    // service declaring `/users` makes a regression legible: it would double.
    assert!(
        ts.contains("path: `/users`,"),
        "declared path must go out as-is"
    );
    assert!(
        !ts.contains("/users/users"),
        "service name prefixed onto the path"
    );
    assert!(
        ts.contains("graphqlRequest(this.core, \"/graphql\""),
        "graphql mount path must go out as-is"
    );
    assert!(
        ts.contains("baseUrl: core.baseURL,"),
        "connect transport must post to `/<pkg.Service>/<Method>` off the bare base URL"
    );

    insta::assert_snapshot!("gateway_ts_client", ts);
}

/// A system test suite's client is the gateway's, with a suite's defaults
/// and nothing else changed: the gateway's URL in the test session, and the
/// test each request is made for.
#[test]
fn a_system_test_suites_client_needs_no_options() {
    let shop_fds = compile_proto(SHOP_PROTO);
    let shop_services = vec!["shop.v1.ProductService".to_string()];
    let shop_methods: Vec<String> = SHOP_METHODS.iter().map(|m| m.to_string()).collect();
    let client = |system_test: bool| {
        let out = generate_gateway_client(&GatewayClientRequest {
            gateway: "api",
            system_test,
            services: vec![
                GatewayService {
                    name: "shop",
                    specs: vec![grpc(&shop_fds, &shop_services, &shop_methods)],
                },
                GatewayService {
                    name: "users",
                    specs: vec![
                        SpecInput::OpenApi {
                            json: USERS_OPENAPI,
                        }
                        .into(),
                    ],
                },
            ],
        })
        .expect("generate");
        assert_eq!(out.files.len(), 1);
        assert_eq!(out.files[0].path, "api.ts");
        out.files[0].contents.clone()
    };
    let (frontend, suite) = (client(false), client(true));

    // A frontend's client knows nothing of tests.
    assert!(!frontend.contains("@encore.dev/sdk"), "{frontend}");
    assert!(!frontend.contains("inTestSession"), "{frontend}");

    // What the suite's adds, in order, and what it has in place of a
    // frontend's lines: only the header's account of the base URL.
    let added: Vec<&str> = suite
        .lines()
        .filter(|line| !frontend.lines().any(|other| other == *line))
        .collect();
    assert_eq!(
        added,
        [
            "// This is a system test suite's client: its base URL is the baseURL client",
            "// option, else the gateway's in the test session, and each request carries",
            "// the test it is made for.",
            "// Requires: @encore.dev/frontend, @encore.dev/sdk, @bufbuild/protobuf ^2, @connectrpc/connect ^2, @connectrpc/connect-web ^2.",
            "import { system as encoreSystemTest } from \"@encore.dev/sdk/testing\";",
            " * A system test's client options: the gateway's URL in the test session",
            " * unless another is given, and on each request the headers of the test it",
            " * is made for, whatever the client's own say of them. A client given",
            " * another base URL is left as it is.",
            "function inTestSession(options?: Partial<encore.ClientOptions>): encore.ClientOptions {",
            "  const trimmed = (url: string) => url.replace(/\\/+$/, \"\");",
            "  const gateway = encoreSystemTest.url(\"api\");",
            "  if (options?.baseURL !== undefined && trimmed(options.baseURL) !== trimmed(gateway)) {",
            "    return { ...options, baseURL: options.baseURL };",
            "  const send = options?.fetcher ?? ((input, init) => globalThis.fetch(input, init));",
            "  const fetcher = (async (input, init) => {",
            "    const headers = new Headers(",
            "      init?.headers ?? (input instanceof Request ? input.headers : undefined),",
            "    for (const [name, value] of Object.entries(encoreSystemTest.headers())) {",
            "      headers.set(name, value);",
            "    return await send(input, { ...init, headers });",
            "  }) as encore.Fetcher;",
            "  return { ...options, baseURL: gateway, fetcher };",
            " *",
            " * With no `baseURL` it calls the gateway in the test session, and each",
            " * request carries the test it is made for.",
            "  constructor(given?: Partial<encore.ClientOptions>) {",
            "    const options = inTestSession(given);",
        ],
        "{suite}"
    );
    let removed: Vec<&str> = frontend
        .lines()
        .filter(|line| !suite.lines().any(|other| other == *line))
        .collect();
    assert_eq!(
        removed,
        [
            "// The base URL is the baseURL client option, which is required.",
            "// Requires: @encore.dev/frontend, @bufbuild/protobuf ^2, @connectrpc/connect ^2, @connectrpc/connect-web ^2.",
            "  constructor(options: encore.ClientOptions) {",
        ]
    );
    // The options are the suite's before anything is made of them.
    let constructor = suite
        .split_once("constructor(given?: Partial<encore.ClientOptions>) {\n")
        .expect("the client's constructor")
        .1;
    assert!(
        constructor.starts_with("    const options = inTestSession(given);\n    const core = "),
        "{constructor}"
    );
}

/// Extracts the base64 `descriptorSetData` literal from generated TS and
/// decodes it into a descriptor pool — the registry a browser would build.
fn embedded_descriptor_pool(ts: &str) -> prost_reflect::DescriptorPool {
    use base64::Engine as _;
    let start = ts
        .find("const descriptorSetData =")
        .expect("embedded descriptor set");
    let mut b64 = String::new();
    for line in ts[start..].lines().skip(1) {
        let line = line.trim();
        let Some(chunk) = line.strip_prefix('"') else {
            break;
        };
        let end = chunk.find('"').expect("closing quote");
        b64.push_str(&chunk[..end]);
        if line.ends_with(';') {
            break;
        }
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .expect("valid base64");
    prost_reflect::DescriptorPool::decode(bytes.as_slice()).expect("valid descriptor set")
}

#[test]
fn nothing_exposed_yields_no_files() {
    let out = generate_gateway_client(&GatewayClientRequest {
        gateway: "api",
        system_test: false,
        services: vec![GatewayService {
            name: "billing",
            specs: Vec::new(),
        }],
    })
    .expect("generate");
    assert!(out.files.is_empty());
}

/// A rewriting expose rule puts an operation at the gateway's path, which
/// the parser writes into the document: the client calls that path.
#[test]
fn a_rewritten_path_goes_out_as_given() {
    const REWRITTEN: &str = r##"{
      "openapi": "3.0.3",
      "paths": {
        "/api/blogpost/{id}/comments": {
          "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}],
          "get": {"operationId": "comments", "responses": {"204": {"description": "ok"}}}
        }
      }
    }"##;
    let out = generate_gateway_client(&GatewayClientRequest {
        gateway: "public",
        system_test: false,
        services: vec![GatewayService {
            name: "blog",
            specs: vec![SpecInput::OpenApi { json: REWRITTEN }.into()],
        }],
    })
    .expect("generate");
    assert_eq!(out.files.len(), 1);
    assert_eq!(out.files[0].path, "public.ts");
    let ts = &out.files[0].contents;
    assert!(ts.contains("/api/blogpost/${"), "{ts}");
}

#[test]
fn member_collisions_are_an_error() {
    // The OpenAPI operation `displayName` collides with the GraphQL query
    // of the same name on the users namespace.
    const COLLIDING: &str = r##"{
      "openapi": "3.0.3",
      "paths": {
        "/display-name": {
          "get": {"operationId": "displayName", "responses": {"204": {"description": "ok"}}}
        }
      }
    }"##;
    let err = generate_gateway_client(&GatewayClientRequest {
        gateway: "api",
        system_test: false,
        services: vec![GatewayService {
            name: "users",
            specs: vec![
                SpecInput::OpenApi { json: COLLIDING }.into(),
                SpecInput::GraphQl {
                    sdl: USERS_GRAPHQL,
                    path: "/graphql",
                    documents: USERS_GRAPHQL_QUERIES,
                }
                .into(),
            ],
        }],
    })
    .expect_err("collision");
    match err {
        Error::GatewayMemberCollision { service, member } => {
            assert_eq!(service, "users");
            assert_eq!(member, "displayName");
        }
        other => panic!("unexpected error: {other}"),
    }
}
