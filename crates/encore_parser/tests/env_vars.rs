//! Environment variable reads (ADR 0011): every read whose name the code
//! writes out, in each language, attributed to the service or frontend whose
//! root holds it — and nothing else: a computed name, a write, or a name that
//! only looks like the environment is not a read, and none is an error.

use encore_parser::env_vars::env_var_records;
use encore_parser::ir::{EnvVarOwner, EnvVarRecord};
use encore_parser::queries::{self, FileRole};
use encore_parser::{Database, FileInput, build_workspace, parse_app_with_usage};

/// The reads in an app of `files`, as `(name, line, at_build)`, after checking
/// that reading them reported nothing.
fn reads(files: Vec<FileInput>) -> Vec<(String, u32, bool)> {
    records(files)
        .into_iter()
        .map(|r| (r.name, r.location.line_start, r.at_build))
        .collect()
}

fn records(files: Vec<FileInput>) -> Vec<EnvVarRecord> {
    let mut db = Database::new();
    let ws = build_workspace(&mut db, files);
    let diagnostics = queries::diagnostics(&db, ws);
    assert!(diagnostics.is_empty(), "{diagnostics:#?}");
    env_var_records(&db, ws).clone()
}

fn read(name: &str, line: u32) -> (String, u32, bool) {
    (name.to_string(), line, false)
}

fn go_app(source: &str) -> Vec<FileInput> {
    vec![
        FileInput::new(
            "/app/go.mod",
            "module example.com/app\n\ngo 1.22\n",
            FileRole::GoMod,
        ),
        FileInput::encore_service(
            "/app/users/encore.service.json",
            r#"{"name":"users","lang":"go"}"#,
        ),
        FileInput::go("/app/users/users.go", source),
    ]
}

#[test]
fn go_reads_through_the_os_import() {
    let got = reads(go_app(
        r#"package users

import (
	"os"
	sys "os"
)

func config() {
	_ = os.Getenv("DATABASE_URL")
	if v, ok := sys.LookupEnv("FEATURE_X"); ok {
		_ = v
	}
	key := "COMPUTED"
	_ = os.Getenv(key)
	os.Setenv("WRITTEN", "1")
}
"#,
    ));
    assert_eq!(got, [read("DATABASE_URL", 9), read("FEATURE_X", 10)]);
}

#[test]
fn go_ignores_a_local_that_shadows_os() {
    let got = reads(go_app(
        r#"package users

import "os"

type env struct{}

func (env) Getenv(string) string { return "" }

func config() {
	_ = os.Getenv("REAL")
	os := env{}
	_ = os.Getenv("SHADOWED")
}
"#,
    ));
    assert_eq!(got, [read("REAL", 10)]);
}

fn ts_app(source: &str) -> Vec<FileInput> {
    vec![
        FileInput::encore_service(
            "/app/users/encore.service.json",
            r#"{"name":"users","lang":"typescript"}"#,
        ),
        FileInput::typescript("/app/users/users.ts", source),
    ]
}

#[test]
fn typescript_reads_every_environment_object() {
    let got = reads(ts_app(
        r#"import proc, { env } from "node:process";
const a = process.env.DATABASE_URL;
const b = process.env["API_KEY"];
const { PORT, LOG_LEVEL: level } = process.env;
const c = env.FROM_IMPORT;
const d = proc.env.FROM_DEFAULT;
const e = import.meta.env.VITE_URL;
const f = Bun.env.BUN_VAR;
const g = Deno.env.get("DENO_VAR");
const h = process.env?.OPTIONAL;
const i = ((process.env)).PARENTHESIZED;
"#,
    ));
    assert_eq!(
        got,
        [
            read("DATABASE_URL", 2),
            read("API_KEY", 3),
            read("PORT", 4),
            read("LOG_LEVEL", 4),
            read("FROM_IMPORT", 5),
            read("FROM_DEFAULT", 6),
            read("VITE_URL", 7),
            read("BUN_VAR", 8),
            // Deno's is the argument alone, not `get`.
            read("DENO_VAR", 9),
            read("OPTIONAL", 10),
            read("PARENTHESIZED", 11),
        ]
    );
}

#[test]
fn an_edit_that_only_renames_a_read_updates_the_records() {
    use salsa::Setter;

    let mut db = Database::new();
    let ws = build_workspace(&mut db, ts_app("const a = process.env.BEFORE;"));
    let names = |db: &Database| -> Vec<String> {
        env_var_records(db, ws)
            .iter()
            .map(|r| r.name.clone())
            .collect()
    };
    assert_eq!(names(&db), ["BEFORE"]);

    let file = ws.files(&db)[1];
    file.set_text(&mut db)
        .to("const a = process.env.AFTER;".to_string());
    assert_eq!(names(&db), ["AFTER"]);
}

