//! The generated Go clients, checked in where a module that requires only
//! `sdk.encore.dev/v2` builds them: `tests/go/clients`, whose `go vet`, `gofmt`
//! and tests check them, with the messages their gRPC clients share under
//! `encore_gen/protos`, as `protoc-gen-go` generates them (the staged
//! plugin: `cargo xtask stage-components`). Besides the catalog's, it holds
//! two gRPC clients for the tests of what gRPC messages can hold:
//! `conformancegrpc`, of the conformance suite's protos
//! (`tests/conformance/grpc-clients/proto`), and `edgegrpc`, of
//! [`EDGE_PROTO`]. This test keeps those files what the generators write;
//! run it with `ENCORE_UPDATE_FIXTURES=1` to rewrite them.

#[path = "support/fixtures.rs"]
mod fixtures;
#[path = "support/plugins.rs"]
mod plugins;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use encore_clientgen::plugin::{Commands, Plugin};
use encore_clientgen::{GeneratedClient, Lang, Options, Request, SpecInput, generate_with};

/// The import path of the module's `encore_gen`, which the gRPC clients
/// import their messages under.
const GO_GEN: &str = "encore.dev/tests/clients/encore_gen";

/// A proto2 file of what the Go generator must name and encode with care:
/// fields whose names clash once Pascal-cased or with a getter, defaults of
/// every kind (non-finite, quoted, an enum's whose first value is not
/// zero), unpacked and packed lists, groups, enum aliases, and messages
/// named like the package's own declarations.
const EDGE_PROTO: &str = r#"syntax = "proto2";

package edge.v1;

enum Level {
  LEVEL_LOW = 1;
  LEVEL_HIGH = 2;
}

enum Alias {
  option allow_alias = true;
  ALIAS_ZERO = 0;
  ALIAS_ONE = 1;
  ALIAS_UNO = 1;
}

message Clash {
  optional int32 n = 1 [default = 5];
  optional int32 get_n = 2;
  optional string foo_bar = 3;
  optional string FooBar = 4;
  optional double inf = 5 [default = inf];
  optional float nan = 6 [default = nan];
  optional Level level = 7;
  optional bytes blob = 8 [default = "\000\377"];
  optional string quoted = 9 [default = "a\"b\n"];
  repeated int32 unpacked = 10;
  repeated int32 packed = 11 [packed = true];
  optional group Grouped = 12 {
    optional int32 x = 13;
  }
  repeated group Many = 14 {
    optional int32 y = 15;
  }
  optional Alias alias = 16;
  optional codec codec = 17;
  optional sint32 zig = 18;
  repeated sint64 zags = 19;
  optional fixed32 f32 = 20;
  optional sfixed64 sf64 = 21;
}

message codec {
  optional int32 x = 1;
}

message message {}

service Edge {
  rpc Echo(Clash) returns (Clash);
}
"#;

/// The suite's directory of the conformance tests of the gRPC clients.
fn conformance_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/conformance/grpc-clients")
}

/// The descriptor set of `file`, under `root`, with its imports and their
/// source info, as the parser keeps it for the app's own files (the
/// well-known types' is no generator's concern: they are protobuf-go's).
fn compile(root: &Path, file: &str) -> Vec<u8> {
    let mut compiler = protox::Compiler::new([root]).unwrap();
    compiler.include_imports(true);
    compiler.include_source_info(true);
    compiler.open_files([file]).unwrap();
    compiler.encode_file_descriptor_set()
}

/// The proto fixture's descriptor set ([`fixtures::compile_fixture`]'s
/// protos), with source info.
fn shop() -> Vec<u8> {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("shop/v1");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("common.proto"), fixtures::COMMON_PROTO).unwrap();
    std::fs::write(dir.join("shop.proto"), fixtures::SHOP_PROTO).unwrap();
    compile(root.path(), "shop/v1/shop.proto")
}

