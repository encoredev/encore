//! A service's processes and phases, as `encore.service.json` declares them:
//! the main process's target (Go `package`, Rust `bin`, Python `module`,
//! TypeScript `entry`), `args` and `start`, its `build`, `dev` and `test`,
//! each with its `before` and `after` hooks, and its `workers`, which take
//! the main process's shape and a `shutdown_timeout` of their own.
//!
//! `lang` decides what each phase takes: there is no `type` to pick a
//! strategy. A phase takes its language's defaults unless `cmd` (or, for
//! TypeScript, `script`) replaces them. What a phase used to take and no
//! longer does is refused, saying what replaced it.
//!
//! The result maps onto the strategy IR the daemon builds, runs and tests
//! with ([`BuildConfig`], [`RunConfig`], [`TestConfig`]).

use serde_json::{Map, Value};

use crate::ir::{
    BuildConfig, BuildHooks, CustomCmd, DockerConfig, GoBuild, GoRun, GoTest, Hooks, JsInstall,
    JsRuntime, PythonBuild, PythonRun, PythonTest, RunConfig, RustBuild, RustRun, RustTest,
    ScriptBuild, ScriptRun, ScriptTest, ServiceLang, TS_ALWAYS_EXTERNAL, TestConfig, TsBuild,
    TsTest, Worker, WorkerInstances,
};

/// What a service's config says of its processes and phases.
pub(crate) struct Phases {
    pub build: BuildConfig,
    pub build_hooks: BuildHooks,
    pub docker: Option<DockerConfig>,
    pub run: RunConfig,
    pub dev_hooks: Hooks,
    pub test: TestConfig,
    pub test_hooks: Hooks,
    pub args: Vec<String>,
    pub workers: Vec<Worker>,
}

/// The process keys of a service's config, taken out of its top-level object
/// by [`take`].
#[derive(Default)]
pub(crate) struct RawProcess {
    pub target: Option<Value>,
    pub runtime: Option<Value>,
    pub args: Option<Value>,
    pub start: Option<Value>,
    pub build: Option<Value>,
    pub dev: Option<Value>,
    pub test: Option<Value>,
    pub workers: Option<Value>,
}

/// The key naming a process's target in `lang`'s terms.
pub(crate) fn target_key(lang: ServiceLang) -> &'static str {
    match lang {
        ServiceLang::Go => "package",
        ServiceLang::Rust => "bin",
        ServiceLang::Python => "module",
        ServiceLang::TypeScript => "entry",
    }
}

const TARGET_KEYS: [&str; 4] = ["package", "bin", "module", "entry"];

/// Takes the process keys out of `obj`, a service config's top-level object,
/// refusing a target key of another language than `lang`'s, and `runtime`
/// outside TypeScript.
pub(crate) fn take(obj: &mut Map<String, Value>, lang: ServiceLang) -> Result<RawProcess, String> {
    let own = target_key(lang);
    for key in TARGET_KEYS {
        if key != own && obj.contains_key(key) {
            return Err(wrong_target(lang, key, ""));
        }
    }
    let runtime = obj.remove("runtime");
    if runtime.is_some() && lang != ServiceLang::TypeScript {
        return Err(format!(
            "\"runtime\" is only supported for TypeScript services, not {} services",
            lang_name(lang)
        ));
    }
    Ok(RawProcess {
        target: obj.remove(own),
        runtime,
        args: obj.remove("args"),
        start: obj.remove("start"),
        build: obj.remove("build"),
        dev: obj.remove("dev"),
        test: obj.remove("test"),
        workers: obj.remove("workers"),
    })
}

