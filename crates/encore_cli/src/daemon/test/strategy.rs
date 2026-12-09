//! Test strategies: how a service's tests are run by `encore test`, keyed on its
//! language (from its `encore.service.json` `test` config). A system test
//! suite's are run the same way, from its `encore.systest.json`: a suite is
//! one more target, selected by the same expressions.
//!
//! Symmetric with the build/run strategies. Resolving a
//! [`TestConfig`](encore_parser::ir::TestConfig) yields the command the test
//! runner spawns in the service's `root_dir` (`go test`, `cargo test`, `pytest`
//! through the detected Python package manager, or a custom command).
//! `encore test` with an explicit command bypasses this entirely; with no
//! command it derives one per selected service via [`resolve_test_commands`].
//!
//! For `encore test --report-dir`, a strategy also makes its runner leave
//! machine-readable results (see [`Reporting`]) and says which files that will
//! be, in [`TestOutputs`]; `crate::test_report` collects them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use encore_lib::svcset;
use encore_parser::ir::{ServiceLang, Severity, TestConfig};

use crate::daemon::parser::Snapshot;
use crate::daemon::workspace::Registry;
use crate::daemon::{js, js_install, python};

/// The environment variable naming the directory a service's tests report
/// to, its own under the report directory, for every strategy that reports
/// (see [`report_env`]). The name is Encore v1's, so a test script configured
/// for v1 reports unchanged.
pub(crate) const REPORT_DIR_ENV: &str = "ENCORE_TEST_REPORT_DIR";

/// Set to `1` beside [`REPORT_DIR_ENV`] when coverage is wanted too, so a
/// runner need not measure coverage for every report.
const COVERAGE_ENV: &str = "ENCORE_TEST_COVERAGE";

/// The lcov file a runner writes in its service's directory. `python_runner.py`
/// writes it by this name.
const LCOV_FILE: &str = "coverage.lcov";

/// What the test run knows that a service's own config does not.
pub(crate) struct TestCtx<'a> {
    /// The service's name.
    pub service: &'a str,
    /// Whether these are a system test suite's tests rather than a
    /// service's: tests of the app's services, which run in other processes.
    pub suite: bool,
    /// The service's root directory — where its test command runs.
    pub root_dir: &'a Path,
    /// The `-mod` flag Go tests are built with, if any (see
    /// [`go_mod_flag`](crate::daemon::build::go_mod_flag)).
    pub go_mod: Option<&'static str>,
    /// Where the service's results go, when they are wanted.
    pub reporting: Option<Reporting<'a>>,
    /// The Encore CLI, which reports for a runner that cannot itself
    /// (`encore go-test-report`).
    pub encore: &'a Path,
}

/// What `encore test --report-dir` wants of one service's tests.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Reporting<'a> {
    /// The service's own directory under the report directory, which the CLI
    /// empties and creates before the tests run.
    pub dir: &'a Path,
    /// Measure line coverage too.
    pub coverage: bool,
}

/// A service's test command and the environment it needs.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct TestCommand {
    /// Program + args; empty when the service has no test command.
    pub argv: Vec<String>,
    pub env: BTreeMap<String, String>,
    /// Flags its Node.js processes need, added to the `NODE_OPTIONS` they
    /// would get otherwise ([`add_node_options`]).
    pub node_options: Vec<&'static str>,
    /// The results the command writes for [`TestCtx::reporting`]; the default
    /// (none) for a strategy that cannot produce them yet.
    pub outputs: TestOutputs,
    /// Why running the command would only run `encore test` again, when it
    /// would (see [`runs_encore_test`]).
    pub recursive: Option<String>,
}

impl TestCommand {
    /// A command that needs no environment of its own.
    fn plain(argv: Vec<String>) -> Self {
        Self {
            argv,
            ..Default::default()
        }
    }
}

/// The files a test command writes for reporting. A command that fails early
/// may write none of them.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct TestOutputs {
    /// The runner's name, e.g. `pytest`; empty when the command writes nothing.
    pub runner: String,
    /// A JUnit XML report.
    pub junit: Option<PathBuf>,
    /// Line coverage, in lcov's format.
    pub lcov: Option<PathBuf>,
    /// What the command writes is up to its runner's configuration, not the
    /// strategy (a JavaScript test script): the reports are found in the
    /// service's directory after the run, and [`junit`](Self::junit) and
    /// [`lcov`](Self::lcov) are where several found are merged to.
    pub search: bool,
}

/// How a service's tests are run, in its `root_dir`. An empty command means
/// "no test command".
pub(crate) trait TestStrategy: Send + Sync {
    fn command(&self, cx: &TestCtx<'_>) -> TestCommand;
}

/// The name of a [`TestConfig`]'s language, as `encore test` reports it.
fn language(cfg: &TestConfig) -> &'static str {
    match cfg {
        TestConfig::Go(_) => "go",
        TestConfig::Rust(_) => "rust",
        TestConfig::Python(_) => "python",
        TestConfig::TypeScript(_) => "typescript",
        TestConfig::Script(_) => "script",
        TestConfig::Custom(_) => "custom",
    }
}

/// Resolve a [`TestConfig`] to the strategy that runs it.
fn test_strategy(cfg: &TestConfig) -> Box<dyn TestStrategy> {
    match cfg {
        TestConfig::Go(g) => Box::new(GoTest(g.clone())),
        TestConfig::Rust(r) => Box::new(RustTest(r.clone())),
        TestConfig::Python(p) => Box::new(PythonTest(p.clone())),
        TestConfig::TypeScript(t) => Box::new(TsTest(t.clone())),
        TestConfig::Script(s) => Box::new(ScriptTest(s.clone())),
        TestConfig::Custom(c) => Box::new(CustomTest(c.clone())),
    }
}

/// Runs `go test` on the configured packages. go test writes no JUnit, so
/// reporting runs it with `-json` through `encore go-test-report`, which turns
/// the events into JUnit; with coverage, go test writes a cover profile,
/// which that converts to lcov. The profile counts how often each block ran
/// in the atomic mode, the one `-race` (as in `GOFLAGS`) allows.
struct GoTest(encore_parser::ir::GoTest);
impl TestStrategy for GoTest {
    fn command(&self, cx: &TestCtx<'_>) -> TestCommand {
        let mut argv = vec!["go".to_string(), "test".to_string()];
        argv.extend(crate::daemon::build::go_link_args(false));
        argv.extend(cx.go_mod.map(str::to_string));
        let mut command = TestCommand::plain(argv);
        if let Some(reporting) = cx.reporting {
            let junit = reporting.dir.join("junit.xml");
            let mut wrapper = vec![
                cx.encore.to_string_lossy().into_owned(),
                "go-test-report".to_string(),
                "--service".to_string(),
                cx.service.to_string(),
                format!("--junit={}", junit.display()),
            ];
            command.argv.push("-json".to_string());
            if reporting.coverage {
                let profile = reporting.dir.join("coverage.out");
                let lcov = reporting.dir.join(LCOV_FILE);
                wrapper.extend([
                    format!("--coverprofile={}", profile.display()),
                    format!("--lcov={}", lcov.display()),
                ]);
                command.argv.extend([
                    format!("-coverprofile={}", profile.display()),
                    "-covermode=atomic".to_string(),
                ]);
                command.outputs.lcov = Some(lcov);
            }
            wrapper.push("--".to_string());
            command.argv.splice(..0, wrapper);
            command.outputs.runner = "go test".to_string();
            command.outputs.junit = Some(junit);
            report_env(&mut command, reporting);
        }
        // go test keeps a package's result for as long as the package and
        // the files it reads are the same. A suite's tests are of what the
        // services do, which is no part of the suite's packages: a kept
        // result would say a service still passes after it changed.
        if cx.suite {
            command.argv.push("-count=1".to_string());
        }
        command.argv.extend(self.0.packages.iter().cloned());
        command
    }
}