/// The Go client of `service`'s `api` entry `name`, of `spec`.
fn client(service: &str, name: &str, spec: SpecInput<'_>) -> GeneratedClient {
    let plugins = Commands::new().with(Plugin::Go, plugins::command(Plugin::Go));
    generate_with(
        &Request {
            lang: Lang::Go,
            service_name: service,
            spec,
            options: Options {
                api_name: Some(name.to_string()),
                go_gen_import_path: Some(GO_GEN.to_string()),
                ..Default::default()
            },
        },
        &plugins,
    )
    .unwrap_or_else(|e| panic!("generating {service}'s {name}: {e}"))
}

/// Lays out `client` in `files`, the `encore_gen` of a consumer, as the
/// daemon does: a directory per package, named as its file, and the shared
/// files at their paths, which every client giving one must give alike.
fn land(files: &mut BTreeMap<String, String>, client: GeneratedClient) {
    for f in client.files {
        let package = f.path.trim_end_matches(".go");
        files.insert(format!("clients/{package}/{}", f.path), f.contents);
    }
    for f in client.shared {
        if let Some(prev) = files.insert(f.path.clone(), f.contents.clone()) {
            assert_eq!(prev, f.contents, "two clients give {} unalike", f.path);
        }
    }
}

/// The `encore_gen` directory of a service calling `catalog`, whose `api`
/// has an OpenAPI entry, a GraphQL one named `storefront`, and a gRPC one,
/// and `conformance` and `edge`, each with a gRPC one, as the daemon lays it
/// out: paths relative to it.
fn generated() -> BTreeMap<String, String> {
    let services = fixtures::shop_services();
    let shop = shop();
    let specs = [
        (
            "api",
            SpecInput::Encore {
                json: fixtures::FRAMEWORK_SPEC,
            },
        ),
        (
            "openapi",
            SpecInput::OpenApi {
                json: fixtures::OPENAPI_SPEC,
            },
        ),
        (
            "storefront",
            SpecInput::GraphQl {
                sdl: fixtures::GRAPHQL_SDL,
                path: "/graphql",
                documents: fixtures::GRAPHQL_QUERIES,
            },
        ),
        (
            "grpc",
            SpecInput::Grpc {
                descriptor_set: &shop,
                services: &services,
            },
        ),
    ];
    let mut files = BTreeMap::new();
    for (name, spec) in specs {
        land(&mut files, client("catalog", name, spec));
    }

    let conformance = compile(
        &conformance_dir().join("proto"),
        "conformance/v1/conformance.proto",
    );
    let edge_root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(edge_root.path().join("edge/v1")).unwrap();
    std::fs::write(edge_root.path().join("edge/v1/edge.proto"), EDGE_PROTO).unwrap();
    let edge = compile(edge_root.path(), "edge/v1/edge.proto");
    for (service, fds, grpc_service) in [
        ("conformance", &conformance, "conformance.v1.Conformance"),
        ("edge", &edge, "edge.v1.Edge"),
    ] {
        let services = [grpc_service.to_string()];
        let spec = SpecInput::Grpc {
            descriptor_set: fds,
            services: &services,
        };
        land(&mut files, client(service, "grpc", spec));
    }
    files
}

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/go/clients/encore_gen")
}

fn on_disk(dir: &Path, base: &Path, out: &mut BTreeMap<String, String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let path = entry.unwrap().path();
        if path.is_dir() {
            on_disk(&path, base, out);
        } else {
            let rel = path
                .strip_prefix(base)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            out.insert(rel, std::fs::read_to_string(&path).unwrap());
        }
    }
}

#[test]
fn checked_in_clients_are_current() {
    let dir = fixture_dir();
    let want = generated();
    if std::env::var_os("ENCORE_UPDATE_FIXTURES").is_some() {
        let _ = std::fs::remove_dir_all(&dir);
        for (rel, contents) in &want {
            let path = dir.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }
        return;
    }
    let mut have = BTreeMap::new();
    on_disk(&dir, &dir, &mut have);
    let stale: Vec<&String> = want
        .keys()
        .chain(have.keys())
        .filter(|rel| want.get(*rel) != have.get(*rel))
        .collect();
    assert!(
        stale.is_empty(),
        "{} differs from what the generators write: {stale:?}; \
         run this test with ENCORE_UPDATE_FIXTURES=1 to rewrite it",
        dir.display()
    );
}