/// Resolves a service's processes and phases. `frontend` says it is a
/// TypeScript service hosting a frontend, whose phases default to its
/// package scripts (ADR 0002). `no_main` says its `api` is `false`: it has
/// no main process.
pub(crate) fn resolve(
    raw: RawProcess,
    lang: ServiceLang,
    frontend: bool,
    no_main: bool,
) -> Result<Phases, String> {
    let target = raw
        .target
        .map(|v| check_target(lang, v, &format!("\"{}\"", target_key(lang))))
        .transpose()?;
    let runtime = match raw.runtime {
        None => JsRuntime::default(),
        Some(v) => serde_json::from_value(v)
            .map_err(|_| "\"runtime\" must be \"node\" or \"bun\"".to_string())?,
    };
    if no_main {
        for (key, set) in [
            (target_key(lang), target.is_some()),
            ("args", raw.args.is_some()),
            ("start", raw.start.is_some()),
            ("dev", raw.dev.is_some()),
        ] {
            if set {
                return Err(format!(
                    "\"api\": false disables the service's main process, so \"{key}\" cannot be set at the top level; remove it or move it to a worker"
                ));
            }
        }
    }
    let args = raw
        .args
        .map(|v| strings(v, "\"args\""))
        .transpose()?
        .unwrap_or_default();
    let start = raw.start.map(|v| command(v, "\"start\"")).transpose()?;

    let (build, build_hooks, base_image) =
        build(raw.build, lang, frontend, target.as_deref(), runtime)?;
    let (run, dev_hooks) = match no_main {
        true => (RunConfig::None, Hooks::default()),
        false => dev(
            raw.dev,
            "\"dev\"",
            lang,
            frontend,
            target.as_deref(),
            runtime,
            &args,
            SERVICE_DEV_LEGACY,
        )?,
    };
    let (test, test_hooks) = test(raw.test, lang, frontend, SERVICE_TEST_LEGACY)?;
    let docker = (base_image.is_some() || start.is_some()).then_some(DockerConfig {
        base_image,
        entrypoint: start,
    });
    let workers = workers(raw.workers, lang, runtime)?;
    Ok(Phases {
        build,
        build_hooks,
        docker,
        run,
        dev_hooks,
        test,
        test_hooks,
        args,
        workers,
    })
}

