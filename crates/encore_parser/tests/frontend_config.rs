//! A static frontend as `encore.frontend.json` declares it: its `lang`, its
//! `build`, `dev` and `test` with their hooks, its build's `output` and
//! `exclude`, its `gateways`, and how its files are served (`not_found`,
//! `trailing_slash`, `redirects`, `rewrites`, `headers`,
//! `content_security_policy`, `files`). What the file used to take is
//! refused, naming what replaced it; unknown keys are refused everywhere.

use std::collections::BTreeMap;

use encore_parser::frontend::parse_config;
use encore_parser::ir::{
    BuildConfig, BuildHook, Condition, ConditionOn, ConditionTest, ContentSecurityPolicy,
    CustomCmd, FileRule, Frontend, GoRun, GoTest, Hooks, NotFound, PythonRun, PythonTest, Redirect,
    Rewrite, RewriteDst, RunConfig, RustRun, RustTest, ScriptBuild, ScriptRun, ScriptTest,
    ServiceLang, TestConfig, TrailingSlash,
};

const PATH: &str = "web/encore.frontend.json";

/// The frontend `web` in `lang`, with `members` (JSON members, without a
/// trailing comma; may be empty) beside its name and language.
fn parse(lang: &str, members: &str) -> Result<Frontend, String> {
    let sep = if members.trim().is_empty() { "" } else { "," };
    parse_config(
        &format!(r#"{{ "name": "web", "lang": "{lang}"{sep} {members} }}"#),
        PATH,
    )
}

fn ok(lang: &str, members: &str) -> Frontend {
    parse(lang, members).unwrap_or_else(|e| panic!("{lang} {members}: {e}"))
}

fn err(lang: &str, members: &str) -> String {
    match parse(lang, members) {
        Ok(fe) => panic!("{lang} {members}: expected an error, got {fe:#?}"),
        Err(e) => e,
    }
}

/// A TypeScript frontend with `members`.
fn ts(members: &str) -> Frontend {
    ok("typescript", members)
}

/// That a TypeScript frontend with `members` is refused with a message
/// containing each of `says`.
fn refused(members: &str, says: &[&str]) {
    let e = err("typescript", members);
    for s in says {
        assert!(e.contains(s), "{members}:\n  {e}\n  lacks {s:?}");
    }
}

fn cmd(argv: &[&str]) -> CustomCmd {
    CustomCmd {
        cmd: argv.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    }
}

fn hook(command: &str, env: &[(&str, &str)]) -> BuildHook {
    BuildHook {
        command: command.to_string(),
        env: env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
    }
}

fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

// --- lang and the phases ---------------------------------------------------

#[test]
fn lang_is_required() {
    let e = parse_config(r#"{ "name": "web" }"#, PATH).unwrap_err();
    assert!(e.contains("must set \"lang\""), "{e}");
    assert!(e.contains("\"lang\": \"typescript\""), "{e}");
    let e = parse_config(r#"{ "name": "web", "lang": "cobol" }"#, PATH).unwrap_err();
    assert!(e.contains("unknown variant `cobol`"), "{e}");
}

#[test]
fn a_typescript_frontend_defaults_to_its_package_scripts() {
    let fe = ts("");
    assert_eq!(fe.name, "web");
    assert_eq!(fe.lang, ServiceLang::TypeScript);
    assert_eq!(fe.root_dir, "web");
    assert_eq!(fe.build, BuildConfig::Script(ScriptBuild::default()));
    assert_eq!(fe.run, RunConfig::Script(ScriptRun::default()));
    // The `test` script, which the daemon skips if package.json has none.
    assert_eq!(fe.test, TestConfig::Script(ScriptTest::default()));
    assert_eq!(fe.output, "dist");
    assert!(fe.exclude.is_empty());
    assert!(fe.build_hooks.is_empty() && fe.dev_hooks.is_empty() && fe.test_hooks.is_empty());
    assert!(fe.gateways.is_empty());
    assert!(fe.serving.is_default());
}

#[test]
fn a_typescript_frontend_names_its_scripts_or_gives_commands() {
    let fe = ts(
        r#""build": { "script": "compile" }, "dev": { "script": "start" },
                 "test": { "script": "check" }"#,
    );
    assert_eq!(
        fe.build,
        BuildConfig::Script(ScriptBuild {
            script: "compile".into(),
            install: None,
        })
    );
    assert_eq!(
        fe.run,
        RunConfig::Script(ScriptRun {
            script: "start".into(),
            build: None,
        })
    );
    assert_eq!(
        fe.test,
        TestConfig::Script(ScriptTest {
            script: "check".into()
        })
    );

    let fe = ts(
        r#""build": { "cmd": ["vite", "build"] }, "dev": { "cmd": ["vite"] },
                 "test": { "cmd": ["vitest", "run"] }"#,
    );
    assert_eq!(fe.build, BuildConfig::Custom(cmd(&["vite", "build"])));
    assert_eq!(fe.run, RunConfig::Custom(cmd(&["vite"])));
    assert_eq!(fe.test, TestConfig::Custom(cmd(&["vitest", "run"])));

    for (members, says) in [
        (
            r#""build": { "script": "b", "cmd": ["x"] }"#,
            "\"build\" takes \"script\" or \"cmd\", not both",
        ),
        (
            r#""dev": { "script": "d", "cmd": ["x"] }"#,
            "\"dev\" takes \"script\" or \"cmd\", not both",
        ),
        (
            r#""test": { "script": "t", "cmd": ["x"] }"#,
            "\"test\" takes \"cmd\" or \"script\", not both",
        ),
        (
            r#""build": { "cmd": [] }"#,
            "\"build\".\"cmd\" must be a command",
        ),
        (
            r#""build": { "script": "" }"#,
            "\"build\".\"script\" must be a non-empty string",
        ),
        (r#""build": "vite build""#, "\"build\" must be an object"),
        (r#""dev": ["vite"]"#, "\"dev\" must be an object"),
    ] {
        refused(members, &[says]);
    }
}

#[test]
fn a_typescript_build_installs_as_it_says() {
    let install = |members: &str| match ts(members).build {
        BuildConfig::Script(ScriptBuild { install, .. }) => install,
        other => panic!("{members}: {other:?}"),
    };
    assert_eq!(install(r#""build": {}"#), None);
    assert_eq!(install(r#""build": { "install": false }"#), Some(vec![]));
    assert_eq!(
        install(
            r#""build": { "script": "b", "install": ["pnpm", "install", "--frozen-lockfile"] }"#
        ),
        Some(vec![
            "pnpm".to_string(),
            "install".to_string(),
            "--frozen-lockfile".to_string()
        ])
    );
    refused(
        r#""build": { "install": [] }"#,
        &["\"build\".\"install\": []", "give false"],
    );
    refused(r#""build": { "install": true }"#, &["true is not valid"]);
    refused(
        r#""build": { "cmd": ["make"], "install": false }"#,
        &["\"build\".\"install\" is only supported for script builds"],
    );
}

#[test]
fn a_frontend_in_another_language_must_give_its_build_a_command() {
    for lang in ["go", "rust", "python"] {
        for members in ["", r#""build": {}"#, r#""build": { "output": "public" }"#] {
            let e = err(lang, members);
            assert!(
                e.contains(&format!("a {lang} frontend's \"build\" must set \"cmd\"")),
                "{lang} {members}: {e}"
            );
        }
        let fe = ok(lang, r#""build": { "cmd": ["make", "site"] }"#);
        assert_eq!(fe.lang.as_str(), lang);
        assert_eq!(fe.build, BuildConfig::Custom(cmd(&["make", "site"])));
        assert_eq!(fe.output, "dist");
        // A package script is a typescript frontend's.
        for key in ["script", "install"] {
            let e = err(
                lang,
                &format!(r#""build": {{ "cmd": ["make"], "{key}": false }}"#),
            );
            assert!(
                e.contains(&format!(
                    "\"build\".\"{key}\" is only supported for TypeScript frontends"
                )),
                "{lang} {key}: {e}"
            );
        }
    }
}

#[test]
fn a_frontend_in_another_language_runs_and_tests_with_its_languages_defaults() {
    let build = r#""build": { "cmd": ["make"] }"#;
    let fe = ok("go", build);
    assert_eq!(
        fe.run,
        RunConfig::Go(GoRun {
            package: ".".into()
        })
    );
    assert_eq!(
        fe.test,
        TestConfig::Go(GoTest {
            packages: vec!["./...".into()]
        })
    );
    let fe = ok("rust", build);
    assert_eq!(fe.run, RunConfig::Rust(RustRun { bin: None }));
    assert_eq!(fe.test, TestConfig::Rust(RustTest::default()));
    let fe = ok("python", build);
    assert_eq!(fe.run, RunConfig::Python(PythonRun { entry: None }));
    assert_eq!(fe.test, TestConfig::Python(PythonTest::default()));

    for lang in ["go", "rust", "python"] {
        let fe = ok(
            lang,
            &format!(
                r#"{build}, "dev": {{ "cmd": ["hugo", "server"] }}, "test": {{ "cmd": ["make", "test"] }}"#
            ),
        );
        assert_eq!(fe.run, RunConfig::Custom(cmd(&["hugo", "server"])));
        assert_eq!(fe.test, TestConfig::Custom(cmd(&["make", "test"])));
        // A package script is a typescript frontend's.
        let e = err(lang, &format!(r#"{build}, "dev": {{ "script": "dev" }}"#));
        assert!(
            e.contains("unknown key \"script\" in \"dev\""),
            "{lang}: {e}"
        );
        let e = err(lang, &format!(r#"{build}, "test": {{ "script": "test" }}"#));
        assert!(
            e.contains("unknown key \"script\" in \"test\""),
            "{lang}: {e}"
        );
    }
}

#[test]
fn a_go_frontend_tests_its_packages() {
    let build = r#""build": { "cmd": ["make"] }"#;
    let fe = ok(
        "go",
        &format!(r#"{build}, "test": {{ "packages": ["./site/..."] }}"#),
    );
    assert_eq!(
        fe.test,
        TestConfig::Go(GoTest {
            packages: vec!["./site/...".into()]
        })
    );
    let e = err("go", &format!(r#"{build}, "test": {{ "packages": [] }}"#));
    assert!(e.contains("must not be empty"), "{e}");
    let e = err(
        "go",
        &format!(r#"{build}, "test": {{ "packages": ["./..."], "cmd": ["x"] }}"#),
    );
    assert!(e.contains("takes \"cmd\" or \"packages\", not both"), "{e}");
    // `packages` is Go's.
    let e = err("typescript", r#""test": { "packages": ["./..."] }"#);
    assert!(e.contains("unknown key \"packages\" in \"test\""), "{e}");
}

#[test]
fn each_phase_has_before_and_after_hooks() {
    let fe = ts(r#""build": { "before": "npm run codegen",
                              "after": { "command": "gzip -rk dist", "env": { "LEVEL": "9" } } },
                   "dev": { "before": "docker compose up -d", "after": "echo bye" },
                   "test": { "before": { "command": "make fixtures" } }"#);
    assert_eq!(fe.build, BuildConfig::Script(ScriptBuild::default()));
    assert_eq!(fe.build_hooks.prebuild, Some(hook("npm run codegen", &[])));
    assert_eq!(
        fe.build_hooks.postbuild,
        Some(hook("gzip -rk dist", &[("LEVEL", "9")]))
    );
    assert_eq!(
        fe.dev_hooks,
        Hooks {
            before: Some(hook("docker compose up -d", &[])),
            after: Some(hook("echo bye", &[])),
        }
    );
    assert_eq!(
        fe.test_hooks,
        Hooks {
            before: Some(hook("make fixtures", &[])),
            after: None,
        }
    );
    // In any language.
    let fe = ok(
        "go",
        r#""build": { "cmd": ["make"], "before": "go generate ./..." }, "dev": { "after": "true" }"#,
    );
    assert_eq!(
        fe.build_hooks.prebuild,
        Some(hook("go generate ./...", &[]))
    );
    assert_eq!(fe.dev_hooks.after, Some(hook("true", &[])));

    for (members, says) in [
        (
            r#""build": { "before": "" }"#,
            "\"build\".\"before\" must not be empty",
        ),
        (
            r#""dev": { "after": 3 }"#,
            "\"dev\".\"after\" must be a shell command",
        ),
        (
            r#""test": { "before": { "command": "x", "shell": "bash" } }"#,
            "unknown field `shell`",
        ),
        (
            r#""build": { "after": { "command": "x", "env": { "ENCORE_X": "1" } } }"#,
            "Encore sets its own variables",
        ),
    ] {
        refused(members, &[says]);
    }
}

#[test]
fn the_build_output_is_a_directory_under_the_root() {
    assert_eq!(ts(r#""build": { "output": "build" }"#).output, "build");
    let fe = ts(r#""build": { "cmd": ["make"], "output": "out/site" }"#);
    assert_eq!(fe.output, "out/site");
    assert_eq!(fe.build, BuildConfig::Custom(cmd(&["make"])));
    for output in [
        r#""""#,
        r#""/srv/www""#,
        r#""../dist""#,
        r#""a/../../b""#,
        r#"".""#,
        "3",
    ] {
        refused(
            &format!(r#""build": {{ "output": {output} }}"#),
            &["\"build\".\"output\""],
        );
    }
}

#[test]
fn the_build_excludes_files_by_glob() {
    let fe = ts(
        r#""build": { "exclude": ["/**/*.map", "/drafts/**", "!/drafts/index.html",
                                          "/[slug].txt"] }"#,
    );
    assert_eq!(
        fe.exclude,
        [
            "/**/*.map",
            "/drafts/**",
            "!/drafts/index.html",
            "/[slug].txt"
        ]
    );
    for (glob, says) in [
        ("*.map", "must start with \"/\""),
        ("!*.map", "must start with \"/\""),
        ("/", "matches no file"),
        ("/a//b", "empty segment"),
        ("/assets/", "empty segment"),
        ("/a/../b", "\"..\" segment"),
        ("/./a", "\".\" segment"),
        ("/assets**", "puts \"**\" in the segment"),
        ("/**.map", "puts \"**\" in the segment"),
    ] {
        let e = err(
            "typescript",
            &format!(r#""build": {{ "exclude": ["/ok", "{glob}"] }}"#),
        );
        assert!(e.contains("\"build\".\"exclude\"[1]"), "{glob}: {e}");
        assert!(e.contains(says), "{glob}: {e}");
    }
    refused(
        r#""build": { "exclude": "/**/*.map" }"#,
        &["\"build\".\"exclude\" must be a list of strings"],
    );
}

#[test]
fn gateways_are_sorted_and_distinct() {
    assert_eq!(ts(r#""gateways": ["b", "a"]"#).gateways, ["a", "b"]);
    assert!(ts(r#""gateways": []"#).gateways.is_empty());
    refused(r#""gateways": ["api", "api"]"#, &["more than once"]);
    refused(r#""gateways": [""]"#, &["empty gateway name"]);
    refused(r#""gateways": "api""#, &["\"gateways\" must be a list"]);
}

#[test]
fn tags_are_read() {
    let fe = ts(r#""tags": { "audience": "public" }"#);
    assert_eq!(fe.tags.get("audience").map(String::as_str), Some("public"));
}

// --- serving ---------------------------------------------------------------

#[test]
fn not_found_takes_a_file_or_an_object() {
    // A file of the output, as a not-found page.
    assert_eq!(
        ts(r#""not_found": "404.html""#).serving.not_found,
        Some(NotFound {
            file: "404.html".into(),
            status: 404,
            exclude: None,
        })
    );
    // An object defaults to a single-page app's fallback.
    assert_eq!(
        ts(r#""not_found": {}"#).serving.not_found,
        Some(NotFound {
            file: "index.html".into(),
            status: 200,
            exclude: None,
        })
    );
    // Another file is a not-found page unless it says.
    assert_eq!(
        ts(r#""not_found": { "file": "errors/missing.html" }"#)
            .serving
            .not_found
            .unwrap()
            .status,
        404
    );
    assert_eq!(
        ts(r#""not_found": { "file": "gone.html", "status": 410, "exclude": ["/api/**", "/robots.txt"] }"#)
            .serving
            .not_found,
        Some(NotFound {
            file: "gone.html".into(),
            status: 410,
            exclude: Some(vec!["/api/**".into(), "/robots.txt".into()]),
        })
    );
    assert_eq!(
        ts(r#""not_found": { "exclude": [] }"#)
            .serving
            .not_found
            .unwrap()
            .exclude,
        Some(vec![])
    );

    for (members, says) in [
        (
            r#""not_found": "/404.html""#,
            "\"not_found\" \"/404.html\" must be a file",
        ),
        (r#""not_found": "../404.html""#, "no \"..\""),
        (
            r#""not_found": "a//b.html""#,
            "must be a file of the output",
        ),
        (r#""not_found": """#, "must be a file of the output"),
        (
            r#""not_found": 404"#,
            "\"not_found\" must be a file of the output",
        ),
        (
            r#""not_found": { "file": "/x.html" }"#,
            "\"not_found\".\"file\"",
        ),
        (
            r#""not_found": { "file": 3 }"#,
            "\"not_found\".\"file\" must be a string",
        ),
        (
            r#""not_found": { "status": 301 }"#,
            "\"not_found\".\"status\" must be 200, 404 or 410; found 301",
        ),
        (
            r#""not_found": { "status": "404" }"#,
            "must be 200, 404 or 410",
        ),
        (
            r#""not_found": { "exclude": ["/api/*"] }"#,
            "\"not_found\".\"exclude\"[0] \"/api/*\" must be a path",
        ),
        (
            r#""not_found": { "exclude": ["api/**"] }"#,
            "must be a path",
        ),
        (r#""not_found": { "exclude": ["/**"] }"#, "must be a path"),
        (
            r#""not_found": { "fallback": "index.html" }"#,
            "unknown key \"fallback\" in \"not_found\"",
        ),
    ] {
        refused(members, &[says]);
    }
}

#[test]
fn trailing_slash_is_one_of_three() {
    assert_eq!(ts("").serving.trailing_slash, TrailingSlash::Auto);
    for (value, want) in [
        ("auto", TrailingSlash::Auto),
        ("always", TrailingSlash::Always),
        ("never", TrailingSlash::Never),
    ] {
        assert_eq!(
            ts(&format!(r#""trailing_slash": "{value}""#))
                .serving
                .trailing_slash,
            want
        );
    }
    refused(
        r#""trailing_slash": true"#,
        &["\"trailing_slash\" must be \"auto\", \"always\" or \"never\""],
    );
}

#[test]
fn redirects_send_matching_paths_elsewhere() {
    let fe = ts(r#""redirects": [
        { "src": "/blog/{slug}", "dst": "/posts/{slug}" },
        { "src": "/docs/{*rest}", "dst": "https://docs.example.com/{rest}", "status": 302 },
        { "src": "/", "dst": "/{lang}/",
          "when": [{ "header": "Accept-Language", "matches": "(?<lang>[a-z]{2}).*" }],
          "unless": [{ "cookie": "lang" }, { "query": "stay", "value": "1" }] }
    ]"#);
    assert_eq!(
        fe.serving.redirects,
        [
            Redirect {
                src: "/blog/{slug}".into(),
                dst: "/posts/{slug}".into(),
                status: 308,
                when: vec![],
                unless: vec![],
            },
            Redirect {
                src: "/docs/{*rest}".into(),
                dst: "https://docs.example.com/{rest}".into(),
                status: 302,
                when: vec![],
                unless: vec![],
            },
            Redirect {
                src: "/".into(),
                dst: "/{lang}/".into(),
                status: 308,
                when: vec![Condition {
                    on: ConditionOn::Header,
                    name: "Accept-Language".into(),
                    test: ConditionTest::Matches("(?<lang>[a-z]{2}).*".into()),
                }],
                unless: vec![
                    Condition {
                        on: ConditionOn::Cookie,
                        name: "lang".into(),
                        test: ConditionTest::Present,
                    },
                    Condition {
                        on: ConditionOn::Query,
                        name: "stay".into(),
                        test: ConditionTest::Value("1".into()),
                    },
                ],
            },
        ]
    );
    // Every redirect status.
    for status in [301, 302, 307, 308] {
        let fe = ts(&format!(
            r#""redirects": [{{ "src": "/a", "dst": "/b", "status": {status} }}]"#
        ));
        assert_eq!(fe.serving.redirects[0].status, status);
    }
    // To itself, but only under a condition.
    ts(r#""redirects": [{ "src": "/a", "dst": "/a", "when": [{ "query": "x" }] }]"#);
}

#[test]
fn a_redirect_is_checked() {
    for (redirect, says) in [
        (r#"{ "dst": "/b" }"#, "\"redirects\"[0] must set \"src\""),
        (r#"{ "src": "/a" }"#, "\"redirects\"[0] must set \"dst\""),
        (
            r#"{ "src": "a", "dst": "/b" }"#,
            "\"redirects\"[0].\"src\" \"a\" must be a path template",
        ),
        (
            r#"{ "src": "/a-{id}", "dst": "/b" }"#,
            "not a whole segment",
        ),
        (
            r#"{ "src": "/{*rest}/x", "dst": "/b" }"#,
            "not its last segment",
        ),
        (
            r#"{ "src": "/{id}/{id}", "dst": "/b" }"#,
            "binds the parameter \"id\" twice",
        ),
        (
            r#"{ "src": "/a", "dst": "b" }"#,
            "\"redirects\"[0].\"dst\" \"b\" must be a path starting with \"/\"",
        ),
        (
            r#"{ "src": "/a", "dst": "//evil.example" }"#,
            "must be a path",
        ),
        (
            r#"{ "src": "/a", "dst": "https://" }"#,
            "absolute http(s) URL",
        ),
        (r#"{ "src": "/a", "dst": "ftp://x/y" }"#, "must be a path"),
        (
            r#"{ "src": "/a", "dst": "/b c" }"#,
            "must not contain whitespace",
        ),
        (
            r#"{ "src": "/a/{id}", "dst": "/b/{slug}" }"#,
            "\"redirects\"[0].\"dst\" \"/b/{slug}\" uses {slug}, which neither its \"src\" nor a named group of its \"when\" binds",
        ),
        (
            r#"{ "src": "/a/{*rest}", "dst": "/b/{*rest}" }"#,
            "writes {*rest}: a parameter is used as {rest}",
        ),
        (
            r#"{ "src": "/a", "dst": "/b/{" }"#,
            "has a \"{\" with no \"}\"",
        ),
        (
            r#"{ "src": "/a", "dst": "/b/}" }"#,
            "has a \"}\" with no \"{\"",
        ),
        // An `unless` binds nothing: it matched no request a redirect sends.
        (
            r#"{ "src": "/", "dst": "/{lang}", "unless": [{ "header": "x", "matches": "(?<lang>.*)" }] }"#,
            "uses {lang}, which neither",
        ),
        (
            r#"{ "src": "/{lang}", "dst": "/{lang}", "when": [{ "header": "x", "matches": "(?<lang>.*)" }] }"#,
            "binds \"lang\" in both its \"src\" and a \"when\" pattern",
        ),
        (
            r#"{ "src": "/", "dst": "/{a}", "when": [{ "header": "x", "matches": "(?<a>.*)" }, { "cookie": "y", "matches": "(?<a>.*)" }] }"#,
            "\"redirects\"[0].\"when\" binds the group \"a\" twice",
        ),
        (
            r#"{ "src": "/a", "dst": "/a" }"#,
            "redirects \"/a\" to itself",
        ),
        (
            r#"{ "src": "/a", "dst": "/b", "status": 303 }"#,
            "\"redirects\"[0].\"status\" must be 301, 302, 307 or 308; found 303",
        ),
        (
            r#"{ "src": "/a", "dst": "/b", "permanent": true }"#,
            "unknown key \"permanent\" in \"redirects\"[0]",
        ),
        (r#""/a""#, "\"redirects\"[0] must be an object"),
    ] {
        refused(&format!(r#""redirects": [{redirect}]"#), &[says]);
    }
    refused(r#""redirects": {}"#, &["\"redirects\" must be a list"]);
    // The position is the entry's.
    refused(
        r#""redirects": [{ "src": "/a", "dst": "/b" }, { "src": "/c", "dst": "c" }]"#,
        &["\"redirects\"[1].\"dst\""],
    );
}

#[test]
fn a_condition_reads_one_thing_and_tests_it_one_way() {
    for (condition, says) in [
        (
            r#"{ "value": "1" }"#,
            "\"redirects\"[0].\"when\"[0] must specify a \"header\", \"cookie\", or \"query\" parameter",
        ),
        (
            r#"{ "header": "a", "cookie": "b" }"#,
            "must specify only one of \"header\", \"cookie\", or \"query\"",
        ),
        (
            r#"{ "header": "a", "value": "1", "matches": "1" }"#,
            "takes \"value\" or \"matches\", not both",
        ),
        (
            r#"{ "header": "a b" }"#,
            "\"redirects\"[0].\"when\"[0].\"header\" \"a b\" is not a valid header name",
        ),
        (r#"{ "cookie": "a;b" }"#, "is not a valid cookie name"),
        (r#"{ "query": "" }"#, "\"query\" must be a non-empty string"),
        (
            r#"{ "header": "a", "value": 1 }"#,
            "\"value\" must be a string",
        ),
        (
            r#"{ "header": "a", "matches": "(" }"#,
            "\"redirects\"[0].\"when\"[0].\"matches\" \"(\" is not a regular expression",
        ),
        (
            r#"{ "header": "a", "equals": "1" }"#,
            "unknown key \"equals\" in \"redirects\"[0].\"when\"[0]",
        ),
    ] {
        refused(
            &format!(r#""redirects": [{{ "src": "/a", "dst": "/b", "when": [{condition}] }}]"#),
            &[says],
        );
    }
    refused(
        r#""redirects": [{ "src": "/a", "dst": "/b", "when": { "header": "a" } }]"#,
        &["\"redirects\"[0].\"when\" must be a list"],
    );
    // A query parameter's name is any string.
    ts(r#""rewrites": [{ "src": "/a", "dst": "/b.html", "when": [{ "query": "a b[]" }] }]"#);
}

#[test]
fn rewrites_serve_a_file_or_a_gateway() {
    let fe = ts(r#""gateways": ["api"], "rewrites": [
        { "src": "/app/{*rest}", "dst": "/app.html" },
        { "src": "/u/{id}", "dst": "/users/{id}.html", "when": [{ "cookie": "beta" }] },
        { "src": "/api/{*rest}", "dst": { "gateway": "api" } },
        { "src": "/v1/{*rest}", "dst": { "gateway": "api", "path": "/{rest}" } }
    ]"#);
    assert_eq!(
        fe.serving.rewrites,
        [
            Rewrite {
                src: "/app/{*rest}".into(),
                dst: RewriteDst::File("/app.html".into()),
                when: vec![],
                unless: vec![],
            },
            Rewrite {
                src: "/u/{id}".into(),
                dst: RewriteDst::File("/users/{id}.html".into()),
                when: vec![Condition {
                    on: ConditionOn::Cookie,
                    name: "beta".into(),
                    test: ConditionTest::Present,
                }],
                unless: vec![],
            },
            Rewrite {
                src: "/api/{*rest}".into(),
                dst: RewriteDst::Gateway {
                    gateway: "api".into(),
                    path: None,
                },
                when: vec![],
                unless: vec![],
            },
            Rewrite {
                src: "/v1/{*rest}".into(),
                dst: RewriteDst::Gateway {
                    gateway: "api".into(),
                    path: Some("/{rest}".into()),
                },
                when: vec![],
                unless: vec![],
            },
        ]
    );
}

#[test]
fn a_rewrite_is_checked() {
    for (rewrite, says) in [
        (r#"{ "src": "/a" }"#, "\"rewrites\"[0] must set \"dst\""),
        (
            r#"{ "src": "/a", "dst": "a.html" }"#,
            "\"rewrites\"[0].\"dst\" \"a.html\" must be a path starting with \"/\"",
        ),
        (
            r#"{ "src": "/a", "dst": "/a.html?x=1" }"#,
            "without a query",
        ),
        (r#"{ "src": "/a", "dst": "/../a.html" }"#, "\"..\" segment"),
        (
            r#"{ "src": "/a/{id}", "dst": "/{slug}.html" }"#,
            "\"rewrites\"[0].\"dst\" \"/{slug}.html\" uses {slug}, which its \"src\" doesn't bind",
        ),
        // A rewrite's conditions bind nothing.
        (
            r#"{ "src": "/", "dst": "/{lang}.html", "when": [{ "header": "x", "matches": "(?<lang>.*)" }] }"#,
            "uses {lang}, which its \"src\" doesn't bind",
        ),
        (
            r#"{ "src": "/api/{*rest}", "dst": { "gateway": "admin" } }"#,
            "\"rewrites\"[0].\"dst\".\"gateway\" \"admin\" is not one of the frontend's \"gateways\" (it lists \"api\")",
        ),
        (
            r#"{ "src": "/api/{*rest}", "dst": { "gateway": "api", "path": "{rest}" } }"#,
            "\"rewrites\"[0].\"dst\".\"path\" \"{rest}\" must be a path",
        ),
        (
            r#"{ "src": "/api/{*rest}", "dst": { "gateway": "api", "path": "/{other}" } }"#,
            "\"rewrites\"[0].\"dst\".\"path\" \"/{other}\" uses {other}",
        ),
        (
            r#"{ "src": "/api/{*rest}", "dst": { "gateway": "api", "prefix": "/" } }"#,
            "unknown key \"prefix\" in \"rewrites\"[0].\"dst\"",
        ),
        (
            r#"{ "src": "/api", "dst": { "path": "/x" } }"#,
            "must set \"gateway\"",
        ),
        (
            r#"{ "src": "/api", "dst": 3 }"#,
            "\"rewrites\"[0].\"dst\" must be a file",
        ),
        (
            r#"{ "src": "/api", "dst": "/x.html", "status": 200 }"#,
            "unknown key \"status\" in \"rewrites\"[0]",
        ),
    ] {
        refused(
            &format!(r#""gateways": ["api"], "rewrites": [{rewrite}]"#),
            &[says],
        );
    }
    // With no `gateways`, a rewrite reaches none.
    refused(
        r#""rewrites": [{ "src": "/api/{*rest}", "dst": { "gateway": "api" } }]"#,
        &["is not one of the frontend's \"gateways\" (it lists none)"],
    );
}

#[test]
fn headers_are_added_to_every_response() {
    let fe = ts(
        r#""headers": { "X-Frame-Options": "DENY", "Strict-Transport-Security": "max-age=63072000",
                                "Content-Security-Policy": "default-src 'self'", "X-Empty": "" }"#,
    );
    assert_eq!(
        fe.serving.headers,
        map(&[
            ("X-Frame-Options", "DENY"),
            ("Strict-Transport-Security", "max-age=63072000"),
            ("Content-Security-Policy", "default-src 'self'"),
            ("X-Empty", ""),
        ])
    );
    for name in [
        "Connection",
        "content-length",
        "Keep-Alive",
        "LOCATION",
        "Set-Cookie",
        "te",
        "Trailer",
        "Transfer-Encoding",
        "upgrade",
    ] {
        let e = err("typescript", &format!(r#""headers": {{ "{name}": "x" }}"#));
        assert!(
            e.contains(&format!("\"headers\" can't set {name}")),
            "{name}: {e}"
        );
    }
    refused(r#""headers": { "Location": "/x" }"#, &["use \"redirects\""]);
    for (members, says) in [
        (
            r#""headers": { "X A": "1" }"#,
            "\"headers\" has invalid header name \"X A\"",
        ),
        (r#""headers": { "": "1" }"#, "invalid header name"),
        (
            r#""headers": { "X-A": "1", "x-a": "2" }"#,
            "\"headers\" sets duplicate headers \"X-A\" and \"x-a\"",
        ),
        (
            r#""headers": { "X-A": 1 }"#,
            "\"headers\".\"X-A\" must be a string",
        ),
        (
            r#""headers": { "X-A": "a\nb" }"#,
            "must not contain control characters",
        ),
        (r#""headers": ["X-A"]"#, "\"headers\" must be an object"),
    ] {
        refused(members, &[says]);
    }
}

#[test]
fn the_structured_policy_is_the_only_one() {
    let csp = r#""content_security_policy": { "directives": { "default-src": ["'self'"] } }"#;
    for name in [
        "Content-Security-Policy",
        "content-security-policy",
        "Content-Security-Policy-Report-Only",
    ] {
        let e = err(
            "typescript",
            &format!(r#"{csp}, "headers": {{ "{name}": "x" }}"#),
        );
        assert!(
            e.contains(&format!(
                "\"headers\" cannot set {name} when \"content_security_policy\" is configured"
            )),
            "{name}: {e}"
        );
        let e = err(
            "typescript",
            &format!(
                r#"{csp}, "files": [{{ "match": "/*.html", "headers": {{ "{name}": "x" }} }}]"#
            ),
        );
        assert!(
            e.contains("\"files\"[0].\"headers\" cannot set"),
            "{name}: {e}"
        );
    }
}

#[test]
fn a_content_security_policy_is_checked() {
    let fe = ts(r#""gateways": ["api", "auth"], "content_security_policy": {
        "directives": {
            "default-src": ["'self'"],
            "connect-src": ["'self'", "encore://gateways", "https://sentry.io"],
            "form-action": ["encore://gateways/auth"],
            "script-src": ["'self'", "'sha256-abc='", "'strict-dynamic'"],
            "img-src": ["'self'", "data:"],
            "object-src": ["'none'"],
            "upgrade-insecure-requests": [],
            "report-to": ["csp"]
        },
        "report_only": true
    }"#);
    let csp = fe.serving.content_security_policy.unwrap();
    assert!(csp.report_only);
    assert_eq!(
        csp.directives["connect-src"],
        ["'self'", "encore://gateways", "https://sentry.io"]
    );
    assert_eq!(csp.directives.len(), 8);
    // Enforced unless it says.
    let fe = ts(r#""content_security_policy": { "directives": { "default-src": ["'self'"] } }"#);
    assert_eq!(
        fe.serving.content_security_policy,
        Some(ContentSecurityPolicy {
            directives: [("default-src".to_string(), vec!["'self'".to_string()])]
                .into_iter()
                .collect(),
            report_only: false,
        })
    );

    let at = "\"content_security_policy\".\"directives\"";
    for (directives, says) in [
        (
            r#"{ "script_src": ["'self'"] }"#,
            format!(
                "{at} has unknown Content-Security-Policy directive \"script_src\" (did you mean \"script-src\"?)"
            ),
        ),
        (
            r#"{ "Script-Src": ["'self'"] }"#,
            "(did you mean \"script-src\"?)".to_string(),
        ),
        (
            r#"{ "plugin-types": [] }"#,
            "unknown Content-Security-Policy directive".to_string(),
        ),
        (
            r#"{ "default-src": ["self"] }"#,
            format!(
                "{at}.\"default-src\" lists \"self\" unquoted, which is a host of that name: write the keyword quoted, \"'self'\""
            ),
        ),
        (
            r#"{ "script-src": ["Unsafe-Inline"] }"#,
            "write the keyword quoted, \"'unsafe-inline'\"".to_string(),
        ),
        (
            r#"{ "script-src": ["wasm-unsafe-eval"] }"#,
            "\"'wasm-unsafe-eval'\"".to_string(),
        ),
        (r#"{ "default-src": ["none"] }"#, "\"'none'\"".to_string()),
        (
            r#"{ "default-src": ["'self' https://a.example"] }"#,
            "lists invalid source".to_string(),
        ),
        (
            r#"{ "default-src": [""] }"#,
            "lists invalid source".to_string(),
        ),
        (
            r#"{ "default-src": "'self'" }"#,
            "must be a list of strings".to_string(),
        ),
        (
            r#"{ "default-src": ["'none'", "'self'"] }"#,
            "lists 'none' beside other sources".to_string(),
        ),
        (
            r#"{ "upgrade-insecure-requests": ["'self'"] }"#,
            "\"upgrade-insecure-requests\" does not accept sources".to_string(),
        ),
        (
            r#"{ "connect-src": ["encore://gateways/admin"] }"#,
            "\"admin\" is not one of the frontend's \"gateways\"".to_string(),
        ),
        (
            r#"{ "connect-src": ["encore://gateway"] }"#,
            "supported Encore sources are \"encore://gateways\"".to_string(),
        ),
        (
            r#"{ "connect-src": ["encore://services/api"] }"#,
            "supported Encore sources are".to_string(),
        ),
        (r#"{}"#, format!("{at} must specify at least one directive")),
        (r#"[]"#, format!("{at} must be an object")),
    ] {
        refused(
            &format!(
                r#""gateways": ["api"], "content_security_policy": {{ "directives": {directives} }}"#
            ),
            &[&says],
        );
    }
    // `encore://gateways` stands for the gateways the frontend lists.
    refused(
        r#""content_security_policy": { "directives": { "connect-src": ["encore://gateways"] } }"#,
        &["but it lists no \"gateways\""],
    );
    refused(
        r#""content_security_policy": {}"#,
        &["\"content_security_policy\" must set \"directives\""],
    );
    refused(
        r#""content_security_policy": { "directives": { "default-src": [] }, "report_only": "yes" }"#,
        &["\"content_security_policy\".\"report_only\" must be true or false"],
    );
    refused(
        r#""content_security_policy": { "directives": { "default-src": [] }, "reportOnly": true }"#,
        &[
            "unknown key \"reportOnly\" in \"content_security_policy\" (did you mean \"report_only\"?)",
        ],
    );
}

#[test]
fn file_rules_set_headers_and_hashing_by_glob() {
    let fe = ts(r#""files": [
        { "match": "/assets/**", "headers": { "Cache-Control": "public, max-age=31536000, immutable" } },
        { "match": "/**/*.html", "hashed": false },
        { "match": "/_next/static/chunks/pages/[slug]-*.js", "hashed": true, "headers": { "X-A": "1" } }
    ]"#);
    assert_eq!(
        fe.serving.files,
        [
            FileRule {
                r#match: "/assets/**".into(),
                headers: map(&[("Cache-Control", "public, max-age=31536000, immutable")]),
                hashed: None,
            },
            FileRule {
                r#match: "/**/*.html".into(),
                headers: BTreeMap::new(),
                hashed: Some(false),
            },
            FileRule {
                r#match: "/_next/static/chunks/pages/[slug]-*.js".into(),
                headers: map(&[("X-A", "1")]),
                hashed: Some(true),
            },
        ]
    );
    for (rule, says) in [
        (
            r#"{ "headers": { "X-A": "1" } }"#,
            "\"files\"[0] must set \"match\"",
        ),
        (
            r#"{ "match": "assets/**", "hashed": true }"#,
            "\"files\"[0].\"match\" \"assets/**\" must start with \"/\"",
        ),
        (
            r#"{ "match": "/a**/b", "hashed": true }"#,
            "puts \"**\" in the segment \"a**\"",
        ),
        (
            r#"{ "match": "!/a", "hashed": true }"#,
            "must start with \"/\"",
        ),
        (r#"{ "match": "/a" }"#, "\"files\"[0] has no effect"),
        (r#"{ "match": "/a", "headers": {} }"#, "has no effect"),
        (
            r#"{ "match": "/a", "hashed": "yes" }"#,
            "\"files\"[0].\"hashed\" must be true or false",
        ),
        (
            r#"{ "match": "/a", "headers": { "Set-Cookie": "a=b" } }"#,
            "\"files\"[0].\"headers\" can't set Set-Cookie",
        ),
        (
            r#"{ "match": "/a", "hashed": true, "immutable": true }"#,
            "unknown key \"immutable\" in \"files\"[0]",
        ),
    ] {
        refused(&format!(r#""files": [{rule}]"#), &[says]);
    }
    refused(
        r#""files": { "match": "/a" }"#,
        &["\"files\" must be a list"],
    );
}

#[test]
fn every_serving_key_together() {
    let fe = ts(r#""gateways": ["api"],
        "not_found": "404.html", "trailing_slash": "never",
        "redirects": [{ "src": "/old", "dst": "/new" }],
        "rewrites": [{ "src": "/api/{*rest}", "dst": { "gateway": "api" } }],
        "headers": { "X-Frame-Options": "DENY" },
        "content_security_policy": { "directives": { "connect-src": ["encore://gateways/api"] } },
        "files": [{ "match": "/assets/**", "hashed": true }]"#);
    let s = &fe.serving;
    assert!(!s.is_default());
    assert_eq!(s.not_found.as_ref().unwrap().file, "404.html");
    assert_eq!(s.trailing_slash, TrailingSlash::Never);
    assert_eq!(
        (
            s.redirects.len(),
            s.rewrites.len(),
            s.headers.len(),
            s.files.len()
        ),
        (1, 1, 1, 1)
    );
    assert!(s.content_security_policy.is_some());
}

// --- what is refused -------------------------------------------------------

#[test]
fn what_the_file_used_to_take_is_refused_naming_the_replacement() {
    for (members, says) in [
        (
            r#""run": { "script": "start" }"#,
            &["\"run\" is now \"dev\""][..],
        ),
        (
            r#""run": { "type": "custom", "cmd": ["vite"], "build": "npm run gen" }"#,
            &[
                "\"run\" is now \"dev\"",
                "its \"build\" step is now \"dev\".\"before\"",
            ],
        ),
        (
            r#""build": { "type": "script" }"#,
            &["\"build\".\"type\" is no longer supported: \"build\" has no \"type\""],
        ),
        (
            r#""build": { "type": "custom", "cmd": ["make"] }"#,
            &["\"build\".\"type\" is no longer supported"],
        ),
        (
            r#""dev": { "type": "script", "script": "dev" }"#,
            &["\"dev\".\"type\" is no longer supported: \"dev\" has no \"type\""],
        ),
        (
            r#""test": { "type": "custom", "cmd": ["x"] }"#,
            &["\"test\".\"type\" is no longer supported"],
        ),
        (
            r#""build": { "prebuild": "npm run gen" }"#,
            &["\"build\".\"prebuild\" is no longer supported: \"prebuild\" is now \"before\""],
        ),
        (
            r#""build": { "postbuild": "gzip -r dist" }"#,
            &["\"postbuild\" is now \"after\""],
        ),
        (
            r#""dev": { "build": "npm run gen" }"#,
            &[
                "\"dev\".\"build\" is no longer supported",
                "\"dev\".\"before\"",
            ],
        ),
        (
            r#""server": { "entry": "server.ts" }"#,
            &["encore.service.json with a \"frontend\" section"],
        ),
        (r#""server": true"#, &["is hosted by a service"]),
        (
            r#""env_prefixes": ["APP_"]"#,
            &[
                "\"env_prefixes\" is no longer supported",
                "VITE_, NEXT_PUBLIC_, PUBLIC_, NUXT_PUBLIC_, VUE_APP_",
            ],
        ),
        (
            r#""env_prefixes": []"#,
            &["\"env_prefixes\" is no longer supported"],
        ),
        (
            r#""build": { "install": [] }"#,
            &["\"build\".\"install\": [] is no longer supported: give false"],
        ),
    ] {
        refused(members, says);
    }
    let e = err(
        "go",
        r#""build": { "cmd": ["make"] }, "test": { "package": "./..." }"#,
    );
    assert!(
        e.contains("\"test\".\"package\" is no longer supported")
            && e.contains("\"packages\", a list of patterns"),
        "{e}"
    );
}

#[test]
fn unknown_keys_are_refused_with_the_nearest() {
    for (members, says) in [
        (
            r#""redirect": []"#,
            "unknown key \"redirect\" in encore.frontend.json (did you mean \"redirects\"?)",
        ),
        (
            r#""gateway": ["api"]"#,
            "unknown key \"gateway\" in encore.frontend.json (did you mean \"gateways\"?)",
        ),
        (r#""notFound": "404.html""#, "unknown key \"notFound\""),
        (
            r#""build": { "outdir": "dist" }"#,
            "unknown key \"outdir\" in \"build\"",
        ),
        (
            r#""build": { "befor": "x" }"#,
            "unknown key \"befor\" in \"build\" (did you mean \"before\"?)",
        ),
        (
            r#""build": { "docker": {} }"#,
            "unknown key \"docker\" in \"build\"",
        ),
        (
            r#""dev": { "watch": true }"#,
            "unknown key \"watch\" in \"dev\"",
        ),
        (
            r#""dev": { "package": "." }"#,
            "unknown key \"package\" in \"dev\"",
        ),
        (
            r#""test": { "timeout": "1m" }"#,
            "unknown key \"timeout\" in \"test\"",
        ),
    ] {
        refused(members, &[says]);
    }
    // A JSON schema reference is fine.
    ts(r#""$schema": "https://encore.dev/schemas/frontend.schema.json""#);
}

#[test]
fn the_name_follows_the_component_name_rule() {
    assert!(parse_config(r#"{ "name": "admin-web", "lang": "typescript" }"#, PATH).is_ok());
    for name in ["admin_web", "AdminWeb", "2web", "web-"] {
        let e = parse_config(
            &format!(r#"{{ "name": "{name}", "lang": "typescript" }}"#),
            PATH,
        )
        .unwrap_err();
        assert!(
            e.starts_with(&format!("invalid frontend name {name:?}")),
            "{e}"
        );
    }
    for name in ["all", "shared"] {
        let e = parse_config(
            &format!(r#"{{ "name": "{name}", "lang": "typescript" }}"#),
            PATH,
        )
        .unwrap_err();
        assert!(e.contains("is reserved"), "{e}");
    }
    assert!(
        parse_config(r#"{ "lang": "typescript" }"#, PATH)
            .unwrap_err()
            .contains("non-empty \"name\"")
    );
    assert!(
        parse_config("{ not json }", PATH)
            .unwrap_err()
            .starts_with("invalid encore.frontend.json")
    );
}
