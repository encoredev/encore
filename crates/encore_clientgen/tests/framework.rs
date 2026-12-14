//! The clients of a service's framework endpoints (encore_parser ADR 0022):
//! the OpenAPI backends', of the parser's document of them, with their
//! streams in the languages that have them.

#[path = "support/fixtures.rs"]
mod fixtures;
#[path = "support/python.rs"]
mod python;

use encore_clientgen::gateway::{GatewayClientRequest, GatewayService, generate_gateway_client};
use encore_clientgen::{Lang, Options, Request, SpecInput, SpecKind, generate};
use fixtures::FRAMEWORK_SPEC;

fn client(lang: Lang) -> String {
    let out = generate(&Request {
        lang,
        service_name: "catalog",
        spec: SpecInput::Encore {
            json: FRAMEWORK_SPEC,
        },
        options: Options::default(),
    })
    .unwrap();
    assert_eq!(out.files.len(), 1);
    if lang == Lang::Python {
        python::compile(&out.files);
    }
    out.files.into_iter().next().unwrap().contents
}

#[test]
fn go_client() {
    insta::assert_snapshot!("framework_go_client", client(Lang::Go));
}

#[test]
fn ts_client() {
    insta::assert_snapshot!("framework_ts_client", client(Lang::TypeScript));
}

#[test]
fn python_client() {
    insta::assert_snapshot!("framework_python_client", client(Lang::Python));
}

#[test]
fn rust_client() {
    insta::assert_snapshot!("framework_rust_client", client(Lang::Rust));
}

/// Python and Rust have no streams, nor the types only those have.
#[test]
fn a_language_without_streams_leaves_them_out() {
    for lang in [Lang::Python, Lang::Rust] {
        let src = client(lang);
        for name in ["chat", "logs", "feed", "Said"] {
            assert!(!src.contains(name), "{lang}: {name}");
        }
    }
}

/// Only the parser's own document says what streams: an app's OpenAPI
/// document that happens to have the extension is read as it was.
#[test]
fn an_openapi_documents_extension_is_no_stream() {
    let out = generate(&Request {
        lang: Lang::TypeScript,
        service_name: "catalog",
        spec: SpecInput::OpenApi {
            json: FRAMEWORK_SPEC,
        },
        options: Options::default(),
    })
    .unwrap();
    assert!(!out.files[0].contents.contains("streamInOut"));
}

#[test]
fn the_kind_names_its_client() {
    assert_eq!(SpecKind::Encore.default_api_name(), "api");
    for (lang, path) in [
        (Lang::Go, "catalogapi.go"),
        (Lang::TypeScript, "catalog/api.ts"),
        (Lang::Python, "catalog/api.py"),
        (Lang::Rust, "catalog/api.rs"),
    ] {
        let out = generate(&Request {
            lang,
            service_name: "catalog",
            spec: SpecInput::Encore {
                json: FRAMEWORK_SPEC,
            },
            options: Options::default(),
        })
        .unwrap();
        assert_eq!(out.files[0].path, path);
    }
}

fn gateway(system_test: bool) -> String {
    let out = generate_gateway_client(&GatewayClientRequest {
        gateway: "api",
        system_test,
        services: vec![GatewayService {
            name: "catalog",
            specs: vec![
                SpecInput::Encore {
                    json: FRAMEWORK_SPEC,
                }
                .into(),
            ],
        }],
    })
    .unwrap();
    out.files.into_iter().next().unwrap().contents
}

#[test]
fn gateway_client() {
    insta::assert_snapshot!("framework_gateway_client", gateway(false));
}

/// A suite's streams carry its test, as its requests do.
#[test]
fn a_suites_streams_carry_its_test() {
    let ts = gateway(true);
    assert!(ts.contains("headers: encoreSystemTest.headers()"), "{ts}");
    assert!(ts.contains("return { ...options, baseURL: gateway, fetcher, webSocket };"));
}

#[test]
fn integer_enums_generate_numeric_client_literals() {
    let spec = r##"{
        "openapi":"3.1.0",
        "paths":{"/priority":{"get":{"operationId":"priority","responses":{"200":{
            "description":"", "content":{"application/json":{"schema":{"$ref":"#/components/schemas/Priority"}}}
        }}}}},
        "components":{"schemas":{"Priority":{"type":"integer","format":"int32","enum":[-1,1]}}}
    }"##;
    for (lang, expected) in [
        (Lang::Python, "Priority = Literal[-1, 1]"),
        (Lang::Go, "type Priority int\n"),
        (Lang::TypeScript, "export type Priority = -1 | 1;"),
    ] {
        let out = generate(&Request {
            lang,
            service_name: "orders",
            spec: SpecInput::Encore { json: spec },
            options: Options::default(),
        })
        .unwrap();
        let src = &out.files[0].contents;
        assert!(src.contains(expected), "{src}");
        if lang == Lang::Go {
            let code = src.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(code.contains("PriorityNeg1 Priority = -1"), "{src}");
            assert!(code.contains("Priority1 Priority = 1"), "{src}");
        }
    }
}