struct RustTest(encore_parser::ir::RustTest);
impl TestStrategy for RustTest {
    fn command(&self, cx: &TestCtx<'_>) -> TestCommand {
        let mut argv = vec!["cargo".to_string(), "test".to_string()];
        argv.extend(crate::daemon::rust::features_arg(cx.root_dir, &["local"]));
        TestCommand::plain(argv)
    }
}

/// Runs pytest through `python_runner.py`. Reporting uses pytest's own JUnit
/// writer, with the suite named for the service, and coverage.py, which the
/// runner drives when the service's environment has it, writing [`LCOV_FILE`]
/// in the directory [`report_env`] names.
struct PythonTest(#[allow(dead_code)] encore_parser::ir::PythonTest);
impl TestStrategy for PythonTest {
    fn command(&self, cx: &TestCtx<'_>) -> TestCommand {
        let mut command =
            TestCommand::plain(python::PythonTool::detect(cx.root_dir).pytest_command());
        let Some(reporting) = cx.reporting else {
            return command;
        };
        let junit = reporting.dir.join("junit.xml");
        command.argv.extend([
            format!("--junitxml={}", junit.display()),
            "-o".to_string(),
            format!("junit_suite_name={}", cx.service),
        ]);
        command.outputs.runner = "pytest".to_string();
        command.outputs.junit = Some(junit);
        if reporting.coverage {
            command.outputs.lcov = Some(reporting.dir.join(LCOV_FILE));
        }
        report_env(&mut command, reporting);
        command
    }
}

/// Runs the `test` script in `package.json`; see [`js_test_command`].
struct TsTest(#[allow(dead_code)] encore_parser::ir::TsTest);
impl TestStrategy for TsTest {
    fn command(&self, cx: &TestCtx<'_>) -> TestCommand {
        js_test_command(cx, "test")
    }
}

/// Runs the configured `package.json` script (the frontend default); see
/// [`js_test_command`].
struct ScriptTest(encore_parser::ir::ScriptTest);
impl TestStrategy for ScriptTest {
    fn command(&self, cx: &TestCtx<'_>) -> TestCommand {
        js_test_command(cx, &self.0.script)
    }
}

/// Runs the `package.json` script named `script` through the detected package
/// manager, told where the SDK's native runtime is, as `encore run` tells a
/// service. No such script means "no test command".
///
/// The script is the app's, so its runner's configuration decides what it
/// reports: reporting tells it the service's directory ([`report_env`]), and
/// what it writes there is found after the run.
fn js_test_command(cx: &TestCtx<'_>, script: &str) -> TestCommand {
    let Some(text) = js::package_script(cx.root_dir, script) else {
        return TestCommand::default();
    };
    let mut command = TestCommand::plain(js::JsTool::detect(cx.root_dir).script_command(script));
    if runs_encore_test(&text) {
        command.recursive = Some(format!(
            "its \"{script}\" script in package.json runs `encore test`, which runs that script \
             again; set the script to the test runner itself, such as \"vitest run\""
        ));
    }
    crate::ts_runtime_env::configure_ts_runtime(&mut command.env);
    // Jest loads modules itself, and only loads an ES module, as the SDK
    // is, with Node's VM modules.
    if script_words(&text).any(|word| word == "jest") {
        command.node_options.push(VM_MODULES_FLAG);
    }
    let Some(reporting) = cx.reporting else {
        return command;
    };
    report_env(&mut command, reporting);
    command.outputs = TestOutputs {
        runner: script_runner(&text)
            .map(str::to_string)
            .unwrap_or_else(|| command.argv.join(" ")),
        junit: Some(reporting.dir.join("junit.xml")),
        lcov: reporting.coverage.then(|| reporting.dir.join(LCOV_FILE)),
        search: true,
    };
    command
}

/// Tells a reporting command's processes what is wanted of them, whatever
/// the language: the service's directory ([`REPORT_DIR_ENV`]), and whether
/// coverage is wanted too ([`COVERAGE_ENV`]). A runner Encore drives reads
/// them (`python_runner.py`); so may a test script, or a test that writes a
/// report of its own.
fn report_env(command: &mut TestCommand, reporting: Reporting<'_>) {
    command.env.insert(
        REPORT_DIR_ENV.to_string(),
        reporting.dir.to_string_lossy().into_owned(),
    );
    if reporting.coverage {
        command
            .env
            .insert(COVERAGE_ENV.to_string(), "1".to_string());
    }
}

/// Whether a `package.json` script that `encore test` runs would run `encore
/// test` again, and so itself without end, as far as its text says: it runs
/// `encore test` with no command and no selection of services. With a command
/// (`encore test vitest run`), `encore test` runs that rather than the
/// script; with a selection, whether the script's own target is in it is not
/// known here.
fn runs_encore_test(script: &str) -> bool {
    // Each simple command of the script, as its words.
    script
        .split(|c: char| "&|;()\n".contains(c))
        .any(|command| {
            let mut words = command
                .split_whitespace()
                .map(|w| w.trim_matches(['"', '\'']))
                // Past whatever starts it (`npx`, `dotenv --`), to `encore`.
                .skip_while(|w| {
                    let program = w.rsplit(['/', '\\']).next().unwrap_or(w);
                    !matches!(program, "encore" | "encore.exe")
                })
                .skip(1);
            if words.next() != Some("test") {
                return false;
            }
            // What follows: only flags that neither select services nor are
            // followed by a command.
            while let Some(word) = words.next() {
                match word {
                    "-c" | "--concurrency" | "--report-dir" => {
                        words.next();
                    }
                    _ if word.starts_with("-s") || word.starts_with("--services") => return false,
                    _ if word.starts_with('-') => {}
                    _ => return false,
                }
            }
            true
        })
}

/// The Node.js flag that lets Jest load ES modules.
const VM_MODULES_FLAG: &str = "--experimental-vm-modules";

/// Adds `flags` to the `NODE_OPTIONS` a test command gets in `target_env`:
/// those its `.env` files set, else those of the caller's environment `env`
/// (the `.env` files leave out what the caller sets), with each flag they
/// don't have already after them.
fn add_node_options(
    target_env: &mut BTreeMap<String, String>,
    env: &BTreeMap<String, String>,
    flags: &[&str],
) {
    const NODE_OPTIONS: &str = "NODE_OPTIONS";
    let current = target_env
        .get(NODE_OPTIONS)
        .or_else(|| env.get(NODE_OPTIONS))
        .cloned()
        .unwrap_or_default();
    let mut options = current.clone();
    for flag in flags {
        if current.split_whitespace().any(|option| option == *flag) {
            continue;
        }
        if !options.is_empty() {
            options.push(' ');
        }
        options.push_str(flag);
    }
    if options != current {
        target_env.insert(NODE_OPTIONS.to_string(), options);
    }
}

/// The words of a `package.json` script, each program by its file name:
/// `./node_modules/.bin/vitest` is `vitest`.
fn script_words(script: &str) -> impl Iterator<Item = &str> {
    script
        .split(|c: char| c.is_whitespace() || "&|;()".contains(c))
        .filter(|w| !w.is_empty())
        .map(|w| w.rsplit(['/', '\\']).next().unwrap_or(w))
}

/// The test runner a `package.json` script starts, as far as its text says:
/// the first one it names.
fn script_runner(script: &str) -> Option<&'static str> {
    let words: Vec<&str> = script_words(script).collect();
    words.iter().enumerate().find_map(|(i, word)| {
        let next = words.get(i + 1).copied();
        match *word {
            "vitest" => Some("vitest"),
            "jest" => Some("jest"),
            "mocha" => Some("mocha"),
            "bun" if next == Some("test") => Some("bun test"),
            "node" if words[i + 1..].contains(&"--test") => Some("node --test"),
            _ => None,
        }
    })
}

struct CustomTest(encore_parser::ir::CustomCmd);
impl TestStrategy for CustomTest {
    fn command(&self, _cx: &TestCtx<'_>) -> TestCommand {
        TestCommand::plain(self.0.cmd.clone())
    }
}

/// A resolved per-service test command: what to run, and where.
#[derive(Debug, Clone)]
pub(crate) struct TestTarget {
    /// The service's name, or the suite's.
    pub service: String,
    /// Whether it is a system test suite, whose tests run as no service.
    pub suite: bool,
    /// The service's root directory (the working directory for its test runner).
    pub root_dir: PathBuf,
    /// The command (program + args); empty when the service has no test command.
    pub command: Vec<String>,
    /// The environment the command needs on top of the CLI's own: what the
    /// app's `.env` files set for the service but for what the CLI's own
    /// environment sets, which wins, each secret they read in place; and over
    /// it, what its strategy sets.
    pub env: BTreeMap<String, String>,
    /// The language of the service's test strategy (see [`language`]).
    pub language: String,
    /// Where the service's results go and which ones its command writes, when
    /// reporting was asked for.
    pub reports: Option<TargetReports>,
    /// The service's (or frontend's) `test.before` and `test.after`, run
    /// around its command (see [`crate::test_hooks`]). None for a suite.
    pub hooks: encore_parser::ir::Hooks,
    /// Why its tests fail without running, when they cannot: its packages
    /// could not be installed.
    pub failed: Option<String>,
    /// Why running its command would only run `encore test` again, when it
    /// would: it fails its tests, unless the caller runs a command of its
    /// own in its place.
    pub recursive: Option<String>,
}

/// A service's results under the report directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TargetReports {
    /// The service's own directory under the report directory.
    pub dir: PathBuf,
    pub outputs: TestOutputs,
}