/// A service's `build`: the build, its hooks, and its image's base.
fn build(
    value: Option<Value>,
    lang: ServiceLang,
    frontend: bool,
    target: Option<&str>,
    runtime: JsRuntime,
) -> Result<(BuildConfig, BuildHooks, Option<String>), String> {
    let mut obj = object(value, "\"build\"", "{ \"before\": \"make assets\" }")?;
    refuse_legacy(
        &obj,
        "\"build\"",
        &[
            (
                "type",
                "a build has no \"type\": its language's build runs unless \"cmd\" replaces it",
            ),
            ("prebuild", "\"prebuild\" is now \"before\""),
            ("postbuild", "\"postbuild\" is now \"after\""),
            (
                "output",
                "a build's output is started by the service's \"start\", a command",
            ),
            (
                "package",
                "a Go service's main package is its top-level \"package\"",
            ),
            (
                "entrypoints",
                "a TypeScript service's entry is its top-level \"entry\"",
            ),
            (
                "runtime",
                "a TypeScript service's runtime is its top-level \"runtime\"",
            ),
        ],
    )?;
    let hooks = BuildHooks {
        prebuild: take_hook(&mut obj, "\"build\"", "before")?,
        postbuild: take_hook(&mut obj, "\"build\"", "after")?,
    };
    let base_image = match obj.remove("docker") {
        None => None,
        Some(Value::Object(mut docker)) => {
            if docker.contains_key("entrypoint") {
                return Err(
                    "\"build\".\"docker\".\"entrypoint\" has been replaced by top-level \"start\""
                        .to_string(),
                );
            }
            let base = docker
                .remove("base_image")
                .map(|v| match v {
                    Value::String(s) if !s.trim().is_empty() => Ok(s),
                    _ => Err("\"build\".\"docker\".\"base_image\" must be an image name".to_string()),
                })
                .transpose()?;
            no_other_keys(&docker, "\"build\".\"docker\"", &["base_image"])?;
            base
        }
        Some(_) => {
            return Err(
                "\"build\".\"docker\" must be an object, e.g. { \"base_image\": \"gcr.io/distroless/static\" }"
                    .to_string(),
            )
        }
    };
    let cmd = obj
        .remove("cmd")
        .map(|v| command(v, "\"build\".\"cmd\""))
        .transpose()?;
    let config = match lang {
        ServiceLang::TypeScript => {
            let script = obj
                .remove("script")
                .map(|v| string(v, "\"build\".\"script\""))
                .transpose()?;
            let bundle = obj.remove("bundle");
            let hoist = obj
                .remove("hoist")
                .map(|v| strings(v, "\"build\".\"hoist\""))
                .transpose()?
                .unwrap_or_default();
            let install = take_install(&mut obj)?;
            no_other_keys(
                &obj,
                "\"build\"",
                &[
                    "before", "after", "docker", "cmd", "script", "bundle", "hoist", "install",
                ],
            )?;
            let chosen = [cmd.is_some(), script.is_some(), bundle.is_some()]
                .iter()
                .filter(|b| **b)
                .count();
            if chosen > 1 {
                return Err("\"build\" takes one of \"bundle\", \"script\" or \"cmd\"".to_string());
            }
            // Only a bundle's release assembles node_modules to hoist into.
            let bundles = cmd.is_none() && script.is_none() && !(frontend && bundle.is_none());
            if !hoist.is_empty() && !bundles {
                return Err(
                    "\"build\".\"hoist\" is only supported for bundle builds, not \"script\" or \"cmd\" builds"
                        .to_string(),
                );
            }
            match (cmd, script) {
                (Some(cmd), _) => {
                    if install.is_some() {
                        return Err(
                            "\"build\".\"install\" is only supported for bundle or script builds; a \"cmd\" build handles its own installation"
                                .to_string(),
                        );
                    }
                    BuildConfig::Custom(CustomCmd {
                        cmd,
                        ..Default::default()
                    })
                }
                (None, Some(script)) => BuildConfig::Script(ScriptBuild { script, install }),
                (None, None) if frontend && bundle.is_none() => BuildConfig::Script(ScriptBuild {
                    install,
                    ..ScriptBuild::default()
                }),
                (None, None) => {
                    let (external, inline) = bundle_options(bundle)?;
                    let ts = TsBuild {
                        entrypoints: target.map(str::to_string).into_iter().collect(),
                        hoist,
                        external,
                        inline,
                        runtime,
                        install,
                    };
                    validate_ts_inline(&ts)?;
                    BuildConfig::TypeScript(ts)
                }
            }
        }
        _ => {
            if obj.contains_key("install") {
                return Err(format!(
                    "\"build\".\"install\" is only supported for TypeScript services; {} builds handle dependencies automatically",
                    lang_name(lang)
                ));
            }
            for key in ["script", "bundle", "hoist"] {
                if obj.contains_key(key) {
                    return Err(format!(
                        "\"build\".\"{key}\" is only supported for TypeScript services; {} services use the default language build or \"cmd\"",
                        lang_name(lang)
                    ));
                }
            }
            no_other_keys(&obj, "\"build\"", &["before", "after", "docker", "cmd"])?;
            match (cmd, lang) {
                (Some(cmd), _) => BuildConfig::Custom(CustomCmd {
                    cmd,
                    ..Default::default()
                }),
                (None, ServiceLang::Go) => BuildConfig::Go(GoBuild {
                    package: target.unwrap_or(".").to_string(),
                }),
                (None, ServiceLang::Rust) => BuildConfig::Rust(RustBuild {
                    bin: target.map(str::to_string),
                }),
                (None, _) => BuildConfig::Python(PythonBuild::default()),
            }
        }
    };
    Ok((config, hooks, base_image))
}

