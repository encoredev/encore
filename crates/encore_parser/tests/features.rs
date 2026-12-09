//! encore.app.json's `features`: the experimental features an app opts into
//! (ADR 0015). There are none left. Those there were, Workers and ClickHouse
//! databases, need no opt-in, and naming one is a warning that it does
//! nothing.

use encore_parser::ir::{ErrorCode, Severity};
use encore_parser::{FileInput, parse_app};

const DATABASES: &str = r#"import { Database } from "@encore.dev/sdk/storage/clickhouse";

export const events = new Database("events");
export const audit = new Database("audit", { tags: { data: "analytics" } });
export const named = Database.named("events");
"#;

#[test]
fn clickhouse_databases_need_no_opt_in() {
    for manifest in [None, Some(r#"{ "features": [] }"#)] {
        let mut files = vec![FileInput::typescript("app/db.ts", DATABASES)];
        files.extend(manifest.map(|m| FileInput::app_manifest("encore.app.json", m)));
        let (metadata, diagnostics) = parse_app(files);
        assert!(diagnostics.is_empty(), "{manifest:?}: {diagnostics:#?}");
        assert_eq!(metadata.resources.len(), 2, "{metadata:#?}");
    }
}

#[test]
fn a_feature_that_was_experimental_is_a_warning() {
    let manifest = r#"{ "features": ["workers", "clickhouse"] }"#;
    let (metadata, diagnostics) = parse_app(vec![
        FileInput::app_manifest("encore.app.json", manifest),
        FileInput::typescript("app/db.ts", DATABASES),
    ]);
    assert_eq!(metadata.resources.len(), 2, "{metadata:#?}");
    let mut named: Vec<&str> = Vec::new();
    for diagnostic in &diagnostics {
        assert_eq!(
            diagnostic.code,
            ErrorCode::DeprecatedConfig,
            "{diagnostics:#?}"
        );
        assert_eq!(diagnostic.severity, Severity::Warning, "{diagnostics:#?}");
        let range = diagnostic.range.as_ref().expect("a range");
        named.push(&manifest[range.lo as usize..range.hi as usize]);
    }
    assert_eq!(
        named,
        [r#""workers""#, r#""clickhouse""#],
        "{diagnostics:#?}"
    );
}

/// Each warning points at its own entry: not at the same name written
/// earlier, in a comment or another key, or at its first repetition.
#[test]
fn each_warning_points_at_its_entry() {
    let manifest = r#"{
  // "workers" are available to every app now.
  "id": "clickhouse",
  "features": ["workers", "clickhouse", "workers"]
}"#;
    let (_, diagnostics) = parse_app(vec![FileInput::app_manifest("encore.app.json", manifest)]);
    let features = manifest.find(r#""features""#).unwrap();
    let mut at: Vec<(usize, &str)> = diagnostics
        .iter()
        .map(|d| {
            let range = d.range.as_ref().expect("a range");
            let (lo, hi) = (range.lo as usize, range.hi as usize);
            (lo, &manifest[lo..hi])
        })
        .collect();
    at.sort();
    assert!(at.iter().all(|&(lo, _)| lo > features), "{diagnostics:#?}");
    let names: Vec<&str> = at.iter().map(|&(_, name)| name).collect();
    assert_eq!(names, [r#""workers""#, r#""clickhouse""#, r#""workers""#]);
    assert_ne!(at[0].0, at[2].0, "{diagnostics:#?}");
}

#[test]
fn an_unknown_feature_is_refused() {
    let (_, diagnostics) = parse_app(vec![FileInput::app_manifest(
        "encore.app.json",
        r#"{ "features": ["wrokers"] }"#,
    )]);
    let [diagnostic] = diagnostics.as_slice() else {
        panic!("{diagnostics:#?}");
    };
    assert_eq!(diagnostic.code, ErrorCode::InvalidConfig);
    assert_eq!(diagnostic.severity, Severity::Error);
    assert!(
        diagnostic.message.contains(r#""wrokers""#),
        "{}",
        diagnostic.message
    );
}
