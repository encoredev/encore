//! End-to-end extraction, validation, and proto-conversion snapshots for
//! services discovered from `encore.service.json` files.

use encore_parser::{FileInput, app_metadata_to_proto, parse_app};

/// Parse an app made up only of the given `(path, contents)` service files.
fn parse_services(files: &[(&str, &str)]) -> (encore_parser::AppMetadata, Vec<String>) {
    let inputs = files
        .iter()
        .map(|(path, text)| FileInput::encore_service(*path, *text))
        .collect();
    let (metadata, diagnostics) = parse_app(inputs);
    let messages = diagnostics.into_iter().map(|d| d.message).collect();
    (metadata, messages)
}

#[test]
fn extracts_services() {
    let (metadata, diagnostics) = parse_services(&[
        (
            "users/encore.service.json",
            r#"{ "name": "users", "lang": "typescript" }"#,
        ),
        (
            "billing/encore.service.json",
            r#"{ "name": "billing", "lang": "go" }"#,
        ),
    ]);
    assert!(
        diagnostics.is_empty(),
        "unexpected diagnostics: {diagnostics:#?}"
    );
    insta::assert_yaml_snapshot!(metadata.services);
}

#[test]
fn reports_duplicate_service_names() {
    let (_metadata, diagnostics) = parse_services(&[
        (
            "a/encore.service.json",
            r#"{ "name": "users", "lang": "typescript" }"#,
        ),
        (
            "b/encore.service.json",
            r#"{ "name": "users", "lang": "go" }"#,
        ),
    ]);
    assert_eq!(
        diagnostics,
        vec!["service \"users\" is already defined".to_string()]
    );
}

/// An invalid name is an invalid-service error at the name,
/// not at the whole file: the rest of the config is fine.
#[test]
fn reports_an_invalid_service_name_at_the_name() {
    let text = r#"{ "name": "user_events", "lang": "go" }"#;
    let (_metadata, diagnostics) = parse_app(vec![FileInput::encore_service(
        "events/encore.service.json",
        text,
    )]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    let diag = &diagnostics[0];
    assert_eq!(diag.code, encore_parser::ir::ErrorCode::InvalidService);
    assert_eq!(
        diag.message,
        "invalid service name \"user_events\": must be lowercase letters, digits and \
         hyphens, start with a letter, not end with a hyphen nor have two in a row, and be at \
         most 63 characters (try \"user-events\")"
    );
    let range = diag.range.expect("a range");
    assert_eq!(
        &text[range.lo as usize..range.hi as usize],
        r#""user_events""#
    );
}

/// A directory belongs to exactly one service. Nesting leaves every question
/// about a file inside the inner one with two answers.
#[test]
fn reports_nested_services() {
    let (_metadata, diagnostics) = parse_services(&[
        (
            "users/encore.service.json",
            r#"{ "name": "users", "lang": "go" }"#,
        ),
        (
            "users/inner/encore.service.json",
            r#"{ "name": "inner", "lang": "go" }"#,
        ),
    ]);
    assert_eq!(diagnostics.len(), 1, "{diagnostics:#?}");
    assert!(
        diagnostics[0].contains("overlapping root directories"),
        "{}",
        diagnostics[0]
    );
    assert!(diagnostics[0].contains("users") && diagnostics[0].contains("inner"));
}

/// Siblings are fine, including one whose name is a prefix of the other's — the
/// check compares path components, not strings.
#[test]
fn sibling_services_do_not_overlap() {
    let (_metadata, diagnostics) = parse_services(&[
        (
            "users/encore.service.json",
            r#"{ "name": "users", "lang": "go" }"#,
        ),
        (
            "users2/encore.service.json",
            r#"{ "name": "users2", "lang": "go" }"#,
        ),
    ]);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
}

#[test]
fn reports_invalid_service_config() {
    // Malformed JSON, a missing language, and an unknown language each yield a
    // single diagnostic anchored at the offending file.
    let (_metadata, diagnostics) = parse_services(&[
        ("bad/encore.service.json", r#"{ "name": "x", }"#),
        ("nolang/encore.service.json", r#"{ "name": "y" }"#),
        (
            "badlang/encore.service.json",
            r#"{ "name": "z", "lang": "ruby" }"#,
        ),
    ]);
    assert_eq!(diagnostics.len(), 3, "got: {diagnostics:#?}");
    assert!(diagnostics[0].starts_with("invalid encore.service.json:"));
    assert!(diagnostics[1].contains("must set \"lang\""));
    assert!(diagnostics[2].contains("unknown variant `ruby`"));
}

#[test]
fn converts_services_to_proto() {
    let (metadata, diagnostics) = parse_services(&[
        (
            "users/encore.service.json",
            r#"{ "name": "users", "lang": "typescript" }"#,
        ),
        (
            "billing/encore.service.json",
            r#"{ "name": "billing", "lang": "go" }"#,
        ),
        (
            "catalog/encore.service.json",
            r#"{ "name": "catalog", "lang": "rust" }"#,
        ),
        (
            "analytics/encore.service.json",
            r#"{ "name": "analytics", "lang": "python" }"#,
        ),
    ]);
    assert!(
        diagnostics.is_empty(),
        "unexpected diagnostics: {diagnostics:#?}"
    );

    let proto = app_metadata_to_proto(&metadata, &[], &[], &[], &Default::default());
    let r = proto.data.resources.expect("resources");
    assert_eq!(r.services.len(), 4);

    use encore_parser::metapb::Lang;
    let users = &r.services["users"];
    assert_eq!(users.name, "users");
    assert!(users.api_specs.is_empty());
    assert_eq!(
        users.def.as_ref().expect("service def").language,
        Lang::Typescript as i32
    );
    assert_eq!(
        r.services["billing"]
            .def
            .as_ref()
            .expect("service def")
            .language,
        Lang::Go as i32
    );
    assert_eq!(
        r.services["catalog"]
            .def
            .as_ref()
            .expect("service def")
            .language,
        Lang::Rust as i32
    );
    assert_eq!(
        r.services["analytics"]
            .def
            .as_ref()
            .expect("service def")
            .language,
        Lang::Python as i32
    );

    // Each service's root dir round-trips through the repo's interned path table:
    // the `ServiceDef.root_dir` PathRef resolves back to the config file's parent
    // directory (relative here, as the input paths are relative).
    use std::path::PathBuf;
    let index = proto.repo.source_index.as_ref().expect("source index");
    let resolve = |name: &str| {
        let def = r.services[name].def.as_ref().unwrap();
        encore_parser::source_index::resolve(index, def.root_dir.as_ref().unwrap())
    };
    assert_eq!(resolve("users"), Some(PathBuf::from("users")));
    assert_eq!(resolve("billing"), Some(PathBuf::from("billing")));
}