/// What `encore test --report-dir` asks the daemon for.
#[derive(Debug, Clone)]
pub(crate) struct ReportRequest {
    /// The report directory, absolute.
    pub dir: PathBuf,
    pub coverage: bool,
}

/// Resolves each service's test command via its strategy, from the app's
/// parse of its checkout (see [`Registry::read`]), optionally restricted to
/// the services selected by `service_set`, with what preparing them did that
/// the caller is told of, a line each. Backs `Workspaces.GetTestCommands`,
/// which `encore test` asks.
pub(crate) async fn resolve_test_commands(
    workspaces: &Arc<Registry>,
    app_root: &Path,
    service_set: Option<svcset::Expr>,
    reporting: Option<ReportRequest>,
    env: BTreeMap<String, String>,
    secrets: encore_lib::secrets_user::UserSecrets,
) -> anyhow::Result<(Vec<TestTarget>, Vec<String>)> {
    let snapshot = workspaces
        .read(app_root, Snapshot::of)
        .await
        .map_err(|status| anyhow::anyhow!("{}", status.message()))?;
    let app_root = app_root.to_path_buf();
    // Writing the generated clients and preparing Go workspaces: off the
    // async workers.
    tokio::task::spawn_blocking(move || {
        test_commands(
            snapshot,
            &app_root,
            service_set.as_ref(),
            reporting.as_ref(),
            &env,
            &secrets,
        )
    })
    .await
    .context("test command task panicked")?
}