/// Takes a TypeScript build's `install` out of `obj`, its `build`: `false`
/// for none, else the command that replaces the detected package manager's
/// install. Shared with the `encore.frontend.json` parser.
pub(crate) fn take_install(obj: &mut Map<String, Value>) -> Result<JsInstall, String> {
    Ok(match obj.remove("install") {
        None => None,
        Some(Value::Bool(false)) => Some(Vec::new()),
        Some(Value::Bool(true)) => {
            return Err(
                "\"build\".\"install\": true is not valid: omit it to use the detected package manager's install, or set it to false or a command"
                    .to_string(),
            )
        }
        Some(v) => Some(command(v, "\"build\".\"install\"")?),
    })
}

/// A TypeScript build's `bundle`: its `external` and `inline` packages.
fn bundle_options(value: Option<Value>) -> Result<(Vec<String>, Vec<String>), String> {
    let mut obj = object(
        value,
        "\"build\".\"bundle\"",
        "{ \"external\": [\"sharp\"] }",
    )?;
    if obj.contains_key("entrypoints") {
        return Err(
            "\"build\".\"bundle\".\"entrypoints\" has been replaced by top-level \"entry\" (and each worker sets its own \"entry\")"
                .to_string(),
        );
    }
    let mut list = |key: &str| {
        obj.remove(key)
            .map(|v| strings(v, &format!("\"build\".\"bundle\".\"{key}\"")))
            .transpose()
            .map(Option::unwrap_or_default)
    };
    let external = list("external")?;
    let inline = list("inline")?;
    no_other_keys(&obj, "\"build\".\"bundle\"", &["external", "inline"])?;
    Ok((external, inline))
}

/// That a TypeScript build's `inline` names only packages it may bundle:
/// none `external` names, and none the build always keeps out.
fn validate_ts_inline(ts: &TsBuild) -> Result<(), String> {
    for pkg in &ts.inline {
        if TS_ALWAYS_EXTERNAL.contains(&pkg.as_str()) {
            return Err(format!(
                "\"build\".\"bundle\".\"inline\" cannot include \"{pkg}\" because it must remain external"
            ));
        }
        if ts.external.contains(pkg) {
            return Err(format!(
                "\"build\".\"bundle\" names \"{pkg}\" in both inline and external"
            ));
        }
    }
    Ok(())
}

/// What a service process's `dev` used to take, and what replaced it.
const SERVICE_DEV_LEGACY: &[(&str, &str)] = &[
    (
        "type",
        "\"dev\" has no \"type\": its language's command runs unless \"cmd\" replaces it",
    ),
    (
        "build",
        "a step run before the process starts is \"before\", a shell command",
    ),
    (
        "package",
        "a Go process's main package is its \"package\", beside \"dev\"",
    ),
    (
        "bin",
        "a Rust process's binary is its \"bin\", beside \"dev\"",
    ),
    (
        "entry",
        "a process's target is beside \"dev\", as \"package\", \"bin\", \"module\" or \"entry\"",
    ),
];

