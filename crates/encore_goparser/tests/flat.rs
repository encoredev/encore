//! The flat parser against the boxed one: for every source, the flat tree
//! converted to `goast` must equal goparser's tree, positions included, with
//! the same errors.
//!
//! Runs on the inline fixtures and the crate's testdata. To run it over more
//! Go, list directories in `FLAT_CORPUS` (`:`-separated), for instance the
//! standard library, whose testdata holds plenty of broken files:
//!
//! ```text
//! FLAT_CORPUS=$(go env GOROOT)/src cargo test --release -p encore-goparser --test flat
//! ```

use std::path::{Path, PathBuf};

use encore_goparser::flat;
use encore_goparser::goast;
use encore_goparser::parser::{self, Mode};
use encore_goparser::token::{FileSet, Pos};
use encore_goparser::visit::{self as boxed_visit, EqIgnorePos};

const FIXTURES: &[&str] = &[
    "package p\n",
    "// doc\npackage p // trailing\n\nimport (\n\t\"fmt\" // fmt\n\tx \"os\"\n\t. \"strings\"\n)\n",
    "package p\nfunc f(a, b int, c ...string) (r int, err error) { return }\n",
    "package p\ntype G[T any, U ~int | ~string] struct{ a T; b, c U `json:\"b\"` }\n",
    "package p\ntype A [N]int\ntype B[T interface{ M() }] = []T\nfunc (g *G[T]) m() {}\n",
    "package p\nfunc f() {\n\tfor i := range 10 { if i > 2 { break } else if x { continue } else { goto L } }\nL:\n\tswitch x := y.(type) { case int: default: }\n\tselect { case v := <-ch: _ = v; case ch <- 1: default: }\n\tdefer f()\n\tgo func() {}()\n}\n",
    "package p\nvar _ = []any{0, 0b1010, 0o77, 0x1.fp3, 1_000, 1.2e-3i, 'å', \"x\\n\", `raw\nstring`, map[string]int{\"a\": 1}, s[1:2:3], s[:], x.(T), <-ch, &T{}, *p, !b, ^x}\n",
    "package p\nvar c chan<- <-chan int\nvar d = (<-chan int)(nil)\n",
    "//go:build linux && go1.21\n\npackage p\n",
    "package π\nvar café = 1 // ünïcode\n",
    // Go 1.28 (proposal #12854): type-inferred composite literals.
    "package p\nvar a T = {X: 1, Y: {2, 3}}\nvar b = S{Use: {mw}, Routes: {\"GET /\": {Expose: {\"api\"}, Tags: {\"k\": \"v\"}}}}\nfunc f() T {\n\tg({A: 1}, {1, 2})\n\tif x == ({1}) { return {} }\n\treturn {X: 2}\n}\n",
    // Errors and recovery.
    "package p\nfunc f() { x := }\n",
    "package p\nfunc f( { }\n",
    "package p\nvar s = \"unterminated\n",
    "package p\nfunc f() { if x { } else y }\n",
    "package p\nfunc f(a, b) {}\nfunc g(a int, b) {}\nfunc h(...int, int) {}\n",
    "package p\ntype T[] int\n",
    "package p\nimport 1\nimport\n",
    "package p\nfunc f() { for a, b, c := range x {} }\n",
    "package p\nfunc f() { switch x = y.(type) {} }\n",
    "package p\nfunc f() { go (f()); defer x }\n",
    "pakage p\n",
    "",
    "package _\n",
];

fn check(name: &str, src: &str, mode: Mode) {
    let boxed = {
        let fset = FileSet::new();
        parser::parse_file_output(&fset, name, src, mode).expect("parses")
    };
    let fset = FileSet::new();
    let (ast, errors) = flat::parse_file(&fset, name, src, mode);
    assert_eq!(errors, boxed.1, "{name}: errors differ");
    let flat = flat::convert::to_goast(&ast);
    let boxed = boxed.0.expect("goparser always returns a file");
    assert_eq!(
        flat_walk(&ast),
        boxed_walk(&boxed),
        "{name}: the walks differ"
    );
    if flat != boxed {
        let first = flat
            .decls
            .iter()
            .zip(&boxed.decls)
            .position(|(a, b)| a != b);
        match first {
            Some(i) => panic!(
                "{name}: declaration {i} differs\nflat:  {:#?}\nboxed: {:#?}",
                flat.decls[i], boxed.decls[i]
            ),
            None => panic!("{name}: file differs\nflat:  {flat:#?}\nboxed: {boxed:#?}"),
        }
    }
}

/// One visited node: its kind, span, and the edges leading to it.
type Step = (String, Pos, Pos, Vec<String>);

fn kind(debug: String) -> String {
    debug.split('(').next().unwrap_or_default().to_string()
}

