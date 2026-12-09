//! A service's processes and phases as `encore.service.json` declares them:
//! the main process's target, `args` and `start`, its `build`, `dev` and
//! `test`, and its `workers`. `lang` decides what each
//! takes; what a phase used to take is refused, naming what replaced it.

use encore_parser::ir::{
    BuildConfig, BuildHook, CustomCmd, DockerConfig, GoBuild, GoRun, GoTest, Hooks, JsRuntime,
    PythonBuild, PythonRun, PythonTest, RunConfig, RustBuild, RustRun, RustTest, ScriptBuild,
    ScriptRun, ScriptTest, Service, ServiceLang, TestConfig, TsBuild, TsTest, Worker,
};
use encore_parser::service::parse_config;

const LANGS: [&str; 4] = ["go", "rust", "python", "typescript"];

/// The service `svc` in `lang`, with `members` (JSON members, without a
/// trailing comma; may be empty) beside its name and language.
fn parse(lang: &str, members: &str) -> Result<Service, String> {
    let sep = if members.trim().is_empty() { "" } else { "," };
    parse_config(
        &format!(r#"{{ "name": "svc", "lang": "{lang}"{sep} {members} }}"#),
        "svc/encore.service.json",
    )
}

fn ok(lang: &str, members: &str) -> Service {
    parse(lang, members).unwrap_or_else(|e| panic!("{lang} {members}: {e}"))
}

fn err(lang: &str, members: &str) -> String {
    match parse(lang, members) {
        Ok(_) => panic!("{lang} {members}: parsed, but should be refused"),
        Err(e) => e,
    }
}

/// That `lang`'s service with `members` is refused with a message holding
/// every one of `want`.
fn refused(lang: &str, members: &str, want: &[&str]) {
    let e = err(lang, members);
    for w in want {
        assert!(e.contains(w), "{lang} {members}:\n  {e}\n  lacks {w:?}");
    }
}

/// The one Worker, `indexer`, of `lang`'s service with `extra` (members,
/// each followed by a comma) beside its `workers`.
fn worker(lang: &str, extra: &str, worker: &str) -> Result<Worker, String> {
    let svc = parse(
        lang,
        &format!(r#"{extra} "workers": {{ "indexer": {worker} }}"#),
    )?;
    assert_eq!(svc.workers.len(), 1);
    Ok(svc.workers.into_iter().next().unwrap())
}

fn worker_err(lang: &str, w: &str) -> String {
    match worker(lang, "", w) {
        Ok(_) => panic!("{lang} worker {w}: parsed, but should be refused"),
        Err(e) => e,
    }
}

fn argv(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| a.to_string()).collect()
}

fn custom(args: &[&str]) -> CustomCmd {
    CustomCmd {
        cmd: argv(args),
        ..Default::default()
    }
}

fn hook(command: &str) -> BuildHook {
    BuildHook {
        command: command.to_string(),
        env: Default::default(),
    }
}

// Targets.

#[test]
fn each_language_names_its_target_by_its_own_key() {
    // Go: `package`, "." by default; the build and the dev process are of it.
    let svc = ok("go", "");
    assert_eq!(
        svc.build,
        BuildConfig::Go(GoBuild {
            package: ".".to_string()
        })
    );
    assert_eq!(
        svc.run,
        RunConfig::Go(GoRun {
            package: ".".to_string()
        })
    );
    let svc = ok("go", r#""package": "./cmd/api""#);
    assert_eq!(
        svc.build,
        BuildConfig::Go(GoBuild {
            package: "./cmd/api".to_string()
        })
    );
    assert_eq!(
        svc.run,
        RunConfig::Go(GoRun {
            package: "./cmd/api".to_string()
        })
    );

    // Rust: `bin`, the package's by default, which the build ships as the
    // service's binary too.
    let svc = ok("rust", "");
    assert_eq!(svc.build, BuildConfig::Rust(RustBuild::default()));
    assert_eq!(svc.run, RunConfig::Rust(RustRun { bin: None }));
    let svc = ok("rust", r#""bin": "api""#);
    assert_eq!(
        svc.build,
        BuildConfig::Rust(RustBuild {
            bin: Some("api".to_string())
        })
    );
    assert_eq!(
        svc.run,
        RunConfig::Rust(RustRun {
            bin: Some("api".to_string())
        })
    );

    // Python: `module`, a dotted name run as `python -m`; main.py, else
    // app.py, by default.
    let svc = ok("python", "");
    assert_eq!(svc.build, BuildConfig::Python(PythonBuild::default()));
    assert_eq!(svc.run, RunConfig::Python(PythonRun { entry: None }));
    let svc = ok("python", r#""module": "app.server""#);
    assert_eq!(svc.build, BuildConfig::Python(PythonBuild::default()));
    assert_eq!(
        svc.run,
        RunConfig::Python(PythonRun {
            entry: Some("-m app.server".to_string())
        })
    );
    let svc = ok("python", r#""module": "  _private.main2  ""#);
    assert_eq!(
        svc.run,
        RunConfig::Python(PythonRun {
            entry: Some("-m _private.main2".to_string())
        })
    );

    // TypeScript: `entry`, a file; package.json's main or index.ts by
    // default, which the bundle finds and the dev process is the framework's
    // entry, else the serve-stub, for.
    let svc = ok("typescript", "");
    assert_eq!(svc.build, BuildConfig::TypeScript(TsBuild::default()));
    assert_eq!(svc.run, RunConfig::Custom(CustomCmd::default()));
    let svc = ok("typescript", r#""entry": "src/main.ts""#);
    assert_eq!(
        svc.build,
        BuildConfig::TypeScript(TsBuild {
            entrypoints: argv(&["src/main.ts"]),
            ..TsBuild::default()
        })
    );
    assert_eq!(svc.run, RunConfig::Custom(custom(&["node", "src/main.ts"])));
}

#[test]
fn a_typescript_service_runs_on_its_runtime() {
    let svc = ok("typescript", r#""entry": "src/main.ts", "runtime": "bun""#);
    assert_eq!(svc.run, RunConfig::Custom(custom(&["bun", "src/main.ts"])));
    let BuildConfig::TypeScript(ts) = &svc.build else {
        panic!("{:?}", svc.build);
    };
    assert_eq!(ts.runtime, JsRuntime::Bun);
    assert_eq!(ts.entrypoints, ["src/main.ts"]);

    let svc = ok("typescript", r#""entry": "src/main.ts", "runtime": "node""#);
    assert_eq!(svc.run, RunConfig::Custom(custom(&["node", "src/main.ts"])));

    // Without an entry, the runtime is still the build's.
    let svc = ok("typescript", r#""runtime": "bun""#);
    assert_eq!(svc.run, RunConfig::Custom(CustomCmd::default()));
    let BuildConfig::TypeScript(ts) = &svc.build else {
        panic!("{:?}", svc.build);
    };
    assert_eq!(ts.runtime, JsRuntime::Bun);

    refused(
        "typescript",
        r#""runtime": "deno""#,
        &["\"node\" or \"bun\""],
    );
    refused("typescript", r#""runtime": 1"#, &["\"node\" or \"bun\""]);
}

#[test]
fn a_target_is_a_non_empty_string() {
    for lang in LANGS {
        let key = match lang {
            "go" => "package",
            "rust" => "bin",
            "python" => "module",
            _ => "entry",
        };
        refused(
            lang,
            &format!(r#""{key}": 1"#),
            &[&format!("\"{key}\" must be a string")],
        );
        refused(
            lang,
            &format!(r#""{key}": "  ""#),
            &[&format!("\"{key}\" must not be empty")],
        );
    }
}

#[test]
fn a_python_module_is_no_file_path() {
    for (module, hint) in [
        ("main.py", Some("main")),
        ("app.server.py", Some("app.server")),
        ("./app/server.py", Some("app.server")),
        ("app/server", Some("app.server")),
        ("app\\\\server.py", Some("app.server")),
        ("-m app", None),
        ("1app", None),
        ("app..server", None),
        ("app-server", None),
    ] {
        let e = err("python", &format!(r#""module": "{module}""#));
        assert!(
            e.contains("\"module\" must be a Python module name, run as `python -m <module>`"),
            "{module}: {e}"
        );
        match hint {
            Some(hint) => assert!(
                e.ends_with(&format!("(did you mean \"{hint}\"?)")),
                "{module}: {e}"
            ),
            None => assert!(!e.contains("did you mean"), "{module}: {e}"),
        }
    }
}

#[test]
fn a_target_key_of_another_language_is_refused() {
    for (lang, name, own, example) in [
        ("go", "Go", "package", "\"./cmd/indexer\""),
        ("rust", "Rust", "bin", "\"indexer\""),
        ("python", "Python", "module", "\"orders.indexer\""),
        ("typescript", "TypeScript", "entry", "\"src/indexer.ts\""),
    ] {
        for key in ["package", "bin", "module", "entry"] {
            if key == own {
                continue;
            }
            let want = format!(
                "\"{key}\" is no {name} target: a {name} process runs its \"{own}\" \
                 (e.g. \"{own}\": {example})"
            );
            assert_eq!(err(lang, &format!(r#""{key}": "x""#)), want, "{lang} {key}");
            // A Worker's, the same, at the Worker.
            assert_eq!(
                worker_err(lang, &format!(r#"{{ "{key}": "x" }}"#)),
                format!("\"workers\".indexer.{want}"),
                "{lang} worker {key}"
            );
        }
    }
}

#[test]
fn runtime_is_a_typescript_services_only() {
    for (lang, name) in [("go", "Go"), ("rust", "Rust"), ("python", "Python")] {
        assert_eq!(
            err(lang, r#""runtime": "bun""#),
            format!("\"runtime\" is only supported for TypeScript services, not {name} services")
        );
    }
}

// `args` and `start`. The main process has no `shutdown_timeout` of its own:
// it takes the deployment's graceful shutdown (a Worker has its own).

#[test]
fn args_and_start() {
    for lang in LANGS {
        let svc = ok(
            lang,
            r#""args": ["serve", "--port=0"], "start": ["/app/bin", "serve"]"#,
        );
        assert_eq!(svc.args, ["serve", "--port=0"], "{lang}");
        // `start` is the release's whole command, the image's entrypoint.
        assert_eq!(
            svc.docker,
            Some(DockerConfig {
                base_image: None,
                entrypoint: Some(argv(&["/app/bin", "serve"])),
            }),
            "{lang}"
        );
        // They change neither phase.
        assert_eq!(svc.build, BuildConfig::default_for(lang_of(lang)), "{lang}");
    }
    assert_eq!(ok("go", r#""args": []"#).args, Vec::<String>::new());

    refused(
        "go",
        r#""args": "serve""#,
        &["\"args\" must be a list of strings"],
    );
    refused(
        "go",
        r#""args": ["serve", 1]"#,
        &["\"args\" must be a list of strings"],
    );
    refused(
        "go",
        r#""start": "./app""#,
        &["\"start\" must be a list of strings"],
    );
    refused("go", r#""start": []"#, &["\"start\" must be a command"]);
    refused(
        "go",
        r#""start": [" ", "x"]"#,
        &["\"start\" must be a command"],
    );
    refused(
        "go",
        r#""shutdown_timeout": "30s""#,
        &["unknown key \"shutdown_timeout\" in encore.service.json"],
    );
}

fn lang_of(lang: &str) -> ServiceLang {
    match lang {
        "go" => ServiceLang::Go,
        "rust" => ServiceLang::Rust,
        "python" => ServiceLang::Python,
        _ => ServiceLang::TypeScript,
    }
}

// `build`.

#[test]
fn a_build_cmd_replaces_the_languages_build() {
    for lang in LANGS {
        let svc = ok(
            lang,
            r#""start": ["./bin/api"], "build": { "cmd": ["make", "release"] }"#,
        );
        assert_eq!(
            svc.build,
            BuildConfig::Custom(custom(&["make", "release"])),
            "{lang}"
        );
    }
    refused(
        "go",
        r#""build": { "cmd": [] }"#,
        &["\"build\".\"cmd\" must be a command"],
    );
    refused(
        "go",
        r#""build": { "cmd": "make" }"#,
        &["\"build\".\"cmd\" must be a list"],
    );
    refused("go", r#""build": "make""#, &["\"build\" must be an object"]);
}

#[test]
fn build_hooks_and_base_image_for_every_language() {
    for lang in LANGS {
        let svc = ok(
            lang,
            r#""build": { "before": "make assets", "after": { "command": "ls", "env": { "A": "b" } },
                          "docker": { "base_image": "gcr.io/distroless/static" } }"#,
        );
        assert_eq!(
            svc.build_hooks.prebuild,
            Some(hook("make assets")),
            "{lang}"
        );
        let after = svc.build_hooks.postbuild.unwrap();
        assert_eq!(after.command, "ls");
        assert_eq!(after.env.get("A").map(String::as_str), Some("b"));
        assert_eq!(
            svc.docker,
            Some(DockerConfig {
                base_image: Some("gcr.io/distroless/static".to_string()),
                entrypoint: None,
            }),
            "{lang}"
        );
        // The build is still the language's.
        assert_eq!(svc.build, BuildConfig::default_for(lang_of(lang)), "{lang}");
    }
    refused(
        "go",
        r#""build": { "docker": { "base_image": " " } }"#,
        &["\"build\".\"docker\".\"base_image\" must be an image name"],
    );
    refused(
        "go",
        r#""build": { "docker": { "base_image": 1 } }"#,
        &["must be an image name"],
    );
    refused(
        "go",
        r#""build": { "docker": { "base": "x" } }"#,
        &["unknown key \"base\" in \"build\".\"docker\""],
    );
}

#[test]
fn a_typescript_build_is_a_bundle_a_script_or_a_cmd() {
    // The bundle, by default, with its options.
    let svc = ok(
        "typescript",
        r#""entry": "src/main.ts",
           "build": { "bundle": { "external": ["sharp"], "inline": ["@acme/ui"] },
                      "hoist": ["prisma"], "install": ["pnpm", "install"] }"#,
    );
    assert_eq!(
        svc.build,
        BuildConfig::TypeScript(TsBuild {
            entrypoints: argv(&["src/main.ts"]),
            hoist: argv(&["prisma"]),
            external: argv(&["sharp"]),
            inline: argv(&["@acme/ui"]),
            runtime: JsRuntime::Node,
            install: Some(argv(&["pnpm", "install"])),
        })
    );
    // An empty bundle is the default one.
    let svc = ok("typescript", r#""build": { "bundle": {} }"#);
    assert_eq!(svc.build, BuildConfig::TypeScript(TsBuild::default()));

    // A package script.
    let svc = ok("typescript", r#""build": { "script": "compile" }"#);
    assert_eq!(
        svc.build,
        BuildConfig::Script(ScriptBuild {
            script: "compile".to_string(),
            install: None,
        })
    );
    let svc = ok(
        "typescript",
        r#""build": { "script": "compile", "install": ["npm", "ci"] }"#,
    );
    assert_eq!(
        svc.build,
        BuildConfig::Script(ScriptBuild {
            script: "compile".to_string(),
            install: Some(argv(&["npm", "ci"])),
        })
    );

    // A command.
    let svc = ok("typescript", r#""build": { "cmd": ["tsc", "-b"] }"#);
    assert_eq!(svc.build, BuildConfig::Custom(custom(&["tsc", "-b"])));

    // One of them only.
    for build in [
        r#""bundle": {}, "script": "build""#,
        r#""bundle": {}, "cmd": ["tsc"]"#,
        r#""script": "build", "cmd": ["tsc"]"#,
        r#""bundle": {}, "script": "build", "cmd": ["tsc"]"#,
    ] {
        assert_eq!(
            err("typescript", &format!(r#""build": {{ {build} }}"#)),
            "\"build\" takes one of \"bundle\", \"script\" or \"cmd\"",
            "{build}"
        );
    }

    refused(
        "typescript",
        r#""build": { "script": "" }"#,
        &["\"build\".\"script\" must be a non-empty string"],
    );
    refused(
        "typescript",
        r#""build": { "bundle": [] }"#,
        &["\"build\".\"bundle\" must be an object"],
    );
    refused(
        "typescript",
        r#""build": { "bundle": { "externals": ["pg"] } }"#,
        &["unknown key \"externals\" in \"build\".\"bundle\" (did you mean \"external\"?)"],
    );
    refused(
        "typescript",
        r#""build": { "hoist": "prisma" }"#,
        &["\"build\".\"hoist\" must be a list of strings"],
    );
}

#[test]
fn a_typescript_builds_install() {
    let install = |build: &str| match ok("typescript", &format!(r#""build": {build}"#)).build {
        BuildConfig::TypeScript(ts) => ts.install,
        BuildConfig::Script(s) => s.install,
        other => panic!("{other:?}"),
    };
    // Left out, the detected package manager's.
    assert_eq!(install("{}"), None);
    // `false` installs nothing (what `[]` said).
    assert_eq!(install(r#"{ "install": false }"#), Some(Vec::new()));
    assert_eq!(
        install(r#"{ "script": "build", "install": false }"#),
        Some(Vec::new())
    );
    // A command.
    assert_eq!(
        install(r#"{ "install": ["bun", "install", "--production"] }"#),
        Some(argv(&["bun", "install", "--production"]))
    );

    refused(
        "typescript",
        r#""build": { "install": true }"#,
        &["\"build\".\"install\": true is not valid"],
    );
    refused(
        "typescript",
        r#""build": { "install": [] }"#,
        &["\"build\".\"install\" must be a command"],
    );
    refused(
        "typescript",
        r#""build": { "install": "npm ci" }"#,
        &["\"build\".\"install\" must be a list of strings"],
    );
    // A command installs what it needs itself.
    refused(
        "typescript",
        r#""build": { "cmd": ["make"], "install": false }"#,
        &["a \"cmd\" build handles its own installation"],
    );
}

#[test]
fn typescript_build_keys_are_typescripts_only() {
    for (lang, name) in [("go", "Go"), ("rust", "Rust"), ("python", "Python")] {
        assert_eq!(
            err(lang, r#""build": { "install": false }"#),
            format!(
                "\"build\".\"install\" is only supported for TypeScript services; {name} builds handle \
                 dependencies automatically"
            )
        );
        for (key, value) in [("script", r#""build""#), ("bundle", "{}"), ("hoist", "[]")] {
            assert_eq!(
                err(lang, &format!(r#""build": {{ "{key}": {value} }}"#)),
                format!(
                    "\"build\".\"{key}\" is only supported for TypeScript services; {name} services use \
                     the default language build or \"cmd\""
                ),
                "{lang} {key}"
            );
        }
    }
}

#[test]
fn a_typescript_service_hosting_a_frontend_builds_with_its_scripts() {
    let svc = ok("typescript", r#""frontend": {}"#);
    assert_eq!(svc.build, BuildConfig::Script(ScriptBuild::default()));
    assert_eq!(svc.run, RunConfig::Script(ScriptRun::default()));
    assert_eq!(svc.test, TestConfig::Script(ScriptTest::default()));

    // Its install, for that script.
    let svc = ok(
        "typescript",
        r#""frontend": {}, "build": { "install": false }"#,
    );
    assert_eq!(
        svc.build,
        BuildConfig::Script(ScriptBuild {
            install: Some(Vec::new()),
            ..ScriptBuild::default()
        })
    );
    // A bundle asked for is a bundle.
    let svc = ok(
        "typescript",
        r#""frontend": {}, "entry": "server.ts", "build": { "bundle": {} }"#,
    );
    assert_eq!(
        svc.build,
        BuildConfig::TypeScript(TsBuild {
            entrypoints: argv(&["server.ts"]),
            ..TsBuild::default()
        })
    );
    // Its dev and test scripts, named.
    let svc = ok(
        "typescript",
        r#""frontend": {}, "dev": { "script": "start" }, "test": { "script": "e2e" }"#,
    );
    assert_eq!(
        svc.run,
        RunConfig::Script(ScriptRun {
            script: "start".to_string(),
            build: None,
        })
    );
    assert_eq!(
        svc.test,
        TestConfig::Script(ScriptTest {
            script: "e2e".to_string()
        })
    );
}

#[test]
fn a_service_of_another_language_hosting_a_frontend_keeps_its_defaults() {
    for lang in ["go", "rust", "python"] {
        let svc = ok(lang, r#""frontend": {}"#);
        let lang = lang_of(lang);
        assert_eq!(svc.build, BuildConfig::default_for(lang), "{lang:?}");
        assert_eq!(svc.run, RunConfig::default_for(lang), "{lang:?}");
        assert_eq!(svc.test, TestConfig::default_for(lang), "{lang:?}");
    }
    let svc = ok("go", r#""frontend": {}, "package": "./cmd/web""#);
    assert_eq!(
        svc.run,
        RunConfig::Go(GoRun {
            package: "./cmd/web".to_string()
        })
    );
}

// `dev`.

#[test]
fn a_dev_cmd_replaces_the_derived_command() {
    for lang in LANGS {
        let svc = ok(lang, r#""dev": { "cmd": ["air", "-c", ".air.toml"] }"#);
        assert_eq!(
            svc.run,
            RunConfig::Custom(custom(&["air", "-c", ".air.toml"])),
            "{lang}"
        );
        // Even beside a target, which the build still takes.
        assert!(svc.dev_hooks.is_empty());
    }
    let svc = ok("go", r#""package": "./cmd/api", "dev": { "cmd": ["air"] }"#);
    assert_eq!(svc.run, RunConfig::Custom(custom(&["air"])));
    assert_eq!(
        svc.build,
        BuildConfig::Go(GoBuild {
            package: "./cmd/api".to_string()
        })
    );
    // TypeScript's `cmd` wins over a derived `<runtime> <entry>`.
    let svc = ok(
        "typescript",
        r#""entry": "src/main.ts", "dev": { "cmd": ["tsx", "watch", "src/main.ts"] }"#,
    );
    assert_eq!(
        svc.run,
        RunConfig::Custom(custom(&["tsx", "watch", "src/main.ts"]))
    );

    refused(
        "go",
        r#""dev": { "cmd": [] }"#,
        &["\"dev\".\"cmd\" must be a command"],
    );
    refused("go", r#""dev": ["air"]"#, &["\"dev\" must be an object"]);
}

#[test]
fn a_typescript_dev_can_be_a_package_script() {
    let svc = ok("typescript", r#""dev": { "script": "dev" }"#);
    assert_eq!(svc.run, RunConfig::Script(ScriptRun::default()));
    let svc = ok(
        "typescript",
        r#""entry": "a.ts", "dev": { "script": "watch" }"#,
    );
    assert_eq!(
        svc.run,
        RunConfig::Script(ScriptRun {
            script: "watch".to_string(),
            build: None,
        })
    );
    assert_eq!(
        err(
            "typescript",
            r#""dev": { "script": "dev", "cmd": ["vite"] }"#
        ),
        "\"dev\" takes \"script\" or \"cmd\", not both"
    );
    refused(
        "typescript",
        r#""dev": { "script": " " }"#,
        &["\"dev\".\"script\" must be a non-empty string"],
    );
    // Another language's dev has no package scripts.
    for lang in ["go", "rust", "python"] {
        refused(
            lang,
            r#""dev": { "script": "dev" }"#,
            &["unknown key \"script\" in \"dev\""],
        );
    }
}

#[test]
fn dev_hooks_for_every_language() {
    for lang in LANGS {
        let svc = ok(
            lang,
            r#""dev": { "before": "docker compose up -d",
                        "after": { "command": "echo $ENCORE_EXIT_CODE" } }"#,
        );
        assert_eq!(
            svc.dev_hooks,
            Hooks {
                before: Some(hook("docker compose up -d")),
                after: Some(hook("echo $ENCORE_EXIT_CODE")),
            },
            "{lang}"
        );
        // Hooks alone leave the derived command.
        assert_eq!(svc.run, RunConfig::default_for(lang_of(lang)), "{lang}");
        // They are the dev process's, neither the build's nor the tests'.
        assert!(svc.build_hooks.is_empty());
        assert!(svc.test_hooks.is_empty());
    }
    refused(
        "go",
        r#""dev": { "before": 1 }"#,
        &["\"dev\".\"before\" must be a shell command"],
    );
    refused(
        "go",
        r#""dev": { "after": "" }"#,
        &["\"dev\".\"after\" must not be empty"],
    );
    refused(
        "go",
        r#""dev": { "before": { "command": "x", "env": { "PORT": "1" } } }"#,
        &["\"dev\".\"before\".env can't set PORT"],
    );
}

#[test]
fn the_dev_after_hook_is_killed_after_ten_seconds() {
    assert_eq!(
        encore_parser::ir::DEV_AFTER_TIMEOUT,
        std::time::Duration::from_secs(10)
    );
}

// `test`.

#[test]
fn a_go_services_tests_are_its_packages() {
    let svc = ok("go", "");
    assert_eq!(
        svc.test,
        TestConfig::Go(GoTest {
            packages: argv(&["./..."])
        })
    );
    let svc = ok(
        "go",
        r#""test": { "packages": ["./internal/...", "./cmd/api"] }"#,
    );
    assert_eq!(
        svc.test,
        TestConfig::Go(GoTest {
            packages: argv(&["./internal/...", "./cmd/api"])
        })
    );
    // The main package isn't the tests'.
    let svc = ok("go", r#""package": "./cmd/api""#);
    assert_eq!(svc.test, TestConfig::default_for(ServiceLang::Go));

    assert_eq!(
        err("go", r#""test": { "packages": [] }"#),
        "\"test\".\"packages\" must not be empty; omit it to default to \"./...\""
    );
    assert_eq!(
        err(
            "go",
            r#""test": { "packages": ["./..."], "cmd": ["make", "test"] }"#
        ),
        "\"test\" takes \"cmd\" or \"packages\", not both"
    );
    refused(
        "go",
        r#""test": { "packages": "./..." }"#,
        &["\"test\".\"packages\" must be a list of strings"],
    );
    // Another language's tests have no packages.
    for lang in ["rust", "python", "typescript"] {
        refused(
            lang,
            r#""test": { "packages": ["./..."] }"#,
            &["unknown key \"packages\" in \"test\""],
        );
    }
}

#[test]
fn a_test_cmd_replaces_the_languages_runner() {
    for lang in LANGS {
        let svc = ok(lang, r#""test": { "cmd": ["make", "test"] }"#);
        assert_eq!(
            svc.test,
            TestConfig::Custom(custom(&["make", "test"])),
            "{lang}"
        );
    }
    refused(
        "go",
        r#""test": { "cmd": [] }"#,
        &["\"test\".\"cmd\" must be a command"],
    );
    refused("go", r#""test": true"#, &["\"test\" must be an object"]);
}

#[test]
fn a_typescript_services_tests_can_be_a_package_script() {
    assert_eq!(
        ok("typescript", "").test,
        TestConfig::TypeScript(TsTest::default())
    );
    assert_eq!(
        ok("typescript", r#""test": { "script": "test:unit" }"#).test,
        TestConfig::Script(ScriptTest {
            script: "test:unit".to_string()
        })
    );
    assert_eq!(
        err(
            "typescript",
            r#""test": { "script": "test", "cmd": ["vitest"] }"#
        ),
        "\"test\" takes \"cmd\" or \"script\", not both"
    );
    for lang in ["go", "rust", "python"] {
        refused(
            lang,
            r#""test": { "script": "test" }"#,
            &["unknown key \"script\" in \"test\""],
        );
    }
    assert_eq!(ok("rust", "").test, TestConfig::Rust(RustTest::default()));
    assert_eq!(
        ok("python", "").test,
        TestConfig::Python(PythonTest::default())
    );
}

#[test]
fn test_hooks_for_every_language() {
    for lang in LANGS {
        let svc = ok(
            lang,
            r#""test": { "before": "docker compose up -d", "after": "docker compose down" }"#,
        );
        assert_eq!(
            svc.test_hooks,
            Hooks {
                before: Some(hook("docker compose up -d")),
                after: Some(hook("docker compose down")),
            },
            "{lang}"
        );
        assert_eq!(svc.test, TestConfig::default_for(lang_of(lang)), "{lang}");
        assert!(svc.dev_hooks.is_empty());
    }
    refused(
        "go",
        r#""test": { "before": ["make"] }"#,
        &["\"test\".\"before\" must be a shell command"],
    );
}

// Workers.

#[test]
fn a_worker_takes_the_main_processs_shape() {
    let w = worker(
        "go",
        "",
        r#"{ "package": "./cmd/indexer", "args": ["--once"], "start": ["/app/indexer"],
             "shutdown_timeout": "1m", "description": "Indexes.", "instances": "one",
             "dev": { "before": "make gen", "after": "echo bye" } }"#,
    )
    .unwrap();
    assert_eq!(w.entry.as_deref(), Some("./cmd/indexer"));
    assert_eq!(
        w.run,
        RunConfig::Go(GoRun {
            package: "./cmd/indexer".to_string()
        })
    );
    assert_eq!(w.args, ["--once"]);
    assert_eq!(w.docker_entrypoint, Some(argv(&["/app/indexer"])));
    assert_eq!(w.shutdown_timeout_ms, Some(60_000));
    assert_eq!(w.doc.as_deref(), Some("Indexes."));
    assert_eq!(
        w.dev_hooks,
        Hooks {
            before: Some(hook("make gen")),
            after: Some(hook("echo bye")),
        }
    );

    // Its dev command, for each language.
    for lang in LANGS {
        let w = worker(lang, "", r#"{ "dev": { "cmd": ["./watch.sh"] } }"#).unwrap();
        assert_eq!(w.entry, None, "{lang}");
        assert_eq!(w.run, RunConfig::Custom(custom(&["./watch.sh"])), "{lang}");
    }
    // A TypeScript Worker's package script.
    let w = worker("typescript", "", r#"{ "dev": { "script": "worker" } }"#).unwrap();
    assert_eq!(
        w.run,
        RunConfig::Script(ScriptRun {
            script: "worker".to_string(),
            build: None,
        })
    );
    // A TypeScript Worker in a frontend-hosting service runs its entry, not
    // the service's script.
    let w = worker(
        "typescript",
        r#""frontend": {},"#,
        r#"{ "entry": "worker.ts" }"#,
    )
    .unwrap();
    assert_eq!(w.run, RunConfig::Custom(custom(&["node", "worker.ts"])));
    // The main process's `args` aren't the Worker's.
    let w = worker("go", r#""args": ["serve"],"#, r#"{ "package": "./w" }"#).unwrap();
    assert!(w.args.is_empty());
}

#[test]
fn a_worker_needs_a_target_or_a_dev_command() {
    for (lang, key, example) in [
        ("go", "package", "\"./cmd/indexer\""),
        ("rust", "bin", "\"indexer\""),
        ("python", "module", "\"orders.indexer\""),
        ("typescript", "entry", "\"src/indexer.ts\""),
    ] {
        for w in [
            "{}",
            r#"{ "dev": { "before": "make" } }"#,
            r#"{ "args": ["x"] }"#,
        ] {
            assert_eq!(
                worker_err(lang, w),
                format!(
                    "\"workers\".indexer must set \"{key}\": the code it runs, e.g. \
                     \"{key}\": {example}, or a \"dev\" command"
                ),
                "{lang} {w}"
            );
        }
    }
}

#[test]
fn a_python_workers_module_is_checked() {
    let w = worker("python", "", r#"{ "module": "orders.indexer" }"#).unwrap();
    assert_eq!(w.entry.as_deref(), Some("-m orders.indexer"));
    let e = worker_err("python", r#"{ "module": "workers/index.py" }"#);
    assert!(
        e.starts_with("\"workers\".indexer.\"module\" must be a Python module name")
            && e.ends_with("(did you mean \"workers.index\"?)"),
        "{e}"
    );
    let e = worker_err("python", r#"{ "module": "" }"#);
    assert_eq!(e, "\"workers\".indexer.\"module\" must not be empty");
}

#[test]
fn a_workers_bad_values_are_refused_at_it() {
    for (w, want) in [
        (r#"[]"#, "\"workers\".indexer must be an object"),
        (
            r#"{ "package": "./w", "args": "x" }"#,
            "\"workers\".indexer.\"args\" must be a list of strings",
        ),
        (
            r#"{ "package": "./w", "start": [] }"#,
            "\"workers\".indexer.\"start\" must be a command",
        ),
        (
            r#"{ "package": "./w", "description": 1 }"#,
            "\"workers\".indexer.\"description\" must be a string",
        ),
        (
            r#"{ "package": "./w", "dev": [] }"#,
            "\"workers\".indexer.\"dev\" must be an object",
        ),
        (
            r#"{ "package": "./w", "dev": { "before": 1 } }"#,
            "\"workers\".indexer.\"dev\".\"before\" must be a shell command",
        ),
        (
            r#"{ "package": "./w", "dev": { "package": "./x" } }"#,
            "\"workers\".indexer.\"dev\".\"package\" is no longer supported",
        ),
        (
            r#"{ "dev": { "script": "w" } }"#,
            "unknown key \"script\" in \"workers\".indexer.\"dev\"",
        ),
        (
            r#"{ "package": "./w", "descripton": "x" }"#,
            "unknown key \"descripton\" in \"workers\".indexer (did you mean \"description\"?)",
        ),
    ] {
        let e = worker_err("go", w);
        assert!(e.contains(want), "{w}:\n  {e}\n  lacks {want:?}");
    }
    refused(
        "go",
        r#""workers": []"#,
        &[
            "\"workers\" must be an object of workers by name, e.g. { \"indexer\": { \"package\": \"./cmd/indexer\" } }",
        ],
    );
}

// What is no longer supported names what replaced it.

#[test]
fn legacy_keys_name_their_replacements() {
    for (lang, members, want) in [
        // Top level.
        ("go", r#""run": { "type": "go" }"#, "\"run\" is now \"dev\""),
        (
            "typescript",
            r#""run": { "cmd": ["node", "a.js"] }"#,
            "\"run\" is now \"dev\"",
        ),
        (
            "python",
            r#""run": "none""#,
            "\"run\": \"none\" is now \"api\": false",
        ),
        (
            "go",
            r#""docker": { "entrypoint": ["/app"] }"#,
            "\"docker\" is no longer supported: the image's base is \"build\".\"docker\".\"base_image\", \
             and the command a release starts with is the service's \"start\"",
        ),
        // `type` on a phase.
        (
            "go",
            r#""build": { "type": "go" }"#,
            "\"build\".\"type\" is no longer supported: a build has no \"type\"",
        ),
        (
            "typescript",
            r#""build": { "type": "script" }"#,
            "\"build\".\"type\" is no longer supported",
        ),
        (
            "go",
            r#""dev": { "type": "custom" }"#,
            "\"dev\".\"type\" is no longer supported: \"dev\" has no \"type\"",
        ),
        (
            "go",
            r#""test": { "type": "go" }"#,
            "\"test\".\"type\" is no longer supported: \"test\" has no \"type\"",
        ),
        // A build's old keys.
        (
            "go",
            r#""build": { "prebuild": "x" }"#,
            "\"build\".\"prebuild\" is no longer supported: \"prebuild\" is now \"before\"",
        ),
        (
            "go",
            r#""build": { "postbuild": "x" }"#,
            "\"build\".\"postbuild\" is no longer supported: \"postbuild\" is now \"after\"",
        ),
        (
            "go",
            r#""build": { "output": "app" }"#,
            "\"build\".\"output\" is no longer supported: a build's output is started by the service's \"start\"",
        ),
        (
            "go",
            r#""build": { "package": "./cmd" }"#,
            "\"build\".\"package\" is no longer supported: a Go service's main package is its top-level \"package\"",
        ),
        (
            "typescript",
            r#""build": { "entrypoints": ["a.ts"] }"#,
            "\"build\".\"entrypoints\" is no longer supported: a TypeScript service's entry is its top-level \"entry\"",
        ),
        (
            "typescript",
            r#""build": { "bundle": { "entrypoints": ["a.ts"] } }"#,
            "\"build\".\"bundle\".\"entrypoints\" has been replaced by top-level \"entry\"",
        ),
        (
            "typescript",
            r#""build": { "runtime": "bun" }"#,
            "\"build\".\"runtime\" is no longer supported: a TypeScript service's runtime is its top-level \"runtime\"",
        ),
        (
            "go",
            r#""build": { "docker": { "entrypoint": ["/app"] } }"#,
            "\"build\".\"docker\".\"entrypoint\" has been replaced by top-level \"start\"",
        ),
        // A dev's old keys.
        (
            "typescript",
            r#""dev": { "build": ["tsc"] }"#,
            "\"dev\".\"build\" is no longer supported: a step run before the process starts is \"before\"",
        ),
        (
            "go",
            r#""dev": { "package": "./cmd" }"#,
            "\"dev\".\"package\" is no longer supported: a Go process's main package is its \"package\", beside \"dev\"",
        ),
        (
            "rust",
            r#""dev": { "bin": "api" }"#,
            "\"dev\".\"bin\" is no longer supported: a Rust process's binary is its \"bin\", beside \"dev\"",
        ),
        (
            "python",
            r#""dev": { "entry": "main.py" }"#,
            "\"dev\".\"entry\" is no longer supported: a process's target is beside \"dev\"",
        ),
        // A test's.
        (
            "go",
            r#""test": { "package": "./..." }"#,
            "\"test\".\"package\" is no longer supported: a Go service's test packages are \"packages\"",
        ),
    ] {
        refused(lang, members, &[want]);
    }
}

#[test]
fn a_workers_legacy_keys_name_their_replacements() {
    for (lang, w, want) in [
        (
            "go",
            r#"{ "package": "./w", "run": { "type": "go" } }"#,
            "\"workers\".indexer.\"run\" is no longer supported: a worker's \"run\" is now its \"dev\"",
        ),
        (
            "python",
            r#"{ "module": "w", "run": "none" }"#,
            "a worker's \"run\" is now its \"dev\"",
        ),
        (
            "go",
            r#"{ "package": "./w", "docker": { "entrypoint": ["/w"] } }"#,
            "\"workers\".indexer.\"docker\" is no longer supported: a worker's \"docker\".\"entrypoint\" is now its \"start\"",
        ),
        (
            "go",
            r#"{ "entry": "./cmd/w" }"#,
            "\"workers\".indexer.\"entry\" is no Go target: a Go process runs its \"package\"",
        ),
        (
            "rust",
            r#"{ "entry": "w" }"#,
            "\"workers\".indexer.\"entry\" is no Rust target: a Rust process runs its \"bin\"",
        ),
        (
            "python",
            r#"{ "entry": "w.py" }"#,
            "\"workers\".indexer.\"entry\" is no Python target: a Python process runs its \"module\"",
        ),
    ] {
        let e = worker_err(lang, w);
        assert!(e.contains(want), "{lang} {w}:\n  {e}\n  lacks {want:?}");
    }
}

// Unknown keys.

#[test]
fn unknown_keys_are_refused_with_the_nearest() {
    for (lang, members, want) in [
        (
            "go",
            r#""pakage": "./cmd""#,
            "unknown key \"pakage\" in encore.service.json (did you mean \"package\"?)",
        ),
        (
            "rust",
            r#""bins": "api""#,
            "unknown key \"bins\" in encore.service.json (did you mean \"bin\"?)",
        ),
        ("python", r#""modul": "app""#, "(did you mean \"module\"?)"),
        (
            "typescript",
            r#""entri": "a.ts""#,
            "(did you mean \"entry\"?)",
        ),
        ("go", r#""arg": []"#, "(did you mean \"args\"?)"),
        ("go", r#""buld": {}"#, "(did you mean \"build\"?)"),
        (
            "go",
            r#""build": { "befor": "x" }"#,
            "unknown key \"befor\" in \"build\" (did you mean \"before\"?)",
        ),
        (
            "typescript",
            r#""build": { "scirpt": "x" }"#,
            "unknown key \"scirpt\" in \"build\" (did you mean \"script\"?)",
        ),
        (
            "go",
            r#""dev": { "aftr": "x" }"#,
            "unknown key \"aftr\" in \"dev\" (did you mean \"after\"?)",
        ),
        (
            "go",
            r#""test": { "pakages": [] }"#,
            "unknown key \"pakages\" in \"test\" (did you mean \"packages\"?)",
        ),
        (
            "typescript",
            r#""test": { "scrip": "t" }"#,
            "unknown key \"scrip\" in \"test\" (did you mean \"script\"?)",
        ),
    ] {
        refused(lang, members, &[want]);
    }
    // A key near none is listed with what is expected.
    refused(
        "go",
        r#""dev": { "watch": true }"#,
        &["unknown key \"watch\" in \"dev\"; expected one of \"before\", \"after\", \"cmd\""],
    );
    assert!(!err("go", r#""dev": { "watch": true }"#).contains("did you mean"));
}

// `"api": false`.

#[test]
fn api_false_has_no_main_process_to_configure() {
    for (lang, key) in [
        ("go", "package"),
        ("rust", "bin"),
        ("python", "module"),
        ("typescript", "entry"),
    ] {
        let target = match lang {
            "python" => "w",
            "typescript" => "w.ts",
            _ => "./w",
        };
        let workers = format!(r#""workers": {{ "w": {{ "{key}": "{target}" }} }}"#);
        // It builds and tests still.
        let svc = ok(
            lang,
            &format!(
                r#""api": false, "build": {{ "before": "make" }}, "test": {{ "cmd": ["make", "test"] }}, {workers}"#
            ),
        );
        assert_eq!(svc.run, RunConfig::None);
        assert_eq!(svc.test, TestConfig::Custom(custom(&["make", "test"])));
        assert_eq!(svc.build_hooks.prebuild, Some(hook("make")));

        for (member, named) in [
            (format!(r#""{key}": "{target}""#), key),
            (r#""args": ["x"]"#.to_string(), "args"),
            (r#""start": ["x"]"#.to_string(), "start"),
            (r#""dev": {}"#.to_string(), "dev"),
            (r#""dev": { "before": "make" }"#.to_string(), "dev"),
        ] {
            assert_eq!(
                err(lang, &format!(r#""api": false, {member}, {workers}"#)),
                format!(
                    "\"api\": false disables the service's main process, so \"{named}\" cannot be set \
                     at the top level; remove it or move it to a worker"
                ),
                "{lang} {member}"
            );
        }
    }
}