/// A process's `dev` at `what` (`"dev"`, `"workers".x."dev"`): how `encore
/// run` starts it, and its hooks. `target` is the process's target, and
/// `args` its `args`, which the TypeScript `<runtime> <entry>` derived here
/// ends with (the daemon appends them to the other languages' commands, which
/// it derives itself). `legacy` is what it used to take, refused with why.
/// Shared with the `encore.frontend.json` parser, whose dev server is a
/// process with no target.
#[allow(clippy::too_many_arguments)]
pub(crate) fn dev(
    value: Option<Value>,
    what: &str,
    lang: ServiceLang,
    frontend: bool,
    target: Option<&str>,
    runtime: JsRuntime,
    args: &[String],
    legacy: &[(&str, &str)],
) -> Result<(RunConfig, Hooks), String> {
    let mut obj = object(value, what, "{ \"before\": \"docker compose up -d\" }")?;
    refuse_legacy(&obj, what, legacy)?;
    let hooks = Hooks {
        before: take_hook(&mut obj, what, "before")?,
        after: take_hook(&mut obj, what, "after")?,
    };
    let cmd = obj
        .remove("cmd")
        .map(|v| command(v, &format!("{what}.\"cmd\"")))
        .transpose()?;
    let script = match lang {
        ServiceLang::TypeScript => obj
            .remove("script")
            .map(|v| string(v, &format!("{what}.\"script\"")))
            .transpose()?,
        _ => None,
    };
    let known: &[&str] = match lang {
        ServiceLang::TypeScript => &["before", "after", "cmd", "script"],
        _ => &["before", "after", "cmd"],
    };
    no_other_keys(&obj, what, known)?;
    let run = match (cmd, script) {
        (Some(_), Some(_)) => return Err(format!("{what} takes \"script\" or \"cmd\", not both")),
        (Some(cmd), None) => RunConfig::Custom(CustomCmd {
            cmd,
            ..Default::default()
        }),
        (None, Some(script)) => RunConfig::Script(ScriptRun {
            script,
            build: None,
        }),
        (None, None) => match lang {
            ServiceLang::Go => RunConfig::Go(GoRun {
                package: target.unwrap_or(".").to_string(),
            }),
            ServiceLang::Rust => RunConfig::Rust(RustRun {
                bin: target.map(str::to_string),
            }),
            ServiceLang::Python => RunConfig::Python(PythonRun {
                entry: target.map(module_entry),
            }),
            ServiceLang::TypeScript if frontend => RunConfig::Script(ScriptRun::default()),
            ServiceLang::TypeScript => match target {
                Some(entry) => ts_entry_run(entry, runtime, args),
                // The entry Encore generates for an API framework service,
                // else the serve-stub.
                None => RunConfig::Custom(CustomCmd::default()),
            },
        },
    };
    Ok((run, hooks))
}

/// How a Python process's `module` is run: `python -m <module>`.
fn module_entry(module: &str) -> String {
    format!("-m {module}")
}

/// How `encore run` starts a TypeScript `entry`: with the runtime the
/// service is released with, and the process's `args` after it.
fn ts_entry_run(entry: &str, runtime: JsRuntime, args: &[String]) -> RunConfig {
    let program = match runtime {
        JsRuntime::Node => "node",
        JsRuntime::Bun => "bun",
    };
    let mut cmd = vec![program.to_string(), entry.to_string()];
    cmd.extend(args.iter().cloned());
    RunConfig::Custom(CustomCmd {
        cmd,
        ..Default::default()
    })
}

/// What a service's `test` used to take, and what replaced it.
const SERVICE_TEST_LEGACY: &[(&str, &str)] = &[
    (
        "type",
        "\"test\" has no \"type\": its language's runner runs unless \"cmd\" replaces it",
    ),
    (
        "package",
        "a Go service's test packages are \"packages\", a list of patterns",
    ),
];

