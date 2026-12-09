//! The specs the client generators' tests generate from: one per kind,
//! each exercising what its generators must handle.

// Each test binary uses only some of them.
#![allow(dead_code)]

/// An OpenAPI spec exercising path/query/header params, JSON and raw
/// bodies, $refs, nested and hoisted objects, enums, oneOf, allOf, both
/// nullability styles, and int64/date-time/byte formats.
pub const OPENAPI_SPEC: &str = r##"{
  "openapi": "3.0.3",
  "info": {"title": "User Directory", "version": "1.0"},
  "paths": {
    "/users": {
      "get": {
        "operationId": "listUsers",
        "summary": "List users with optional filtering.",
        "parameters": [
          {"name": "limit", "in": "query", "description": "Max results.", "schema": {"type": "integer", "format": "int64"}},
          {"name": "status", "in": "query", "schema": {"$ref": "#/components/schemas/Status"}},
          {"name": "tags", "in": "query", "schema": {"type": "array", "items": {"type": "string"}}},
          {"name": "X-Request-ID", "in": "header", "schema": {"type": "string"}}
        ],
        "responses": {"200": {"description": "ok", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/UserList"}}}}}
      },
      "post": {
        "operationId": "createUser",
        "summary": "Create a user.",
        "requestBody": {"required": true, "content": {"application/json": {"schema": {"$ref": "#/components/schemas/CreateUserRequest"}}}},
        "responses": {"201": {"description": "created", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/User"}}}}}
      }
    },
    "/users/{id}": {
      "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "integer", "format": "int64"}}],
      "get": {
        "operationId": "getUser",
        "summary": "Fetch a user by id.",
        "responses": {"200": {"description": "ok", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/User"}}}}}
      },
      "delete": {
        "operationId": "deleteUser",
        "responses": {"204": {"description": "deleted"}}
      }
    },
    "/users/{id}/avatar": {
      "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "integer", "format": "int64"}}],
      "get": {
        "operationId": "getAvatar",
        "summary": "The user's avatar image.",
        "responses": {"200": {"description": "png", "content": {"image/png": {"schema": {"type": "string", "format": "binary"}}}}}
      },
      "put": {
        "operationId": "uploadAvatar",
        "summary": "Replace the user's avatar image.",
        "requestBody": {"required": true, "content": {"image/png": {"schema": {"type": "string", "format": "binary"}}}},
        "responses": {"204": {"description": "stored"}}
      }
    },
    "/users/{id}/settings": {
      "put": {
        "operationId": "updateSettings",
        "parameters": [{"name": "id", "in": "path", "required": true, "schema": {"type": "integer", "format": "int64"}}],
        "requestBody": {"required": true, "content": {"application/json": {"schema": {"$ref": "#/components/schemas/Settings"}}}},
        "responses": {"200": {"description": "ok", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/Settings"}}}}}
      }
    },
    "/search": {
      "get": {
        "operationId": "search",
        "summary": "Search users and teams.",
        "parameters": [{"name": "q", "in": "query", "required": true, "schema": {"type": "string"}}],
        "responses": {"200": {"description": "ok", "content": {"application/json": {"schema": {
          "type": "object",
          "required": ["results"],
          "properties": {"results": {"type": "array", "items": {"oneOf": [
            {"$ref": "#/components/schemas/User"},
            {"$ref": "#/components/schemas/Team"}
          ]}}}
        }}}}}
      }
    }
  },
  "components": {"schemas": {
    "Status": {"type": "string", "enum": ["active", "suspended", "deleted"], "description": "Account status."},
    "User": {
      "type": "object",
      "description": "A user account.",
      "required": ["id", "name", "status", "createdAt"],
      "properties": {
        "id": {"type": "integer", "format": "int64"},
        "name": {"type": "string"},
        "email": {"type": "string", "nullable": true, "description": "Primary email; null when unverified."},
        "bio": {"type": ["string", "null"]},
        "status": {"$ref": "#/components/schemas/Status"},
        "createdAt": {"type": "string", "format": "date-time"},
        "avatarSha": {"type": "string", "format": "byte"},
        "tags": {"type": "array", "items": {"type": "string"}},
        "metadata": {"type": "object", "additionalProperties": {"type": "string"}},
        "address": {"type": "object", "required": ["city"], "properties": {"street": {"type": "string"}, "city": {"type": "string"}}},
        "manager": {"$ref": "#/components/schemas/User"}
      }
    },
    "Team": {
      "type": "object",
      "required": ["id", "members"],
      "properties": {
        "id": {"type": "string"},
        "members": {"type": "array", "items": {"$ref": "#/components/schemas/User"}}
      }
    },
    "UserList": {
      "type": "object",
      "required": ["users", "total"],
      "properties": {
        "users": {"type": "array", "items": {"$ref": "#/components/schemas/User"}},
        "total": {"type": "integer"}
      }
    },
    "CreateUserRequest": {
      "type": "object",
      "required": ["name"],
      "properties": {
        "name": {"type": "string"},
        "email": {"type": "string"},
        "status": {"$ref": "#/components/schemas/Status"}
      }
    },
    "AuditFields": {
      "type": "object",
      "required": ["updatedAt"],
      "properties": {
        "updatedAt": {"type": "string", "format": "date-time"},
        "updatedBy": {"type": "string"}
      }
    },
    "Settings": {
      "description": "User settings with audit fields.",
      "allOf": [
        {"$ref": "#/components/schemas/AuditFields"},
        {"type": "object", "properties": {
          "theme": {"type": "string", "enum": ["light", "dark"]},
          "notifications": {"type": "boolean"}
        }}
      ]
    }
  }}
}"##;

/// A GraphQL schema exercising recursion, interfaces, unions, enums, custom
/// scalars, input objects, and argument defaults.
pub const GRAPHQL_SDL: &str = r#"
"""When something happened."""
scalar DateTime

"""A user's role."""
enum Role {
  """Full access."""
  ADMIN
  MEMBER
}

"""Filtering options for user searches."""
input UserFilter {
  """Full-text query."""
  text: String
  role: Role
  limit: Int = 25
  """Nested filters, all of which must match."""
  and: [UserFilter!]
  not: UserFilter
}

input NewPost {
  title: String!
  body: String!
  tags: [String!]
}

"""Anything that has a globally unique ID."""
interface Node {
  id: ID!
}

"""A registered user."""
type User implements Node {
  id: ID!
  """The user's display name."""
  name: String!
  email: String
  role: Role!
  joinedAt: DateTime!
  """The user's direct manager."""
  manager: User
  friends: [User!]!
  posts: [Post!]!
  """Avatar URL at a given size."""
  avatar(size: Int!): String
}

"""A blog post."""
type Post implements Node {
  id: ID!
  title: String!
  body: String!
  author: User!
  tags: [String!]
  publishedAt: DateTime
}

"""A search hit."""
union SearchResult = User | Post

type Query {
  """Fetches the currently authenticated user."""
  me: User!
  """Looks up a user."""
  user(id: ID!): User
  """Searches users."""
  users(filter: UserFilter, first: Int = 10): [User!]!
  node(id: ID!): Node
  search(q: String!): [SearchResult!]!
}

type Mutation {
  """Publishes a new post."""
  createPost(authorId: ID!, post: NewPost!): Post!
  setRole(userId: ID!, role: Role!): User!
}

type Subscription {
  """Emits whenever a new post is published."""
  onPostCreated(authorId: ID): Post!
}
"#;

/// Client-authored GraphQL operation documents exercising fragments, nested
/// recursion, field arguments, input objects with defaults, interfaces, unions
/// with inline fragments, and mutations against [`GRAPHQL_SDL`].
pub const GRAPHQL_QUERIES: &[encore_clientgen::GraphQlDocument<'static>] =
    &[encore_clientgen::GraphQlDocument {
        path: "queries/users.graphql",
        source: r#"
fragment UserFields on User {
  id
  name
  email
  role
  joinedAt
}

# Fetches the currently authenticated user.
query Me {
  me {
    ...UserFields
    posts {
      id
      title
      body
      tags
      publishedAt
    }
  }
}

# Looks up a user with optional manager and avatar.
query User($id: ID!) {
  user(id: $id) {
    ...UserFields
    avatar(size: 64)
    manager {
      id
      name
    }
  }
}

# Searches users.
query Users($filter: UserFilter, $first: Int = 10) {
  users(filter: $filter, first: $first) {
    ...UserFields
  }
}

query Node($id: ID!) {
  node(id: $id) {
    __typename
    id
    ... on User {
      name
    }
    ... on Post {
      title
    }
  }
}

query Search($q: String!) {
  search(q: $q) {
    ... on User {
      id
      name
    }
    ... on Post {
      id
      title
    }
  }
}

# Publishes a new post.
mutation CreatePost($authorId: ID!, $post: NewPost!) {
  createPost(authorId: $authorId, post: $post) {
    id
    title
    body
    tags
    publishedAt
    author {
      id
      name
    }
  }
}

mutation SetRole($userId: ID!, $role: Role!) {
  setRole(userId: $userId, role: $role) {
    ...UserFields
  }
}

# Streams newly created posts.
subscription OnPostCreated($authorId: ID) {
  onPostCreated(authorId: $authorId) {
    id
    title
    author {
      id
      name
    }
  }
}
"#,
    }];

/// A proto package covering nested messages, enums, maps, repeated fields,
/// proto3 optionals, oneofs, 64-bit integers, bytes, well-known types, and
/// all four streaming shapes, compiled in-memory with protox.
pub const COMMON_PROTO: &str = r#"
syntax = "proto3";
package shop.common.v1;

// Money is an amount in a currency.
message Money {
  string currency_code = 1;
  int64 units = 2;
  int32 nanos = 3;
}

enum Region {
  REGION_UNSPECIFIED = 0;
  REGION_EU = 1;
  REGION_US = 2;
}
"#;

pub const SHOP_PROTO: &str = r#"
syntax = "proto3";
package shop.v1;

import "google/protobuf/duration.proto";
import "google/protobuf/struct.proto";
import "google/protobuf/timestamp.proto";
import "google/protobuf/wrappers.proto";
import "shop/v1/common.proto";

message Product {
  string id = 1;
  string display_name = 2;
  shop.common.v1.Money price = 3;
  repeated string tags = 4;
  map<string, string> labels = 5;
  map<int64, Dimensions> dimensions_by_version = 6;
  Status status = 7;
  bytes thumbnail = 8;
  uint64 stock = 9;
  optional int32 priority = 10;
  google.protobuf.Timestamp created_at = 11;
  google.protobuf.Duration ttl = 12;
  google.protobuf.StringValue description = 13;
  google.protobuf.Struct metadata = 14;
  google.protobuf.Value extra = 15;
  shop.common.v1.Region region = 16;

  message Dimensions {
    double width = 1;
    double height = 2;
  }

  oneof identifier {
    string sku = 17;
    Barcode barcode = 18;
  }
}

message Barcode {
  string value = 1;
}

enum Status {
  STATUS_UNSPECIFIED = 0;
  STATUS_ACTIVE = 1;
  STATUS_ARCHIVED = 2;
}

message GetProductRequest {
  string id = 1;
}

message ListProductsRequest {
  int32 page_size = 1;
  string page_token = 2;
}

message ListProductsResponse {
  repeated Product products = 1;
  string next_page_token = 2;
}

message WatchProductsRequest {
  repeated string ids = 1;
}

message UploadProductsResponse {
  int64 count = 1;
}

message ChatMessage {
  string text = 1;
}

service ProductService {
  // GetProduct returns a product by id.
  rpc GetProduct(GetProductRequest) returns (Product) {
    option idempotency_level = NO_SIDE_EFFECTS;
  }
  rpc ListProducts(ListProductsRequest) returns (ListProductsResponse);
  rpc WatchProducts(WatchProductsRequest) returns (stream Product);
  rpc UploadProducts(stream Product) returns (UploadProductsResponse);
  rpc Chat(stream ChatMessage) returns (stream ChatMessage);
}

message PingRequest {}

message PingResponse {
  google.protobuf.Timestamp at = 1;
}

service AdminService {
  rpc Ping(PingRequest) returns (PingResponse);
}
"#;

/// Compiled once: tests run concurrently, and per-test compilation into a
/// shared directory would race (a thread could compile a half-written file).
pub fn compile_fixture() -> &'static [u8] {
    static FDS: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    FDS.get_or_init(|| {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("shop/v1");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("common.proto"), COMMON_PROTO).unwrap();
        std::fs::write(dir.join("shop.proto"), SHOP_PROTO).unwrap();

        let mut compiler = protox::Compiler::new([root.path()]).unwrap();
        compiler.include_imports(true);
        compiler.include_source_info(false);
        compiler.open_files(["shop/v1/shop.proto"]).unwrap();
        compiler.encode_file_descriptor_set()
    })
}

/// The services of the proto fixture clients are generated for.
pub fn shop_services() -> Vec<String> {
    vec![
        "shop.v1.ProductService".to_string(),
        "shop.v1.AdminService".to_string(),
    ]
}

/// A service's framework endpoints, as the parser's document of them
/// (`encore_parser`'s `apispec::framework`): each place a field travels, what
/// only that document has (a wildcard, an unsigned 64-bit number), and a
/// stream of each kind.
#[allow(dead_code)]
pub const FRAMEWORK_SPEC: &str = r##"{
  "openapi": "3.1.0",
  "paths": {
    "/rooms/{id}": {
      "get": {
        "operationId": "GetRoom",
        "description": "GetRoom returns a room.",
        "parameters": [
          {"name": "id", "in": "path", "required": true, "schema": {"type": "integer", "format": "uint64"}},
          {"name": "tag", "in": "query", "required": false, "schema": {"type": "array", "items": {"type": "string"}}},
          {"name": "X-Tenant", "in": "header", "required": true, "schema": {"type": "string"}}
        ],
        "responses": {"200": {"description": "", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/Room"}}}}}
      }
    },
    "/rooms": {
      "post": {
        "operationId": "createRoom",
        "requestBody": {"required": true, "content": {"application/json": {"schema": {"type": "object", "required": ["name"], "properties": {"name": {"type": "string"}}}}}},
        "responses": {"200": {"description": "", "content": {"application/json": {"schema": {"$ref": "#/components/schemas/PageRoom"}}}}}
      }
    },
    "/files/{*path}": {
      "get": {
        "operationId": "readFile",
        "parameters": [{"name": "path", "in": "path", "required": true, "schema": {"type": "string"}}],
        "responses": {"200": {"description": "", "content": {"application/json": {"schema": {"type": "array", "items": {"type": "string"}}}}}}
      }
    },
    "/catalog.Purge": {
      "post": {"operationId": "Purge", "responses": {"200": {"description": ""}}}
    },
    "/chat/{room}": {
      "get": {
        "operationId": "chat",
        "description": "chat answers each message with one.",
        "parameters": [
          {"name": "room", "in": "path", "required": true, "schema": {"type": "string"}},
          {"name": "name", "in": "query", "required": false, "schema": {"type": "string"}},
          {"name": "X-Token", "in": "header", "required": true, "schema": {"type": "string"}}
        ],
        "responses": {"200": {"description": ""}},
        "x-encore-stream": {
          "incoming": {"type": "object", "required": ["text"], "properties": {"text": {"type": "string"}}},
          "outgoing": {"$ref": "#/components/schemas/Said"}
        }
      }
    },
    "/logs": {
      "get": {
        "operationId": "logs",
        "responses": {"200": {"description": ""}},
        "x-encore-stream": {"outgoing": {"$ref": "#/components/schemas/Said"}}
      }
    },
    "/sum": {
      "get": {
        "operationId": "sum",
        "responses": {"200": {"description": "", "content": {"application/json": {"schema": {"type": "object", "required": ["total"], "properties": {"total": {"type": "integer", "format": "int64"}}}}}}},
        "x-encore-stream": {"incoming": {"type": "number"}}
      }
    },
    "/feed": {
      "get": {
        "operationId": "feed",
        "responses": {"200": {"description": ""}},
        "x-encore-stream": {"incoming": {"$ref": "#/components/schemas/Said"}}
      }
    }
  },
  "components": {"schemas": {
    "Room": {
      "type": "object",
      "required": ["id", "kind", "owner", "seen"],
      "properties": {
        "id": {"type": "integer", "format": "uint64"},
        "kind": {"type": "string", "enum": ["open", "closed"]},
        "owner": {"anyOf": [{"$ref": "#/components/schemas/Owner"}, {"type": "null"}]},
        "seen": {"type": "string", "format": "date-time"},
        "note": {"type": "string", "description": "Anything else."}
      }
    },
    "Owner": {"type": "object", "required": ["name"], "properties": {"name": {"type": "string"}}},
    "PageRoom": {
      "type": "object",
      "required": ["items"],
      "properties": {
        "items": {"type": "array", "items": {"$ref": "#/components/schemas/Room"}},
        "next": {"anyOf": [{"$ref": "#/components/schemas/PageRoom"}, {"type": "null"}]}
      }
    },
    "Said": {"type": "object", "required": ["by", "text"], "properties": {"by": {"type": "string"}, "text": {"type": "string"}}}
  }}
}"##;