fn flat_walk(ast: &flat::Ast) -> Vec<Step> {
    struct W<'a>(&'a flat::Ast, Vec<Step>);
    impl<'a> flat::visit::Visit<'a> for W<'a> {
        fn visit(
            &mut self,
            node: flat::visit::NodeRef<'a>,
            path: &flat::visit::AstNodePath<'a>,
        ) -> flat::visit::VisitControl {
            let edges = path.iter().map(|f| format!("{:?}", f.edge)).collect();
            self.1.push((
                kind(format!("{node:?}")),
                node.pos(self.0),
                node.end(self.0),
                edges,
            ));
            flat::visit::VisitControl::Continue
        }
    }
    let mut w = W(ast, Vec::new());
    flat::visit::inspect_with_path(ast, &mut w);
    w.1
}

fn boxed_walk(file: &goast::GoFile) -> Vec<Step> {
    struct W(Vec<Step>);
    impl boxed_visit::Visit for W {
        fn visit(
            &mut self,
            node: boxed_visit::NodeRef<'_>,
            path: &boxed_visit::AstNodePath<'_>,
        ) -> boxed_visit::VisitControl {
            let edges = path.iter().map(|f| format!("{:?}", f.edge)).collect();
            self.0
                .push((kind(format!("{node:?}")), node.pos(), node.end(), edges));
            boxed_visit::VisitControl::Continue
        }
    }
    let mut w = W(Vec::new());
    boxed_visit::inspect_with_path(file, &mut w);
    w.0
}

/// The flat `eq_ignore_pos` says what goast's says, for an edit of `src`.
fn check_eq(name: &str, src: &str, edited: &str) {
    let parse_flat = |s: &str| flat::parse_file(&FileSet::new(), name, s, Mode::PARSE_COMMENTS).0;
    let parse_boxed = |s: &str| {
        parser::parse_file_output(&FileSet::new(), name, s, Mode::PARSE_COMMENTS)
            .unwrap()
            .0
            .unwrap()
    };
    let flat = parse_flat(src).eq_ignore_pos(&parse_flat(edited));
    let boxed = parse_boxed(src).eq_ignore_pos(&parse_boxed(edited));
    assert_eq!(flat, boxed, "{name}: eq_ignore_pos differs for {edited:?}");
}

/// Edits of `src`: cosmetic ones (equal ignoring positions) and real ones.
fn check_edits(name: &str, src: &str) {
    check_eq(name, src, src);
    check_eq(name, src, &format!("\n\n// a comment\n{src}"));
    check_eq(name, src, &src.replacen("\n", "\n\n  ", 3));
    check_eq(name, src, &src.replacen("func ", "func  ", 1));
    check_eq(name, src, &format!("{src}\nvar zzz = 1\n"));
    check_eq(name, src, &src.replacen("(", "(_ ", 1));
}

#[test]
fn fixtures_match_goparser() {
    for (i, src) in FIXTURES.iter().enumerate() {
        let name = format!("fixture{i}.go");
        check(&name, src, Mode::PARSE_COMMENTS);
        check(&name, src, Mode::empty());
        check(&name, src, Mode::PARSE_COMMENTS | Mode::ALL_ERRORS);
        check_edits(&name, src);
    }
}

fn go_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            go_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "go") {
            out.push(path);
        }
    }
}

#[test]
fn corpus_matches_goparser() {
    let mut dirs = vec![Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/testdata")];
    if let Ok(extra) = std::env::var("FLAT_CORPUS") {
        dirs.extend(
            extra
                .split(':')
                .filter(|d| !d.is_empty())
                .map(PathBuf::from),
        );
    }
    let mut files = Vec::new();
    for dir in &dirs {
        go_files(dir, &mut files);
    }
    let mut checked = 0;
    for path in &files {
        // Go source is UTF-8; the flat parser takes a `str`.
        let Ok(src) = std::fs::read_to_string(path) else {
            continue;
        };
        let name = path.display().to_string();
        check(&name, &src, Mode::PARSE_COMMENTS);
        check_edits(&name, &src);
        checked += 1;
    }
    eprintln!("checked {checked} files");
}

#[test]
fn go128_elided_composite_literals_parse_cleanly() {
    let src = r#"package p

var API = api.Service[*Service]{
	Use: {logging},
	Routes: {
		"GET /users/{id}": {Expose: {"api"}, Tags: {"access": "public"}, Handle: api.Handler((*Service).Get)},
	},
	Groups: {
		"/admin": api.Sub((*Service).Admin, {
			Expose: {"admin"},
			Routes: {
				"DELETE /users/{id}": {Handle: api.NoResp((*Service).Delete)},
			},
		}),
	},
}

var typed api.Service[*Service] = {
	Routes: {},
}

func f(x Point) Point {
	var p Point = {1, 2}
	g({X: 1}, {1, 2})
	if x == ({1, 2}) {
		return {}
	}
	if x == p {
		return {3, 4}
	}
	return {X: 5}
}
"#;
    let fset = FileSet::new();
    let (ast, errors) = flat::parse_file(&fset, "go128.go", src, Mode::PARSE_COMMENTS);
    assert!(errors.is_empty(), "unexpected parse errors: {errors:?}");
    check("go128.go", src, Mode::PARSE_COMMENTS);
    let _ = ast;
}