/// A service's `test`: how `encore test` runs its tests, and its hooks.
/// `legacy` is what it used to take, refused with why. Shared with the
/// `encore.frontend.json` parser, whose `test` takes the same shape.
pub(crate) fn test(
    value: Option<Value>,
    lang: ServiceLang,
    frontend: bool,
    legacy: &[(&str, &str)],
) -> Result<(TestConfig, Hooks), String> {
    let what = "\"test\"";
    let mut obj = object(value, what, "{ \"cmd\": [\"make\", \"test\"] }")?;
    refuse_legacy(&obj, what, legacy)?;
    let hooks = Hooks {
        before: take_hook(&mut obj, what, "before")?,
        after: take_hook(&mut obj, what, "after")?,
    };
    let cmd = obj
        .remove("cmd")
        .map(|v| command(v, "\"test\".\"cmd\""))
        .transpose()?;
    let (script, packages) = match lang {
        ServiceLang::TypeScript => (
            obj.remove("script")
                .map(|v| string(v, "\"test\".\"script\""))
                .transpose()?,
            None,
        ),
        ServiceLang::Go => (
            None,
            obj.remove("packages")
                .map(|v| strings(v, "\"test\".\"packages\""))
                .transpose()?,
        ),
        _ => (None, None),
    };
    let known: &[&str] = match lang {
        ServiceLang::TypeScript => &["before", "after", "cmd", "script"],
        ServiceLang::Go => &["before", "after", "cmd", "packages"],
        _ => &["before", "after", "cmd"],
    };
    no_other_keys(&obj, what, known)?;
    if packages.as_ref().is_some_and(Vec::is_empty) {
        return Err(
            "\"test\".\"packages\" must not be empty; omit it to default to \"./...\"".to_string(),
        );
    }
    let config = match (cmd, script, packages) {
        (Some(_), Some(_), _) | (Some(_), _, Some(_)) => {
            return Err(format!(
                "\"test\" takes \"cmd\" or {}, not both",
                match lang {
                    ServiceLang::Go => "\"packages\"",
                    _ => "\"script\"",
                }
            ));
        }
        (Some(cmd), None, None) => TestConfig::Custom(CustomCmd {
            cmd,
            ..Default::default()
        }),
        (None, Some(script), _) => TestConfig::Script(ScriptTest { script }),
        (None, None, Some(packages)) => TestConfig::Go(GoTest { packages }),
        (None, None, None) => match lang {
            ServiceLang::TypeScript if frontend => TestConfig::Script(ScriptTest::default()),
            ServiceLang::TypeScript => TestConfig::TypeScript(TsTest::default()),
            ServiceLang::Rust => TestConfig::Rust(RustTest::default()),
            ServiceLang::Python => TestConfig::Python(PythonTest::default()),
            ServiceLang::Go => TestConfig::default_for(ServiceLang::Go),
        },
    };
    Ok((config, hooks))
}

/// A service's `workers`: an object of workers by name (ADR 0014), each
/// taking the main process's shape, returned in name order.
fn workers(
    value: Option<Value>,
    lang: ServiceLang,
    runtime: JsRuntime,
) -> Result<Vec<Worker>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let Value::Object(entries) = value else {
        return Err(format!(
            "\"workers\" must be an object of workers by name, e.g. {{ \"indexer\": {{ \"{}\": {} }} }}",
            target_key(lang),
            example_target(lang)
        ));
    };
    let mut workers = entries
        .into_iter()
        .map(|(name, value)| worker(name, value, lang, runtime))
        .collect::<Result<Vec<_>, _>>()?;
    workers.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(workers)
}

