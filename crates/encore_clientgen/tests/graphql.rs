//! Snapshot tests for the GraphQL client generators: one fixture schema
//! exercising recursion, interfaces, unions, enums, custom scalars, input
//! objects, and argument defaults, generated for all four languages.

use encore_clientgen::{
    GeneratedClient, GraphQlDocument, Lang, Options, Request, SpecInput, generate,
};

#[path = "support/fixtures.rs"]
mod fixtures;
#[path = "support/python.rs"]
mod python;

use fixtures::{GRAPHQL_QUERIES as QUERIES, GRAPHQL_SDL as SDL};

fn generate_for(lang: Lang) -> GeneratedClient {
    generate(&Request {
        lang,
        service_name: "usersvc",
        spec: SpecInput::GraphQl {
            sdl: SDL,
            path: "/graphql",
            documents: QUERIES,
        },
        options: Options::default(),
    })
    .expect("generation succeeds")
}

fn single_file(lang: Lang, expected_path: &str) -> String {
    let client = generate_for(lang);
    assert_eq!(client.files.len(), 1);
    assert_eq!(client.files[0].path, expected_path);
    client.files[0].contents.clone()
}

#[test]
fn go_client() {
    insta::assert_snapshot!(
        "graphql_go_client",
        single_file(Lang::Go, "usersvcgraphql.go")
    );
}

#[test]
fn typescript_client() {
    insta::assert_snapshot!(
        "graphql_ts_client",
        single_file(Lang::TypeScript, "usersvc/graphql.ts")
    );
}

#[test]
fn rust_client() {
    let contents = single_file(Lang::Rust, "usersvc/graphql.rs");
    // The generated module must at least be syntactically valid Rust.
    syn::parse_file(&contents).expect("generated Rust parses");
    insta::assert_snapshot!("graphql_rust_client", contents);
}

#[test]
fn python_client() {
    let contents = single_file(Lang::Python, "usersvc/graphql.py");
    python::compile(&generate_for(Lang::Python).files);
    insta::assert_snapshot!("graphql_python_client", contents);
}

#[test]
fn operation_document() {
    // The compiled wire document for `Me` includes its referenced fragment.
    let go = single_file(Lang::Go, "usersvcgraphql.go");
    let start = go.find("queryMe = `").expect("queryMe document present");
    let doc = &go[start + "queryMe = `".len()..];
    let doc = &doc[..doc.find('`').expect("document terminated")];
    insta::assert_snapshot!("graphql_document_me", doc);
}

#[test]
fn execute_only_client_without_documents() {
    for lang in [Lang::Go, Lang::TypeScript, Lang::Rust, Lang::Python] {
        let client = generate(&Request {
            lang,
            service_name: "usersvc",
            spec: SpecInput::GraphQl {
                sdl: SDL,
                path: "/graphql",
                documents: &[],
            },
            options: Options::default(),
        })
        .expect("execute-only client generates");
        let code = &client.files[0].contents;
        match lang {
            Lang::Go => {
                assert!(code.contains("func Execute[T any]"), "{code}");
                assert!(code.contains("func Subscribe[T any]"), "{code}");
            }
            Lang::TypeScript => {
                assert!(code.contains("export function execute<"), "{code}");
                assert!(code.contains("export function subscribe<"), "{code}");
            }
            Lang::Rust => {
                syn::parse_file(code).expect("execute-only Rust parses");
                assert!(code.contains("pub fn execute<T>"), "{code}");
                assert!(code.contains("pub fn subscribe<T>"), "{code}");
            }
            Lang::Python => {
                python::compile(&client.files);
                assert!(code.contains("async def execute("), "{code}");
                assert!(code.contains("async def subscribe("), "{code}");
            }
        }
    }
}

#[test]
fn invalid_schemas_error() {
    let request = |sdl| {
        generate(&Request {
            lang: Lang::Go,
            service_name: "usersvc",
            spec: SpecInput::GraphQl {
                sdl,
                path: "/graphql",
                documents: &[],
            },
            options: Options::default(),
        })
    };
    assert!(matches!(
        request("type User {"),
        Err(encore_clientgen::Error::InvalidGraphQl(_))
    ));
    assert!(matches!(
        request("type Widget { id: ID! }"),
        Err(encore_clientgen::Error::InvalidGraphQl(_))
    ));
}

#[test]
fn python_names_never_collide() {
    // Operations and variables whose Python spellings are the same, and
    // variables named like a call's options.
    let sdl = "type Query {\n  fooBar: String\n  foo_bar: Int\n  \
               user(timeout: Int, timeout_: Int, headers: Int): String\n}\n";
    let docs = [GraphQlDocument {
        path: "queries.graphql",
        source: "\
            query fooBar { fooBar }\n\
            query foo_bar { foo_bar }\n\
            query user($timeout: Int, $timeout_: Int, $headers: Int) {\n\
              user(timeout: $timeout, timeout_: $timeout_, headers: $headers)\n\
            }\n",
    }];
    let client = generate(&Request {
        lang: Lang::Python,
        service_name: "usersvc",
        spec: SpecInput::GraphQl {
            sdl,
            path: "/graphql",
            documents: &docs,
        },
        options: Options::default(),
    })
    .expect("generation succeeds");
    python::compile(&client.files);
    let py = &client.files[0].contents;

    // Each operation sends its own document.
    for (function, document, field) in [
        ("foo_bar", "_QUERY_FOO_BAR", "fooBar"),
        ("foo_bar2", "_QUERY_FOO_BAR2", "foo_bar"),
    ] {
        let defined = format!("{document} = \"\"\"");
        let at = py.find(&defined).expect("the document is defined");
        assert_eq!(py.matches(&defined).count(), 1, "{py}");
        let body = &py[at..at + py[at..].find("}\"\"\"").unwrap()];
        assert!(body.contains(field), "{body}");
        let method = py
            .find(&format!("    async def {function}("))
            .expect("the method is defined");
        let sent = &py[method..method + py[method..].find("return").unwrap()];
        assert!(
            sent.contains(&format!("self._execute({document}, ")),
            "{sent}"
        );
    }
    // The arguments are named around the options, and apart.
    assert!(
        py.contains(r#"{"timeout": timeout2, "timeout_": timeout3, "headers": headers2}"#),
        "{py}"
    );
}