#[test]
fn typescript_skips_writes_computed_names_and_shadowed_globals() {
    let got = reads(ts_app(
        r#"process.env.WRITTEN = "1";
delete process.env.DELETED;
delete (process.env.DELETED_IN_PARENTHESES);
const key = "COMPUTED";
const a = process.env[key];
function f(process: { env: Record<string, string> }) {
  return process.env.SHADOWED;
}
const b = process.env.READ;
"#,
    ));
    assert_eq!(got, [read("READ", 9)]);
}

/// A compound assignment reads the variable before it writes it.
#[test]
fn typescript_reads_what_a_compound_assignment_updates() {
    let got = reads(ts_app(
        r#"process.env.PATH_EXTRA += ":/opt/bin";
process.env.MODE ??= "dev";
process.env.SET = "1";
"#,
    ));
    assert_eq!(got, [read("PATH_EXTRA", 1), read("MODE", 2)]);
}

fn py_app(source: &str) -> Vec<FileInput> {
    vec![
        FileInput::encore_service(
            "/app/users/encore.service.json",
            r#"{"name":"users","lang":"python"}"#,
        ),
        FileInput::python("/app/users/main.py", source),
    ]
}

#[test]
fn python_reads_through_os() {
    let got = reads(py_app(
        r#"import os
from os import environ, getenv
import os as system

a = os.environ["DATABASE_URL"]
b = os.environ.get("API_KEY", "default")
c = os.getenv("PORT")
d = environ["FROM_IMPORT"]
e = getenv(key="BY_KEYWORD")
f = system.environ.get("ALIASED")
"#,
    ));
    assert_eq!(
        got,
        [
            read("DATABASE_URL", 5),
            read("API_KEY", 6),
            read("PORT", 7),
            read("FROM_IMPORT", 8),
            read("BY_KEYWORD", 9),
            read("ALIASED", 10),
        ]
    );
}

#[test]
fn python_skips_writes_computed_names_and_shadowed_names() {
    let got = reads(py_app(
        r#"import os

os.environ["WRITTEN"] = "1"
del os.environ["DELETED"]
key = "COMPUTED"
a = os.getenv(key)

def f(os):
    return os.getenv("SHADOWED")

b = os.getenv("READ")
"#,
    ));
    assert_eq!(got, [read("READ", 11)]);
}

/// An augmented assignment reads the variable before it stores to it.
#[test]
fn python_reads_what_an_augmented_assignment_updates() {
    let got = reads(py_app(
        r#"import os

os.environ["PATH_EXTRA"] += ":/opt/bin"
os.environ["SET"] = "1"
"#,
    ));
    assert_eq!(got, [read("PATH_EXTRA", 3)]);
}

/// A lambda's defaults and a comprehension's first iterable are evaluated
/// where they are written, before the names the lambda or comprehension binds
/// shadow anything; inside them, those names do.
#[test]
fn python_reads_where_a_lambda_or_comprehension_is_written() {
    let got = reads(py_app(
        r#"import os

f = lambda os=os.getenv("LAMBDA_DEFAULT"): os
xs = [os for os in os.getenv("FIRST_ITERABLE")]
g = lambda os: os.getenv("SHADOWED_IN_LAMBDA")
ys = [os.getenv("SHADOWED_IN_COMPREHENSION") for os in []]
"#,
    ));
    assert_eq!(got, [read("LAMBDA_DEFAULT", 3), read("FIRST_ITERABLE", 4)]);
}

fn rs_app(source: &str) -> Vec<FileInput> {
    vec![
        FileInput::encore_service(
            "/app/users/encore.service.json",
            r#"{"name":"users","lang":"rust"}"#,
        ),
        FileInput::rust("/app/users/src/lib.rs", source),
    ]
}

#[test]
fn rust_reads_at_run_and_at_build_time() {
    let got = reads(rs_app(
        r#"use std::env;

pub fn config() {
    let a = std::env::var("DATABASE_URL");
    let b = env::var_os("API_KEY");
    let c = ::std::env::var("ABSOLUTE");
    let d = env!("CARGO_PKG_VERSION");
    let e = option_env!("BUILD_SHA");
    let f = format!("{:?}", env::var("IN_A_MACRO"));
    let key = "COMPUTED";
    let g = env::var(key);
}

mod inner {
    pub fn read() {
        use std::env::var;
        let _ = var("LOCAL_USE");
    }
}
"#,
    ));
    assert_eq!(
        got,
        [
            read("DATABASE_URL", 4),
            read("API_KEY", 5),
            read("ABSOLUTE", 6),
            ("CARGO_PKG_VERSION".to_string(), 7, true),
            ("BUILD_SHA".to_string(), 8, true),
            read("IN_A_MACRO", 9),
            read("LOCAL_USE", 17),
        ]
    );
}

#[test]
fn rust_ignores_a_module_of_the_crates_own_named_env() {
    let got = reads(rs_app(
        r#"mod env {
    pub fn var(_: &str) -> String { String::new() }
}

pub fn config() {
    let _ = env::var("OWN_MODULE");
}
"#,
    ));
    assert_eq!(got, Vec::new());
}