fn worker(
    name: String,
    value: Value,
    lang: ServiceLang,
    runtime: JsRuntime,
) -> Result<Worker, String> {
    if !crate::service::is_valid_name(&name) {
        return Err(crate::service::invalid_name_message("worker", &name));
    }
    let what = format!("\"workers\".{name}");
    let Value::Object(mut obj) = value else {
        return Err(format!("{what} must be an object"));
    };
    let own = target_key(lang);
    for key in TARGET_KEYS {
        if key != own && obj.contains_key(key) {
            return Err(wrong_target(lang, key, &format!("{what}.")));
        }
    }
    refuse_legacy(
        &obj,
        &what,
        &[
            ("run", "a worker's \"run\" is now its \"dev\""),
            (
                "docker",
                "a worker's \"docker\".\"entrypoint\" is now its \"start\"",
            ),
        ],
    )?;
    let target = obj
        .remove(own)
        .map(|v| check_target(lang, v, &format!("{what}.\"{own}\"")))
        .transpose()?;
    let doc = match obj.remove("description") {
        None => None,
        Some(Value::String(d)) => Some(d.trim().to_string()).filter(|d| !d.is_empty()),
        Some(_) => return Err(format!("{what}.\"description\" must be a string")),
    };
    let instances: WorkerInstances = match obj.remove("instances") {
        None => WorkerInstances::default(),
        Some(v) => serde_json::from_value(v)
            .map_err(|_| format!("{what}.\"instances\" must be \"any\" or \"one\""))?,
    };
    let shutdown_timeout_ms = obj
        .remove("shutdown_timeout")
        .map(|v| duration(v, &format!("{what}.\"shutdown_timeout\"")))
        .transpose()?;
    let args = obj
        .remove("args")
        .map(|v| strings(v, &format!("{what}.\"args\"")))
        .transpose()?
        .unwrap_or_default();
    let start = obj
        .remove("start")
        .map(|v| command(v, &format!("{what}.\"start\"")))
        .transpose()?;
    let dev_value = obj.remove("dev");
    no_other_keys(
        &obj,
        &what,
        &[
            own,
            "description",
            "instances",
            "shutdown_timeout",
            "args",
            "start",
            "dev",
        ],
    )?;
    let gives_command = dev_value
        .as_ref()
        .is_some_and(|d| d.get("cmd").is_some() || d.get("script").is_some());
    if target.is_none() && !gives_command {
        return Err(format!(
            "{what} must set \"{own}\": the code it runs, e.g. \"{own}\": {}, or a \"dev\" command",
            example_target(lang)
        ));
    }
    let (run, dev_hooks) = dev(
        dev_value,
        &format!("{what}.\"dev\""),
        lang,
        false,
        target.as_deref(),
        runtime,
        &args,
        SERVICE_DEV_LEGACY,
    )?;
    // A TypeScript worker with no entry and no command would be the service's
    // stub, which it isn't.
    let entry = match lang {
        ServiceLang::Python => target.as_deref().map(module_entry),
        _ => target,
    };
    Ok(Worker {
        name,
        doc,
        entry,
        run,
        dev_hooks,
        args,
        docker_entrypoint: start,
        instances,
        shutdown_timeout_ms,
    })
}

/// An example of a target in `lang`'s terms.
fn example_target(lang: ServiceLang) -> &'static str {
    match lang {
        ServiceLang::Go => "\"./cmd/indexer\"",
        ServiceLang::Rust => "\"indexer\"",
        ServiceLang::Python => "\"orders.indexer\"",
        ServiceLang::TypeScript => "\"src/indexer.ts\"",
    }
}

/// Why `key` is no target in `lang`'s terms; `at` prefixes the key.
fn wrong_target(lang: ServiceLang, key: &str, at: &str) -> String {
    format!(
        "{at}\"{key}\" is no {} target: a {} process runs its \"{}\" (e.g. \"{}\": {})",
        lang_name(lang),
        lang_name(lang),
        target_key(lang),
        target_key(lang),
        example_target(lang)
    )
}

/// Checks a target at `what` in `lang`'s terms.
fn check_target(lang: ServiceLang, value: Value, what: &str) -> Result<String, String> {
    let Value::String(target) = value else {
        return Err(format!("{what} must be a string"));
    };
    let target = target.trim().to_string();
    if target.is_empty() {
        return Err(format!("{what} must not be empty"));
    }
    // `main.py` is a dotted name too, but names the file, not a module.
    if lang == ServiceLang::Python && (!is_dotted_identifier(&target) || target.ends_with(".py")) {
        let suggestion = target
            .trim_end_matches(".py")
            .trim_start_matches("./")
            .replace(['/', '\\'], ".");
        let hint = match is_dotted_identifier(&suggestion) {
            true => format!(" (did you mean {suggestion:?}?)"),
            false => String::new(),
        };
        return Err(format!(
            "{what} must be a Python module name, run as `python -m <module>`, not a file path{hint}"
        ));
    }
    Ok(target)
}