/// Each selected service's test command, from `snapshot` of the app's parse,
/// and the notes for the caller. `env` is the caller's environment, and
/// `secrets` the values tests are given, which the `.env` values a command
/// gets read.
fn test_commands(
    snapshot: Snapshot,
    app_root: &Path,
    service_set: Option<&svcset::Expr>,
    reporting: Option<&ReportRequest>,
    env: &BTreeMap<String, String>,
    secrets: &encore_lib::secrets_user::UserSecrets,
) -> anyhow::Result<(Vec<TestTarget>, Vec<String>)> {
    anyhow::ensure!(
        !snapshot.empty,
        "no source files found in {}",
        app_root.display()
    );
    // Tests compile against the generated clients, so generate them before
    // the test commands run; what cannot be generated is one of the app's
    // errors.
    let mut snapshot = snapshot;
    let generated = crate::daemon::clients::generate(&mut snapshot);
    let out = snapshot.output;
    let errors = out
        .diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .count();
    anyhow::ensure!(
        errors == 0,
        "the application has {errors} error(s); fix them before running tests"
    );
    let generated = generated.expect("a clean parse's clients are generated");

    // This runs in the daemon: what the caller should hear of goes back in
    // the notes.
    let mut notes: Vec<String> = crate::daemon::clients::sync(&out, &generated)
        .warnings
        .into_iter()
        .map(|w| format!("generated clients: {w}"))
        .collect();

    let meta = encore_parser::app_metadata_to_proto(
        &out.metadata,
        &out.usage_records,
        &out.service_refs,
        &out.env_vars,
        &out.definitions,
    );
    // A hidden suite is the run's that put it there (an overlay's, see
    // `Parse::overlay`): it runs only when it is what is asked for, by name.
    let asked = match service_set {
        Some(svcset::Expr::Name { name, .. }) => Some(name.as_str()),
        _ => None,
    };
    let suites: Vec<&encore_parser::ir::Suite> = out
        .metadata
        .suites
        .iter()
        .filter(|suite| !suite.hidden || asked == Some(suite.name.as_str()))
        .collect();
    // Evaluate the selection against the parsed app: its services, and its
    // system test suites beside them.
    let selected: Option<Vec<String>> = match service_set {
        Some(expr) => {
            let lang = |lang: ServiceLang| match lang {
                ServiceLang::Go => encore_lib::metapb::Lang::Go,
                ServiceLang::TypeScript => encore_lib::metapb::Lang::Typescript,
                ServiceLang::Python => encore_lib::metapb::Lang::Python,
                ServiceLang::Rust => encore_lib::metapb::Lang::Rust,
            };
            let suites: Vec<svcset::Suite<'_>> = suites
                .iter()
                .map(|suite| svcset::Suite {
                    name: &suite.name,
                    lang: lang(suite.lang),
                    services: out
                        .metadata
                        .suite_usage
                        .iter()
                        .find(|usage| usage.suite == suite.name)
                        .map(|usage| usage.services.as_slice())
                        .unwrap_or_default(),
                    frontend: false,
                })
                // A frontend's own tests are of the frontend alone: they
                // reach no service.
                .chain(out.metadata.frontends.iter().map(|frontend| svcset::Suite {
                    name: &frontend.name,
                    lang: lang(frontend.lang),
                    services: &[],
                    frontend: true,
                }))
                .collect();
            let names = svcset::eval_with_suites(expr, &meta.data, &suites)
                .map_err(|e| anyhow::anyhow!("invalid service selection: {e}"))?;
            anyhow::ensure!(
                !names.is_empty(),
                "no services, system test suites or frontends match the selection"
            );
            Some(names)
        }
        None => None,
    };
    let is_selected = |name: &String| selected.as_ref().is_none_or(|names| names.contains(name));

    // Each selected service's dependency on the SDK made this Encore's before
    // its tests run; one on a newer SDK fails them. And the JavaScript
    // packages of each that a build installs, in place: a fresh checkout has
    // none. Only those that are missing, though, rather than installing them
    // on every run as a build does: tests run often, and an install from a
    // lockfile can empty the `node_modules` that a running app is using.
    let suite_packages = suites
        .iter()
        .filter(|suite| suite.lang == ServiceLang::TypeScript)
        .map(|suite| js_install::Service {
            name: &suite.name,
            root_dir: Path::new(&suite.root_dir),
            install: &None,
            stale: false,
        });
    let packages = out
        .metadata
        .services
        .iter()
        .filter_map(js_install::of_service)
        .chain(
            out.metadata
                .frontends
                .iter()
                .filter_map(js_install::of_frontend),
        )
        .chain(suite_packages)
        .filter(|package| {
            selected
                .as_ref()
                .is_none_or(|names| names.iter().any(|n| n == package.name))
        })
        .collect();
    let prepared = crate::sdk_deps::align_and_install(
        app_root,
        crate::sdk_deps::services(&out.metadata.services)
            .chain(
                suites
                    .iter()
                    .map(|suite| crate::sdk_deps::ServiceDir::of_suite(suite)),
            )
            .filter(|dir| {
                selected
                    .as_ref()
                    .is_none_or(|names| names.iter().any(|n| n == dir.name))
            }),
        packages,
        Some(env),
    );
    anyhow::ensure!(prepared.errors.is_empty(), "{}", prepared.errors.join("\n"));
    // What could not be installed fails the tests that need it, and no others.
    let not_installed: BTreeMap<&str, &str> = prepared
        .not_installed
        .iter()
        .flat_map(|n| n.services.iter().map(|svc| (svc.as_str(), n.why.as_str())))
        .collect();

    // What the selected services' tests load or build against, installed now
    // if it isn't at hand: a test process finds it as `encore run`'s does.
    let mut runtimes: Vec<&str> = out
        .metadata
        .services
        .iter()
        .filter(|svc| is_selected(&svc.name))
        .flat_map(crate::components::runtimes::for_ir)
        .collect();
    runtimes.sort_unstable();
    runtimes.dedup();
    for runtime in runtimes {
        // Said, not failed: a test that loads no SDK runs without it.
        if let Err(err) = crate::components::runtimes::ensure_blocking(runtime) {
            notes.push(format!("{runtime}: {err}"));
        }
    }

    // The daemon is the CLI's own binary.
    let encore = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("encore"));
    let mut targets = Vec::new();
    // The services' tests, then the frontends' own, then the system test
    // suites'. A frontend's tests are of the frontend alone, as a service's
    // are of the service: they need none of the app, and run as any tests
    // of its language do.
    let no_hooks = encore_parser::ir::Hooks::default();
    let services = out.metadata.services.iter().map(|svc| {
        (
            &svc.name,
            &svc.root_dir,
            &svc.test,
            &svc.test_hooks,
            "service",
        )
    });
    let frontends = out.metadata.frontends.iter().map(|frontend| {
        (
            &frontend.name,
            &frontend.root_dir,
            &frontend.test,
            &frontend.test_hooks,
            "frontend",
        )
    });
    let suites = suites.iter().map(|suite| {
        (
            &suite.name,
            &suite.root_dir,
            &suite.test,
            &no_hooks,
            "system test suite",
        )
    });
    for (name, root, test, hooks, what) in services
        .chain(frontends)
        .chain(suites)
        .filter(|(name, ..)| is_selected(name))
    {
        let suite = what == "system test suite";
        let root_dir = Path::new(root);
        let hidden = out
            .metadata
            .suites
            .iter()
            .find(|s| suite && s.hidden && s.name == *name);
        let report_dir = reporting.map(|r| r.dir.join(name));
        // Only a service's tests get the service's own values, and its
        // secrets: any other target's run as no service.
        let mut target_env = test_dotenv(
            &meta.data,
            &out.metadata.dotenv,
            name,
            (what == "service").then_some(name.as_str()),
            env,
            secrets,
            &mut notes,
        );
        // A hidden Go suite's module is Encore's own, written for the run, with
        // what the app's requires: the test can import what that doesn't need,
        // and nobody else is there to add it.
        let go_mod = match hidden {
            Some(_) => Some("-mod=mod"),
            None => crate::daemon::build::go_mod_flag(root_dir, |key| {
                let value = env.get(key).or_else(|| target_env.get(key));
                value.map(std::ffi::OsString::from)
            }),
        };
        let cmd = test_strategy(test).command(&TestCtx {
            service: name,
            suite,
            root_dir,
            go_mod,
            reporting: report_dir
                .as_deref()
                .zip(reporting)
                .map(|(dir, r)| Reporting {
                    dir,
                    coverage: r.coverage,
                }),
            encore: &encore,
        });
        target_env.extend(cmd.env);
        add_node_options(&mut target_env, env, &cmd.node_options);
        // A hidden TypeScript suite runs its runner itself, rather than a
        // `package.json` script: told where the runtime is as a script is.
        if hidden.is_some_and(|s| s.lang == ServiceLang::TypeScript) {
            crate::ts_runtime_env::configure_ts_runtime(&mut target_env);
        }
        targets.push(TestTarget {
            service: name.clone(),
            suite,
            root_dir: root_dir.to_path_buf(),
            command: cmd.argv,
            env: target_env,
            language: language(test).to_string(),
            reports: report_dir.map(|dir| TargetReports {
                dir,
                outputs: cmd.outputs,
            }),
            hooks: hooks.clone(),
            failed: not_installed
                .get(name.as_str())
                .map(|why| format!("installing its packages failed: {why}")),
            recursive: cmd.recursive,
        });
    }

    Ok((targets, notes))
}