/// A `macro_rules! env` of the file's own is that macro from where it is
/// defined: a use before it is still std's.
#[test]
fn rust_ignores_the_files_own_env_macro_after_its_definition() {
    let got = reads(rs_app(
        r#"pub fn before() {
    let _ = env!("BEFORE");
}

macro_rules! env {
    ($name:literal) => { "" };
}

pub fn after() {
    let _ = env!("OWN_MACRO");
    let _ = std::env!("STILL_STD");
}
"#,
    ));
    assert_eq!(
        got,
        [
            ("BEFORE".to_string(), 2, true),
            ("STILL_STD".to_string(), 11, true),
        ]
    );
}

/// A `macro_rules! env` in an inline module or a block is that scope's: past
/// it, `env!` is std's again, unless `#[macro_use]` lets the module's out.
#[test]
fn rust_scopes_an_env_macro_to_the_module_or_block_defining_it() {
    let got = reads(rs_app(
        r#"mod inner {
    macro_rules! env {
        ($name:literal) => { "" };
    }
    pub fn own() -> &'static str { env!("INNER_OWN") }
}

pub fn outer() {
    {
        macro_rules! env {
            ($name:literal) => { "" };
        }
        let _ = env!("BLOCK_OWN");
    }
    let _ = env!("OUTER");
}

#[macro_use]
mod exported {
    macro_rules! env {
        ($name:literal) => { "" };
    }
}

pub fn after_macro_use() {
    let _ = env!("EXPORTED_OWN");
}
"#,
    ));
    assert_eq!(got, [("OUTER".to_string(), 15, true)]);
}

#[test]
fn reads_belong_to_the_service_or_frontend_whose_root_holds_them() {
    let got: Vec<(EnvVarOwner, String)> = records(vec![
        FileInput::encore_service(
            "/app/users/encore.service.json",
            r#"{"name":"users","lang":"typescript"}"#,
        ),
        FileInput::typescript("/app/users/users.ts", "const a = process.env.SERVICE_VAR;"),
        FileInput::encore_frontend(
            "/app/web/encore.frontend.json",
            r#"{ "name": "web", "lang": "typescript" }"#,
        ),
        FileInput::typescript(
            "/app/web/src/main.ts",
            "const a = import.meta.env.VITE_API_URL;",
        ),
        FileInput::typescript(
            "/app/lib/config.ts",
            "export const a = process.env.SHARED_VAR;",
        ),
    ])
    .into_iter()
    .map(|r| (r.owner, r.name))
    .collect();
    // In workspace order: here, the order the files are given in.
    assert_eq!(
        got,
        [
            (
                EnvVarOwner::Service("users".to_string()),
                "SERVICE_VAR".to_string()
            ),
            (
                EnvVarOwner::Frontend("web".to_string()),
                "VITE_API_URL".to_string()
            ),
            (EnvVarOwner::Unowned, "SHARED_VAR".to_string()),
        ]
    );
}

#[test]
fn the_metadata_records_each_read_under_its_owner() {
    let parsed = parse_app_with_usage(vec![
        FileInput::encore_service(
            "/app/users/encore.service.json",
            r#"{"name":"users","lang":"typescript"}"#,
        ),
        FileInput::typescript(
            "/app/users/users.ts",
            "const a = process.env.PORT;\nconst b = process.env.PORT;\nconst c = process.env.HOST;",
        ),
        FileInput::encore_frontend(
            "/app/web/encore.frontend.json",
            r#"{ "name": "web", "lang": "typescript" }"#,
        ),
        FileInput::typescript("/app/web/main.ts", "const a = process.env.NEXT_PUBLIC_URL;"),
        FileInput::typescript("/app/lib/config.ts", "export const a = process.env.SHARED;"),
    ]);
    assert!(parsed.diagnostics.is_empty(), "{:#?}", parsed.diagnostics);
    let resources = parsed.to_proto().data.resources.unwrap();

    let names = |usages: &[encore_parser::metapb::EnvVarUsage]| -> Vec<(String, usize)> {
        usages
            .iter()
            .map(|u| (u.name.clone(), u.records.len()))
            .collect()
    };
    let service = resources.services["users"].def.as_ref().unwrap();
    let usage = service.resource_usage.as_ref().unwrap();
    assert_eq!(
        names(&usage.env_vars),
        [("PORT".to_string(), 2), ("HOST".to_string(), 1)]
    );
    assert!(
        usage.env_vars[0]
            .records
            .iter()
            .all(|r| r.recorded_at.is_some() && !r.at_build)
    );

    let frontend = resources.frontends["web"].def.as_ref().unwrap();
    assert_eq!(
        names(&frontend.env_vars),
        [("NEXT_PUBLIC_URL".to_string(), 1)]
    );

    assert_eq!(
        names(&resources.unowned_env_vars),
        [("SHARED".to_string(), 1)]
    );
}