/// A dotted Python module name: identifiers joined by `.`.
fn is_dotted_identifier(s: &str) -> bool {
    !s.is_empty()
        && s.split('.').all(|part| {
            let mut chars = part.chars();
            matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
}

fn lang_name(lang: ServiceLang) -> &'static str {
    match lang {
        ServiceLang::Go => "Go",
        ServiceLang::Rust => "Rust",
        ServiceLang::Python => "Python",
        ServiceLang::TypeScript => "TypeScript",
    }
}

/// `value` at `what` as an object; absent, an empty one.
pub(crate) fn object(
    value: Option<Value>,
    what: &str,
    example: &str,
) -> Result<Map<String, Value>, String> {
    match value {
        None => Ok(Map::new()),
        Some(Value::Object(obj)) => Ok(obj),
        Some(_) => Err(format!("{what} must be an object, e.g. {example}")),
    }
}

/// Refuses the first of `legacy`'s keys `obj` has, with its message.
pub(crate) fn refuse_legacy(
    obj: &Map<String, Value>,
    what: &str,
    legacy: &[(&str, &str)],
) -> Result<(), String> {
    for (key, why) in legacy {
        if obj.contains_key(*key) {
            return Err(format!("{what}.\"{key}\" is no longer supported: {why}"));
        }
    }
    Ok(())
}

/// Refuses a key of `obj` not in `known`, suggesting the nearest.
pub(crate) fn no_other_keys(
    obj: &Map<String, Value>,
    what: &str,
    known: &[&str],
) -> Result<(), String> {
    let Some(key) = obj.keys().find(|k| !known.contains(&k.as_str())) else {
        return Ok(());
    };
    let hint = nearest(key, known)
        .map(|n| format!(" (did you mean \"{n}\"?)"))
        .unwrap_or_default();
    let expected = known
        .iter()
        .map(|k| format!("\"{k}\""))
        .collect::<Vec<_>>()
        .join(", ");
    Err(format!(
        "unknown key \"{key}\" in {what}{hint}; expected one of {expected}"
    ))
}

/// The candidate nearest to `name`, when close enough to be a typo.
pub(crate) fn nearest<'a>(name: &str, candidates: &[&'a str]) -> Option<&'a str> {
    candidates
        .iter()
        .map(|c| (edit_distance(name, c), *c))
        .filter(|(d, c)| *d <= (name.len().max(c.len()) / 3).max(1))
        .min()
        .map(|(_, c)| c)
}

fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cur = row[j + 1];
            row[j + 1] = (prev + usize::from(ca != *cb)).min(row[j] + 1).min(cur + 1);
            prev = cur;
        }
    }
    row[b.len()]
}

/// Takes `obj`'s hook `key` (`before`, `after`) at `what`.
pub(crate) fn take_hook(
    obj: &mut Map<String, Value>,
    what: &str,
    key: &str,
) -> Result<Option<crate::ir::Hook>, String> {
    obj.remove(key)
        .map(|v| crate::service::hook(&format!("{what}.\"{key}\""), v))
        .transpose()
}

/// A command: a program and its arguments, at least the program.
pub(crate) fn command(value: Value, what: &str) -> Result<Vec<String>, String> {
    let argv = strings(value, what)?;
    match argv.first() {
        Some(program) if !program.trim().is_empty() => Ok(argv),
        _ => Err(format!(
            "{what} must be a command: a program and its arguments, e.g. [\"npm\", \"run\", \"build\"]"
        )),
    }
}

pub(crate) fn strings(value: Value, what: &str) -> Result<Vec<String>, String> {
    let Value::Array(items) = value else {
        return Err(format!("{what} must be a list of strings"));
    };
    items
        .into_iter()
        .map(|v| match v {
            Value::String(s) => Ok(s),
            _ => Err(format!("{what} must be a list of strings")),
        })
        .collect()
}

pub(crate) fn string(value: Value, what: &str) -> Result<String, String> {
    match value {
        Value::String(s) if !s.trim().is_empty() => Ok(s),
        _ => Err(format!("{what} must be a non-empty string")),
    }
}

fn duration(value: Value, what: &str) -> Result<u64, String> {
    let text = match &value {
        Value::String(s) => s.as_str(),
        _ => "",
    };
    crate::rs::litparse::parse_duration_ms(text)
        .filter(|ms| *ms > 0)
        .ok_or_else(|| format!("{what} {value} is not a duration, such as \"30s\" or \"10m\""))
}
