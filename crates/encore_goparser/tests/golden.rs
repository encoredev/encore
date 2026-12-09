use encore_goparser::parser;
use encore_goparser::scanner;
use encore_goparser::token::FileSet;
use serde_json::Value;
use std::io::Write;
use std::process::{Command, Stdio};

/// Snapshots a JSON value rendered by serde_json's own serializer.
///
/// Deliberately not `insta::assert_json_snapshot!`: that re-serializes the
/// value through insta's serializer, which — when any workspace crate enables
/// serde_json's `arbitrary_precision` feature (rolldown does) — leaks the
/// crate-private `$serde_json::private::Number` representation into the
/// snapshot. serde_json's own serializer renders numbers identically with or
/// without the feature, so this snapshot is stable under feature unification.
fn assert_json_text_snapshot(name: String, value: &Value) {
    insta::assert_snapshot!(name, serde_json::to_string_pretty(value).unwrap());
}

#[test]
fn scanner_matches_go_oracle() {
    let fixtures = [
        (
            "operators",
            scanner::Mode::SCAN_COMMENTS,
            "package p\nfunc f(){ a += b<<2; c := <-ch; _ = a&^b != c || !ok }\n",
        ),
        (
            "comments",
            scanner::Mode::SCAN_COMMENTS,
            "package p\n// doc\nvar x = 1 /* block */\n",
        ),
        (
            "literals",
            scanner::Mode::SCAN_COMMENTS,
            "package p\nvar _ = []any{0, 0b1010, 0o77, 0x1.fp3, 1_000, 1.2e-3i, 'å', \"x\\n\", `raw`}\n",
        ),
        (
            "unicode",
            scanner::Mode::SCAN_COMMENTS,
            "package π\nvar café = 1\n",
        ),
        (
            "line_directive",
            scanner::Mode::SCAN_COMMENTS,
            "package p\n//line other.go:10:5\nvar x int\n",
        ),
        (
            "invalid_string",
            scanner::Mode::SCAN_COMMENTS,
            "package p\nvar s = \"unterminated\n",
        ),
    ];

    for (name, mode, src) in fixtures {
        let fset = FileSet::new();
        let file = fset.add_file("input.go", -1, src.len() as i32);
        let rust = scanner::Scanner::scan_all(file, src, mode);
        let rust_json = serde_json::to_value(rust).unwrap();
        let go_json = run_oracle(
            "scanner",
            &[
                ("--filename", "input.go"),
                ("--mode", &mode.bits().to_string()),
            ],
            src,
        );
        assert_eq!(rust_json, go_json, "scanner fixture {name}");
        assert_json_text_snapshot(format!("scanner_{name}"), &rust_json);
    }
}

#[test]
fn parser_matches_go_oracle() {
    let mode = parser::Mode::PARSE_COMMENTS
        | parser::Mode::ALL_ERRORS
        | parser::Mode::SKIP_OBJECT_RESOLUTION;
    let fixtures = [
        (
            "decls_and_generics",
            r#"// Package p docs.
package p

import (
    "context"
    alias "net/http"
)

type Set[T comparable] map[T]struct{}

func (s Set[T]) Has(v T) bool {
    _, ok := s[v]
    return ok
}

var _ = alias.MethodGet
var _ context.Context
"#,
        ),
        (
            "control_flow",
            r#"package p

func f(ch <-chan int, out chan<- int, xs []int) {
label:
    for i, x := range xs {
        switch {
        case i%2 == 0:
            out <- x
        default:
            go func() { defer println(x) }()
            break label
        }
    }
    select {
    case v := <-ch:
        _ = v
    default:
    }
}
"#,
        ),
        (
            "composite_and_functions",
            r#"package p

var _ = []struct{
    Name string
    Fn func(int) int
}{
    {Name: "a", Fn: func(v int) int { return v + 1 }},
}
"#,
        ),
        ("invalid", "package p\nfunc f( {\n"),
    ];

    for (name, src) in fixtures {
        let fset = FileSet::new();
        let rust = parser::parse_file_json_output(&fset, "input.go", src, mode).unwrap();
        let rust_json = serde_json::to_value(rust).unwrap();
        let mode_bits = mode.bits().to_string();
        let go_json = run_oracle(
            "parser",
            &[
                ("--kind", "file"),
                ("--filename", "input.go"),
                ("--mode", &mode_bits),
            ],
            src,
        );
        assert_eq!(rust_json, go_json, "parser fixture {name}");
        assert_json_text_snapshot(format!("parser_{name}"), &rust_json);
    }
}

#[test]
fn parse_expr_matches_go_oracle() {
    let mode = parser::Mode::ALL_ERRORS | parser::Mode::SKIP_OBJECT_RESOLUTION;
    let src = "map[string][]int{\"a\": xs[lo:hi:max], \"b\": fn[T](1, 2)...}";
    let fset = FileSet::new();
    let rust = parser::parse_expr_output(&fset, "expr.go", src, mode).unwrap();
    let rust_json = serde_json::to_value(rust).unwrap();
    let mode_bits = mode.bits().to_string();
    let go_json = run_oracle(
        "parser",
        &[
            ("--kind", "expr"),
            ("--filename", "expr.go"),
            ("--mode", &mode_bits),
        ],
        src,
    );
    assert_eq!(rust_json, go_json);
    assert_json_text_snapshot("parser_expr".to_string(), &rust_json);
}

fn run_oracle(command: &str, args: &[(&str, &str)], input: &str) -> Value {
    let go_cache = std::env::temp_dir().join("encore_goparser_gocache");
    std::fs::create_dir_all(&go_cache).expect("create Go cache");
    let mut child = Command::new("go")
        .arg("run")
        .arg(".")
        .arg(command)
        .args(args.iter().flat_map(|(key, value)| [*key, *value]))
        .env("GOCACHE", go_cache)
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/oracle"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start Go oracle");

    child
        .stdin
        .as_mut()
        .expect("stdin was piped")
        .write_all(input.as_bytes())
        .expect("write oracle input");

    let output = child.wait_with_output().expect("wait for Go oracle");
    assert!(
        output.status.success(),
        "oracle failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("decode oracle JSON")
}