/// What the app's `.env` files (`dotenv`, the parse's) set for the test
/// command of `target`, each secret a value reads in place as `secrets` holds
/// it for the service ([`crate::daemon::resolve_dotenv`]), but for the names
/// the caller's environment `env` sets, which wins. `service` is the target
/// when it is a service, and `None` when its tests run as no service, as a
/// system test suite's do: it gets the app root's values alone, and no
/// secrets. A value reading a secret that has no value, or any secret when
/// there is no service, is left out, with a note.
fn test_dotenv(
    meta: &encore_lib::metapb::Data,
    dotenv: &[encore_parser::ir::DotEnvVar],
    target: &str,
    service: Option<&str>,
    env: &BTreeMap<String, String>,
    secrets: &encore_lib::secrets_user::UserSecrets,
    notes: &mut Vec<String>,
) -> BTreeMap<String, String> {
    let dotenv = encore_parser::dotenv::environment(dotenv, service);
    let (dotenv, left_out) =
        crate::daemon::resolve_dotenv(Some(meta), service, dotenv, Some(secrets));
    for (variable, secret) in left_out.into_iter().filter(|(v, _)| !env.contains_key(v)) {
        notes.push(match service {
            Some(_) => format!(
                "{target}: {variable} is left out of its tests' environment: the secret {secret} \
                 has no value for tests here"
            ),
            None => format!(
                "{target}: {variable} is left out of its tests' environment: it reads the secret \
                 {secret}, which only a service's tests are given through `.env` files"
            ),
        });
    }
    dotenv
        .into_iter()
        .filter(|(name, _)| !env.contains_key(name))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_test_command_gets_the_dotenv_values_with_their_secrets_under_the_callers() {
        use encore_lib::dotenv::{Part, Value};
        use encore_parser::ir::{DotEnvValue, DotEnvVar};
        let var = |service: Option<&str>, name: &str, value: Value| DotEnvVar {
            service: service.map(str::to_string),
            name: name.to_string(),
            value: DotEnvValue(value),
        };
        let reads = |secret: &str| {
            Value::from_parts([Part::Text("k=".into()), Part::Secret(secret.into())])
        };
        let dotenv = [
            var(None, "LOG_LEVEL", "info".into()),
            var(None, "URL", reads("Key")),
            var(None, "MISSING", reads("Unset")),
            var(None, "MINE", "files".into()),
            var(Some("billing"), "LOG_LEVEL", "debug".into()),
        ];
        let secrets = encore_lib::secrets_user::UserSecrets {
            shared: [("Key".to_string(), "test".to_string())].into(),
            ..Default::default()
        };
        // The caller sets MINE itself: its own value wins, so none is given.
        let env = BTreeMap::from([("MINE".to_string(), "caller".to_string())]);
        let mut notes = Vec::new();
        let got = test_dotenv(
            &Default::default(),
            &dotenv,
            "billing",
            Some("billing"),
            &env,
            &secrets,
            &mut notes,
        );
        assert_eq!(
            got,
            BTreeMap::from([
                ("LOG_LEVEL".to_string(), "debug".to_string()),
                ("URL".to_string(), "k=test".to_string()),
            ])
        );
        assert_eq!(
            notes,
            [
                "billing: MISSING is left out of its tests' environment: the secret Unset has no \
              value for tests here"
            ]
        );

        // A suite's tests run as no service: the app root's values, none of
        // a service's own, and none that reads a secret.
        let mut notes = Vec::new();
        let got = test_dotenv(
            &Default::default(),
            &dotenv,
            "checkout",
            None,
            &env,
            &secrets,
            &mut notes,
        );
        assert_eq!(
            got,
            BTreeMap::from([("LOG_LEVEL".to_string(), "info".to_string())])
        );
        assert_eq!(
            notes,
            [
                "checkout: MISSING is left out of its tests' environment: it reads the secret \
                 Unset, which only a service's tests are given through `.env` files",
                "checkout: URL is left out of its tests' environment: it reads the secret Key, \
                 which only a service's tests are given through `.env` files",
            ]
        );
    }

    /// An app of two services and a system test suite that reaches one of
    /// them, each with a test command of its own, as `test_commands` takes it.
    fn app_with_a_suite(root: &Path) -> Snapshot {
        let write = |rel: &str, contents: &str| {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        };
        write("encore.app.json", r#"{ "id": "test-app" }"#);
        for name in ["orders", "billing"] {
            write(
                &format!("{name}/encore.service.json"),
                &format!(
                    r#"{{ "name": "{name}", "lang": "python",
                        "test": {{ "cmd": ["test-{name}"] }} }}"#
                ),
            );
        }
        write(
            "systemtests/encore.systest.json",
            r#"{ "name": "checkout", "lang": "python", "clients": ["orders"],
                "test": { "type": "custom", "cmd": ["test-checkout"] } }"#,
        );
        write(
            "web/encore.frontend.json",
            r#"{ "name": "web", "lang": "typescript", "test": { "cmd": ["test-web"] } }"#,
        );
        let session = encore_parser::ParseSession::seed(root.to_path_buf());
        let snapshot = Snapshot::of(&session);
        assert!(
            snapshot.output.diagnostics.is_empty(),
            "{:?}",
            snapshot.output.diagnostics
        );
        snapshot
    }

    /// The targets `selection` gives: each one's name, and whether it is a
    /// suite.
    fn selected(selection: Option<&str>) -> anyhow::Result<Vec<(String, bool)>> {
        let dir = tempfile::tempdir().unwrap();
        let root = encore_lib::paths::canonicalize(dir.path()).unwrap();
        let expr = selection.map(|s| svcset::parse(s, &Default::default()).unwrap());
        let (targets, _) = test_commands(
            app_with_a_suite(&root),
            &root,
            expr.as_ref(),
            None,
            &BTreeMap::new(),
            &Default::default(),
        )?;
        for target in &targets {
            assert_eq!(target.command, [format!("test-{}", target.service)]);
        }
        Ok(targets.into_iter().map(|t| (t.service, t.suite)).collect())
    }

    /// A service's and a frontend's `test.before` and `test.after` come with
    /// its command; a suite's tests have none.
    #[test]
    fn test_hooks_come_with_the_command() {
        let dir = tempfile::tempdir().unwrap();
        let root = encore_lib::paths::canonicalize(dir.path()).unwrap();
        app_with_a_suite(&root);
        std::fs::write(
            root.join("orders/encore.service.json"),
            r#"{ "name": "orders", "lang": "python",
                "test": { "before": "docker compose up -d",
                          "after": { "command": "docker compose down", "env": { "V": "1" } },
                          "cmd": ["test-orders"] } }"#,
        )
        .unwrap();
        std::fs::write(
            root.join("web/encore.frontend.json"),
            r#"{ "name": "web", "lang": "typescript",
                "test": { "before": "make fixtures", "cmd": ["test-web"] } }"#,
        )
        .unwrap();
        let session = encore_parser::ParseSession::seed(root.clone());
        let (targets, _) = test_commands(
            Snapshot::of(&session),
            &root,
            None,
            None,
            &BTreeMap::new(),
            &Default::default(),
        )
        .unwrap();
        let hooks = |name: &str| {
            let target = targets.iter().find(|t| t.service == name).unwrap();
            let line = |h: &Option<encore_parser::ir::Hook>| h.as_ref().map(|h| h.command.clone());
            (line(&target.hooks.before), line(&target.hooks.after))
        };
        assert_eq!(
            hooks("orders"),
            (
                Some("docker compose up -d".to_string()),
                Some("docker compose down".to_string())
            )
        );
        assert_eq!(hooks("web"), (Some("make fixtures".to_string()), None));
        for name in ["billing", "checkout"] {
            assert_eq!(hooks(name), (None, None), "{name}");
        }
    }

    #[test]
    fn suites_are_targets_beside_the_services() {
        let name = |name: &str, suite| (name.to_string(), suite);
        // Unselected, everything runs: the services' tests, the frontends'
        // own, then the suites'.
        assert_eq!(
            selected(None).unwrap(),
            [
                name("billing", false),
                name("orders", false),
                name("web", false),
                name("checkout", true)
            ]
        );
        // A frontend's tests are selected as a service's are, and are no
        // suite's: they run against nothing.
        assert_eq!(
            selected(Some("kind(frontend)")).unwrap(),
            [name("web", false)]
        );
        assert_eq!(selected(Some("web")).unwrap(), [name("web", false)]);
        assert_eq!(
            selected(Some("checkout")).unwrap(),
            [name("checkout", true)]
        );
        assert_eq!(
            selected(Some("kind(suite)")).unwrap(),
            [name("checkout", true)]
        );
        assert_eq!(
            selected(Some("kind(service)")).unwrap(),
            [name("billing", false), name("orders", false)]
        );
        // What tests `orders`: its own tests, and the suite that reaches it.
        assert_eq!(
            selected(Some("::orders")).unwrap(),
            [name("orders", false), name("checkout", true)]
        );
        let err = selected(Some("nope")).unwrap_err().to_string();
        assert!(err.contains("unknown service `nope`"), "{err}");
        let err = selected(Some("none()")).unwrap_err().to_string();
        assert!(err.contains("no services, system test suites or"), "{err}");
    }

    #[test]
    fn a_hidden_suite_runs_only_when_it_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let root = encore_lib::paths::canonicalize(dir.path()).unwrap();
        let mut session = {
            app_with_a_suite(&root);
            encore_parser::ParseSession::seed(root.clone())
        };
        let overlay = root.join(".encore/validations/v1");
        std::fs::create_dir_all(&overlay).unwrap();
        std::fs::write(
            overlay.join("encore.systest.json"),
            r#"{ "name": "validation-v1", "lang": "python",
                "test": { "type": "custom", "cmd": ["test-validation-v1"] } }"#,
        )
        .unwrap();
        session.set_overlays([overlay]);
        let targets = |selection: Option<&str>| -> Vec<String> {
            let expr = selection.map(|s| svcset::parse(s, &Default::default()).unwrap());
            let (targets, _) = test_commands(
                Snapshot::of(&session),
                &root,
                expr.as_ref(),
                None,
                &BTreeMap::new(),
                &Default::default(),
            )
            .unwrap();
            targets.into_iter().map(|t| t.service).collect()
        };
        assert_eq!(targets(None), ["billing", "orders", "web", "checkout"]);
        assert_eq!(targets(Some("kind(suite)")), ["checkout"]);
        assert_eq!(targets(Some("validation-v1")), ["validation-v1"]);
    }

    /// An app with the TypeScript service `users` in `root`, whose tests are
    /// its `package.json`'s `test` script, which Bun runs, and the `bun` it
    /// is installed with in `bin`: one that records each install in `ran`,
    /// a line of where it ran and how, and runs `script` after.
    #[cfg(unix)]
    fn typescript_app(root: &Path, bin: &Path, ran: &Path, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        let write = |path: &Path, contents: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        };
        write(&root.join("encore.app.json"), r#"{ "id": "test-app" }"#);
        write(
            &root.join("users/encore.service.json"),
            r#"{ "name": "users", "lang": "typescript" }"#,
        );
        write(
            &root.join("users/package.json"),
            r#"{ "scripts": { "test": "bun test" },
                "dependencies": { "@encore.dev/sdk": "2.0.0-beta.1" } }"#,
        );
        write(&root.join("users/bun.lock"), "{}");
        write(
            &bin.join("bun"),
            &format!(
                "#!/bin/sh\necho \"$PWD $*\" >> {}\n{script}\n",
                ran.display()
            ),
        );
        std::fs::set_permissions(bin.join("bun"), std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// The test targets of the app in `root`, preparing them with the `bin`
    /// directory on the `PATH`.
    #[cfg(unix)]
    fn prepare(root: &Path, bin: &Path) -> Vec<TestTarget> {
        let env = BTreeMap::from([(
            "PATH".to_string(),
            format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
        )]);
        let session = encore_parser::ParseSession::seed(root.to_path_buf());
        let (targets, _) = test_commands(
            Snapshot::of(&session),
            root,
            None,
            None,
            &env,
            &Default::default(),
        )
        .unwrap();
        targets
    }

    /// A service whose tests run Jest gets Node's VM modules, after the
    /// `NODE_OPTIONS` of the caller's environment.
    #[cfg(unix)]
    #[test]
    fn a_jest_service_s_tests_get_vm_modules() {
        let dir = tempfile::tempdir().unwrap();
        let dir = encore_lib::paths::canonicalize(dir.path()).unwrap();
        let (root, bin, ran) = (dir.join("app"), dir.join("bin"), dir.join("ran"));
        typescript_app(&root, &bin, &ran, "mkdir -p node_modules");
        std::fs::write(
            root.join("users/package.json"),
            r#"{ "scripts": { "test": "jest --ci" },
                "dependencies": { "@encore.dev/sdk": "2.0.0-beta.1" } }"#,
        )
        .unwrap();
        let env = BTreeMap::from([
            (
                "PATH".to_string(),
                format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
            ),
            (
                "NODE_OPTIONS".to_string(),
                "--max-old-space-size=4096".to_string(),
            ),
        ]);
        let session = encore_parser::ParseSession::seed(root.clone());
        let (targets, _) = test_commands(
            Snapshot::of(&session),
            &root,
            None,
            None,
            &env,
            &Default::default(),
        )
        .unwrap();
        assert_eq!(
            targets[0].env["NODE_OPTIONS"],
            format!("--max-old-space-size=4096 {VM_MODULES_FLAG}")
        );
    }

    /// A fresh checkout of a TypeScript service has no `node_modules`: its
    /// packages are installed before its tests run, also when its dependency
    /// on the SDK is already this Encore's, and only while they are missing.
    #[cfg(unix)]
    #[test]
    fn a_typescript_service_s_missing_packages_are_installed() {
        let dir = tempfile::tempdir().unwrap();
        let dir = encore_lib::paths::canonicalize(dir.path()).unwrap();
        let (root, bin, ran) = (dir.join("app"), dir.join("bin"), dir.join("ran"));
        typescript_app(&root, &bin, &ran, "mkdir -p node_modules");
        let users = root.join("users");

        // A first run makes the SDK dependency this Encore's, which may
        // install the packages again.
        prepare(&root, &bin);
        let manifest = std::fs::read_to_string(users.join("package.json")).unwrap();
        // Then it is checked out afresh.
        std::fs::remove_dir_all(users.join("node_modules")).ok();
        std::fs::remove_file(&ran).ok();

        let targets = prepare(&root, &bin);
        assert_eq!(targets[0].command, ["bun", "run", "test"]);
        assert_eq!(
            std::fs::read_to_string(&ran).unwrap_or_default(),
            format!("{} install --frozen-lockfile\n", users.display())
        );
        assert_eq!(
            std::fs::read_to_string(users.join("package.json")).unwrap(),
            manifest,
            "the SDK dependency was already this Encore's"
        );

        // Once they are in place, they are not installed again.
        std::fs::remove_file(&ran).unwrap();
        prepare(&root, &bin);
        assert!(!ran.exists(), "{}", std::fs::read_to_string(&ran).unwrap());
    }

    /// Packages that could not be installed fail the tests of the service
    /// they are for, and no other's.
    #[cfg(unix)]
    #[test]
    fn a_failed_install_fails_its_services_tests_alone() {
        let dir = tempfile::tempdir().unwrap();
        let dir = encore_lib::paths::canonicalize(dir.path()).unwrap();
        let (root, bin, ran) = (dir.join("app"), dir.join("bin"), dir.join("ran"));
        typescript_app(&root, &bin, &ran, "echo broken >&2; exit 1");
        std::fs::create_dir_all(root.join("orders")).unwrap();
        std::fs::write(
            root.join("orders/encore.service.json"),
            r#"{ "name": "orders", "lang": "python", "test": { "cmd": ["test-orders"] } }"#,
        )
        .unwrap();

        let targets = prepare(&root, &bin);
        let failed = |name: &str| {
            let target = targets.iter().find(|t| t.service == name).unwrap();
            target.failed.clone()
        };
        let why = failed("users").expect("the install failed");
        assert!(
            why.starts_with("installing its packages failed: `bun install"),
            "{why}"
        );
        assert!(why.contains("broken"), "{why}");
        assert_eq!(failed("orders"), None);
    }

    fn go_all_packages() -> Box<dyn TestStrategy> {
        test_strategy(&TestConfig::Go(encore_parser::ir::GoTest {
            packages: vec!["./...".to_string()],
        }))
    }

    #[test]
    fn go_tests_link_the_sdk_core_statically_in_the_modules_own_environment() {
        let cx = TestCtx {
            service: "app",
            suite: false,
            root_dir: Path::new("/app"),
            go_mod: None,
            reporting: None,
            encore: Path::new("/bin/encore"),
        };
        let command = go_all_packages().command(&cx);
        assert_eq!(command.argv, ["go", "test", "./..."]);
        assert!(command.env.is_empty());
    }

    #[test]
    fn a_suite_s_go_tests_are_never_answered_from_the_cache() {
        let cx = TestCtx {
            service: "checkout",
            suite: true,
            root_dir: Path::new("/app/systemtests"),
            go_mod: None,
            reporting: None,
            encore: Path::new("/bin/encore"),
        };
        let command = go_all_packages().command(&cx);
        assert_eq!(command.argv, ["go", "test", "-count=1", "./..."]);
    }

    fn python() -> Box<dyn TestStrategy> {
        test_strategy(&TestConfig::Python(encore_parser::ir::PythonTest {}))
    }

    #[test]
    fn python_tests_report_through_pytest_and_coverage() {
        let root = tempfile::tempdir().unwrap();
        let plain = python().command(&TestCtx {
            service: "users",
            suite: false,
            root_dir: root.path(),
            go_mod: None,
            reporting: None,
            encore: Path::new("/bin/encore"),
        });
        assert_eq!(plain.outputs, TestOutputs::default());
        assert!(plain.env.is_empty());

        let dir = Path::new("/reports/users");
        let reporting = |coverage| TestCtx {
            service: "users",
            suite: false,
            root_dir: root.path(),
            go_mod: None,
            reporting: Some(Reporting { dir, coverage }),
            encore: Path::new("/bin/encore"),
        };
        let reported = python().command(&reporting(false));
        assert_eq!(
            reported.argv[plain.argv.len()..],
            [
                format!("--junitxml={}", dir.join("junit.xml").display()),
                "-o".to_string(),
                "junit_suite_name=users".to_string(),
            ]
        );
        assert_eq!(
            reported.outputs,
            TestOutputs {
                runner: "pytest".to_string(),
                junit: Some(dir.join("junit.xml")),
                lcov: None,
                ..Default::default()
            }
        );
        assert_eq!(
            reported.env,
            BTreeMap::from([(
                REPORT_DIR_ENV.to_string(),
                dir.to_string_lossy().into_owned()
            )])
        );

        let covered = python().command(&reporting(true));
        assert_eq!(covered.outputs.lcov, Some(dir.join(LCOV_FILE)));
        assert_eq!(covered.env[COVERAGE_ENV], "1");
    }

    #[test]
    fn go_tests_report_through_go_test_report() {
        use clap::Parser;
        let dir = Path::new("/reports/app");
        let reporting = |coverage| TestCtx {
            service: "app",
            suite: false,
            root_dir: Path::new("/app"),
            go_mod: None,
            reporting: Some(Reporting { dir, coverage }),
            encore: Path::new("/bin/encore"),
        };
        let (junit, profile, lcov) = (
            dir.join("junit.xml"),
            dir.join("coverage.out"),
            dir.join("coverage.lcov"),
        );
        for coverage in [false, true] {
            let command = go_all_packages().command(&reporting(coverage));
            assert_eq!(command.argv[0], "/bin/encore");
            // The wrapper's flags are the ones `encore go-test-report` takes.
            let crate::Commands::GoTestReport {
                service,
                junit: report,
                coverprofile,
                lcov: converted,
                command: go_test,
            } = crate::Cli::try_parse_from(&command.argv).unwrap().command
            else {
                panic!("not go-test-report: {:?}", command.argv)
            };
            assert_eq!(service, "app");
            assert_eq!(report, junit);
            assert_eq!(coverprofile, coverage.then(|| profile.clone()));
            assert_eq!(converted, coverage.then(|| lcov.clone()));
            let mut expected = vec!["go", "test", "-json"];
            let profile_flag = format!("-coverprofile={}", profile.display());
            if coverage {
                expected.extend([profile_flag.as_str(), "-covermode=atomic"]);
            }
            expected.push("./...");
            assert_eq!(go_test, expected);

            assert_eq!(
                command.outputs,
                TestOutputs {
                    runner: "go test".to_string(),
                    junit: Some(junit.clone()),
                    lcov: coverage.then(|| lcov.clone()),
                    ..Default::default()
                }
            );
            assert!(!command.env.contains_key("GOWORK"));
            assert_eq!(command.env[REPORT_DIR_ENV], dir.to_string_lossy());
            assert_eq!(command.env.contains_key(COVERAGE_ENV), coverage);
        }
    }

    #[test]
    fn js_test_scripts_are_told_where_to_report() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("package.json"),
            r#"{ "scripts": { "test": "tsc --noEmit && vitest run", "e2e": "node --test e2e/" } }"#,
        )
        .unwrap();
        let ts = test_strategy(&TestConfig::TypeScript(encore_parser::ir::TsTest {}));
        let cx = |reporting| TestCtx {
            service: "web",
            suite: false,
            root_dir: root.path(),
            go_mod: None,
            reporting,
            encore: Path::new("/bin/encore"),
        };
        let plain = ts.command(&cx(None));
        assert_eq!(plain.argv[1..], ["run", "test"]);
        assert_eq!(plain.outputs, TestOutputs::default());
        assert!(!plain.env.contains_key(REPORT_DIR_ENV));

        let dir = Path::new("/reports/web");
        let reported = ts.command(&cx(Some(Reporting {
            dir,
            coverage: false,
        })));
        assert_eq!(reported.argv, plain.argv);
        assert_eq!(reported.env[REPORT_DIR_ENV], dir.to_string_lossy());
        assert!(!reported.env.contains_key(COVERAGE_ENV));
        assert_eq!(
            reported.outputs,
            TestOutputs {
                runner: "vitest".to_string(),
                junit: Some(dir.join("junit.xml")),
                lcov: None,
                search: true,
            }
        );

        let script = test_strategy(&TestConfig::Script(encore_parser::ir::ScriptTest {
            script: "e2e".to_string(),
        }));
        let covered = script.command(&cx(Some(Reporting {
            dir,
            coverage: true,
        })));
        assert_eq!(covered.env[COVERAGE_ENV], "1");
        assert_eq!(covered.outputs.runner, "node --test");
        assert_eq!(covered.outputs.lcov, Some(dir.join("coverage.lcov")));

        // No script, no command, whatever is asked for.
        std::fs::write(root.path().join("package.json"), "{}").unwrap();
        assert_eq!(
            ts.command(&cx(Some(Reporting {
                dir,
                coverage: true,
            }))),
            TestCommand::default()
        );
    }

    #[test]
    fn names_the_runner_a_script_starts() {
        for (script, runner) in [
            ("vitest run", Some("vitest")),
            ("./node_modules/.bin/vitest --run", Some("vitest")),
            ("npm run build && jest --ci", Some("jest")),
            ("bun test", Some("bun test")),
            ("bun run build; mocha", Some("mocha")),
            ("node --import tsx --test src/", Some("node --test")),
            ("node scripts/test.js", None),
            ("bun run test:unit", None),
            ("", None),
        ] {
            assert_eq!(script_runner(script), runner, "{script}");
        }
    }

    #[test]
    fn a_script_that_runs_encore_test_again_is_told_apart() {
        for (script, recursive) in [
            ("encore test", true),
            ("npx encore test", true),
            ("tsc --noEmit && encore test --redact", true),
            (
                "/opt/homebrew/bin/encore test -c 4 --report-dir reports --coverage",
                true,
            ),
            ("dotenv -- encore test; echo done", true),
            // A command of its own is what `encore test` runs, not the script.
            ("encore test vitest run", false),
            ("encore test --redact vitest run", false),
            // Whether a selection includes the script's own target is not known.
            ("encore test -s api", false),
            ("encore test --services=api", false),
            ("vitest run", false),
            ("encore run", false),
            ("encore check && vitest run", false),
            ("", false),
        ] {
            assert_eq!(runs_encore_test(script), recursive, "{script}");
        }
    }

    #[test]
    fn a_js_test_script_running_encore_test_is_said_to_recurse() {
        let root = tempfile::tempdir().unwrap();
        let cx = TestCtx {
            service: "web",
            suite: false,
            root_dir: root.path(),
            go_mod: None,
            reporting: None,
            encore: Path::new("/bin/encore"),
        };
        std::fs::write(
            root.path().join("package.json"),
            r#"{ "scripts": { "test": "encore test", "test:unit": "vitest run" } }"#,
        )
        .unwrap();
        let ts = test_strategy(&TestConfig::TypeScript(encore_parser::ir::TsTest {}));
        assert_eq!(
            ts.command(&cx).recursive.as_deref(),
            Some(
                "its \"test\" script in package.json runs `encore test`, which runs that script \
                 again; set the script to the test runner itself, such as \"vitest run\""
            )
        );
        // Another script is the one that is run: `test` is not looked at.
        let script = test_strategy(&TestConfig::Script(encore_parser::ir::ScriptTest {
            script: "test:unit".to_string(),
        }));
        assert_eq!(script.command(&cx).recursive, None);
    }

    #[test]
    fn jest_scripts_get_node_vm_modules() {
        let root = tempfile::tempdir().unwrap();
        let ts = test_strategy(&TestConfig::TypeScript(encore_parser::ir::TsTest {}));
        let cx = TestCtx {
            service: "web",
            suite: false,
            root_dir: root.path(),
            go_mod: None,
            reporting: None,
            encore: Path::new("/bin/encore"),
        };
        for (script, flags) in [
            ("jest", vec![VM_MODULES_FLAG]),
            (
                "tsc --noEmit && ./node_modules/.bin/jest --ci",
                vec![VM_MODULES_FLAG],
            ),
            ("vitest run", vec![]),
            ("node --test", vec![]),
        ] {
            std::fs::write(
                root.path().join("package.json"),
                serde_json::json!({ "scripts": { "test": script } }).to_string(),
            )
            .unwrap();
            assert_eq!(ts.command(&cx).node_options, flags, "{script}");
        }
    }

    #[test]
    fn node_options_keep_what_the_command_would_get() {
        let env = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let options = |target: &[(&str, &str)], caller: &[(&str, &str)], flags: &[&str]| {
            let mut target = env(target);
            add_node_options(&mut target, &env(caller), flags);
            target.get("NODE_OPTIONS").cloned()
        };
        let flag = VM_MODULES_FLAG;
        // None to add, nothing set.
        assert_eq!(options(&[], &[("NODE_OPTIONS", "-r x")], &[]), None);
        assert_eq!(options(&[], &[], &[flag]).as_deref(), Some(flag));
        // After the caller's, or the `.env` files'.
        let caller = format!("--max-old-space-size=4096 {flag}");
        assert_eq!(
            options(
                &[],
                &[("NODE_OPTIONS", "--max-old-space-size=4096")],
                &[flag]
            ),
            Some(caller)
        );
        let dotenv = format!("--enable-source-maps {flag}");
        assert_eq!(
            options(&[("NODE_OPTIONS", "--enable-source-maps")], &[], &[flag]),
            Some(dotenv)
        );
        // Not twice: the caller's is left as it is.
        let given = format!("{flag} -r x");
        assert_eq!(options(&[], &[("NODE_OPTIONS", &given)], &[flag]), None);
    }

    #[test]
    fn other_strategies_report_nothing_yet() {
        let cx = TestCtx {
            service: "app",
            suite: false,
            root_dir: Path::new("/app"),
            go_mod: None,
            reporting: Some(Reporting {
                dir: Path::new("/reports/app"),
                coverage: true,
            }),
            encore: Path::new("/bin/encore"),
        };
        for cfg in [
            TestConfig::Rust(encore_parser::ir::RustTest {}),
            TestConfig::Custom(encore_parser::ir::CustomCmd {
                cmd: vec!["make".to_string(), "test".to_string()],
                ..Default::default()
            }),
        ] {
            let command = test_strategy(&cfg).command(&cx);
            assert_eq!(command.outputs, TestOutputs::default(), "{cfg:?}");
            // Nothing would read what its tests wrote there.
            assert!(command.env.is_empty(), "{cfg:?}");
        }
    }
}
