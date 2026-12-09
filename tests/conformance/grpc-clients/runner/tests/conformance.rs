//! Each language's driver, against every target, held to `expected.txt`:
//! one test per driver variant. See the crate's documentation for how to
//! run them.

use std::path::Path;

use encore_grpc_conformance::expect_test::expect_file;
use encore_grpc_conformance::{enabled, harness, suite_dir};

/// Runs the driver of `lang`, with `variant`, and compares its transcript
/// with `expected.txt`. `UPDATE_EXPECT=1` would write the transcript to
/// `expected.txt` instead, which is the suite's spec: don't.
fn conforms(lang: &str, variant: Option<&str>) {
    if !enabled() {
        return;
    }
    let got = harness(Path::new(env!("CARGO_TARGET_TMPDIR"))).transcript(lang, variant);
    expect_file![suite_dir().join("expected.txt")].assert_eq(&got.text);
    // A driver that printed what was expected and then crashed is broken
    // all the same.
    assert!(got.failed.is_empty(), "the driver failed: {:?}", got.failed);
}

#[test]
fn go() {
    conforms("go", None);
}

#[test]
fn ts_bun() {
    conforms("ts", Some("bun"));
}

#[test]
fn ts_node() {
    conforms("ts", Some("node"));
}

#[test]
fn py() {
    conforms("py", None);
}

#[test]
fn rs() {
    conforms("rs", None);
}
