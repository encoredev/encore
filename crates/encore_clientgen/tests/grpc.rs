//! Snapshot tests for the gRPC client generators: a fixture proto covering
//! nested messages, enums, maps, repeated fields, proto3 optionals, oneofs,
//! 64-bit integers, bytes, well-known types, and all four streaming shapes,
//! compiled in-memory with protox and generated for every target language.

use encore_clientgen::{GeneratedFile, Lang, Options, Request, SpecInput, generate, generate_with};

#[path = "support/fixtures.rs"]
mod fixtures;
#[path = "support/plugins.rs"]
mod plugins;
#[path = "support/python.rs"]
mod python;

use fixtures::compile_fixture;

fn client_for(lang: Lang) -> Vec<GeneratedFile> {
    let fds = compile_fixture();
    let services = vec![
        "shop.v1.ProductService".to_string(),
        "shop.v1.AdminService".to_string(),
    ];
    let client = generate_with(
        &Request {
            lang,
            service_name: "shop",
            spec: SpecInput::Grpc {
                descriptor_set: fds,
                services: &services,
            },
            options: Options {
                // Where a Go client imports its messages from.
                go_gen_import_path: Some("example.com/shop/encore_gen".to_string()),
                ..Default::default()
            },
        },
        &plugins::staged(),
    )
    .unwrap();
    assert!(!client.files.is_empty());
    client.files
}

fn snapshot(lang: &str, files: &[GeneratedFile]) {
    for f in files {
        insta::assert_snapshot!(
            format!("{lang}_{}", f.path.replace(['/', '.'], "_")),
            f.contents
        );
    }
}

#[test]
fn go_client() {
    snapshot("go", &client_for(Lang::Go));
}

#[test]
fn typescript_client() {
    snapshot("ts", &client_for(Lang::TypeScript));
}

#[test]
fn python_client() {
    let fds = compile_fixture();
    let services = vec![
        "shop.v1.ProductService".to_string(),
        "shop.v1.AdminService".to_string(),
    ];
    let client = generate_with(
        &Request {
            lang: Lang::Python,
            service_name: "shop",
            spec: SpecInput::Grpc {
                descriptor_set: fds,
                services: &services,
            },
            options: Options::default(),
        },
        &plugins::staged(),
    )
    .unwrap();
    let files = &client.files;
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, "shop/grpc.py");
    // protoc-gen-py's modules, under protos/, with a package for each
    // directory; the well-known types are protobuf-py's own.
    let shared: Vec<&str> = client.shared.iter().map(|f| f.path.as_str()).collect();
    assert!(shared.contains(&"protos/shop/v1/shop_pb.py"), "{shared:?}");
    assert!(shared.contains(&"protos/__init__.py"), "{shared:?}");
    assert!(
        shared
            .iter()
            .all(|p| !p.starts_with("protos/google/protobuf/")),
        "{shared:?}"
    );
    // As the daemon lays them out in encore_gen.
    let mut all: Vec<GeneratedFile> = files
        .iter()
        .map(|f| GeneratedFile {
            path: format!("clients/{}", f.path),
            contents: f.contents.clone(),
        })
        .collect();
    all.extend(client.shared.iter().cloned());
    python::compile(&all);
    insta::assert_snapshot!("python_shop_py", files[0].contents);
}

#[test]
fn rust_client() {
    let files = client_for(Lang::Rust);
    for f in &files {
        syn::parse_file(&f.contents)
            .unwrap_or_else(|e| panic!("generated Rust does not parse: {e}\n\n{}", f.contents));
    }
    snapshot("rust", &files);
}

#[test]
fn unknown_service_is_an_error() {
    let fds = compile_fixture();
    let services = vec!["shop.v1.NoSuchService".to_string()];
    let err = generate(&Request {
        lang: Lang::Go,
        service_name: "shop",
        spec: SpecInput::Grpc {
            descriptor_set: fds,
            services: &services,
        },
        options: Options::default(),
    })
    .unwrap_err();
    assert!(err.to_string().contains("shop.v1.NoSuchService"));
}

#[test]
fn python_rpc_names_never_collide() {
    // RPCs whose names are spelled alike once cased.
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("names/v1");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("names.proto"),
        "syntax = \"proto3\";\npackage names.v1;\nmessage M {}\n\
         service S {\n  rpc GetURL(M) returns (M);\n  rpc GetUrl(M) returns (M);\n  \
         rpc get_url(M) returns (M);\n}\n",
    )
    .unwrap();
    let mut compiler = protox::Compiler::new([root.path()]).unwrap();
    compiler.include_imports(true);
    compiler.open_files(["names/v1/names.proto"]).unwrap();
    let fds = compiler.encode_file_descriptor_set();
    let services = vec!["names.v1.S".to_string()];
    let client = generate_with(
        &Request {
            lang: Lang::Python,
            service_name: "names",
            spec: SpecInput::Grpc {
                descriptor_set: &fds,
                services: &services,
            },
            options: Options::default(),
        },
        &plugins::staged(),
    )
    .unwrap();
    python::compile(&client.files);
    let py = &client.files[0].contents;

    // Each RPC has a method of its own, which calls it.
    for (method, rpc) in [
        ("get_url", "GetURL"),
        ("get_url2", "GetUrl"),
        ("get_url3", "get_url"),
    ] {
        let defined = format!("    async def {method}(");
        assert_eq!(py.matches(&defined).count(), 1, "{py}");
        let body = &py[py.find(&defined).unwrap()..];
        let call = &body[body.find("MethodInfo(").unwrap()..];
        let name = call.lines().nth(1).unwrap().trim();
        assert_eq!(name, format!("name={rpc:?},"), "{method}");
    }
}
