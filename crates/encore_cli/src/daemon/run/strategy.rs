//! Run strategies: how a service or frontend is launched by `encore run`,
//! keyed on its `run` config (an `encore.service.json`'s `dev` and target, an
//! `encore.frontend.json`'s `dev`).
//!
//! Symmetric with the build/test strategies: resolving a
//! [`RunConfig`](encore_parser::ir::RunConfig) yields a [`Launch`] — the command
//! the process manager spawns in the unit's `root_dir`, plus any environment it
//! needs. Go and Rust have conventional launch commands; Python launches a
//! detected entrypoint through the package manager inferred from its lockfile;
//! `script` runs the named `package.json` script through the detected JS package
//! manager (the frontend default); TypeScript services use `custom` (an empty
//! command runs the entry Encore generates for an API framework service with
//! Bun, and otherwise falls back to the built-in serve-stub).
//!
//! A launch may carry a **build step**: a command run to completion before the
//! main one, during which the unit is reported as building rather than starting.
//! Go and Rust always have one (their compile), so a compile error is a build
//! failure rather than a process that died on startup; a Python service
//! managed by uv has one too (installing its dependencies, which its process
//! then starts without); a frontend's `script` and `custom` have one when its
//! config declares it; without one a unit goes straight to starting. A
//! service's `dev.before` runs ahead of the build step (see
//! [`super::hooks`]).
//!
//! A command derived from a service's target (Go, Rust, Python) ends with its
//! `args` ([`LaunchContext::args`]); a TypeScript `<runtime> <entry>` has them
//! from the parser, and a `dev.cmd` or `dev.script` takes none.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use encore_parser::ir::RunConfig;

use crate::daemon::{js, python};

/// The `-ldflags` a Go unit of a local run links its binary with, where `var`
/// is the environment it builds in: `-s -w`, which leaves out the symbol
/// table and the DWARF debug info, as `go run` does for the binary it builds.
/// The link is the slow step of a rebuild, the more so with the SDK core
/// linked in, and most of it is the debug info: written by Go, carried
/// through the system linker and, on macOS, through `dsymutil`. A panic's
/// stack trace needs neither. `encore build` links whole binaries.
///
/// None when `GOFLAGS` has an `-ldflags` of its own, which one on the command
/// line would replace instead of adding to. Setting one is also how to keep
/// the debug info, for a debugger to attach to a service.
pub(super) fn go_dev_ldflags(
    var: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<&'static str> {
    let own = var("GOFLAGS").is_some_and(|flags| {
        flags.to_string_lossy().split_whitespace().any(|flag| {
            let name = flag.trim_start_matches('-');
            flag.starts_with('-') && (name == "ldflags" || name.starts_with("ldflags="))
        })
    });
    (!own).then_some("-ldflags=-s -w")
}

/// What the run knows that a service's own config does not.
pub(super) struct LaunchContext<'a> {
    /// The directory the command is launched in — the unit's root.
    pub root_dir: &'a Path,
    /// Where a strategy that compiles a binary puts it. `None` when the run has
    /// nowhere to keep one, in which case such a strategy falls back to a
    /// command that compiles and runs in one go.
    pub bin_dir: Option<&'a Path>,
    /// Which build this launch is: a compiled binary is named after it. Each
    /// build has its own, so one coming up beside the build that runs never
    /// writes over the binary that build was started from.
    pub build: u64,
    /// The entry Encore generates for a TypeScript framework service (parser
    /// ADR 0010), which a service configuring no command runs with Bun.
    pub ts_entry: Option<&'a Path>,
    /// Whether the unit is a service hosting a gateway, which a Go unit builds
    /// with the `encore_gateway` tag, linking the SDK core's gateway variant.
    /// A Python or TypeScript unit's program loads its runtime's gateway
    /// variant instead.
    pub gateway: bool,
    /// The `-mod` flag a Go unit builds with, if any (see
    /// [`go_mod_flag`](crate::daemon::build::go_mod_flag)).
    pub go_mod: Option<&'static str>,
    /// The `-ldflags` a Go unit's binary links with, if any (see
    /// [`go_dev_ldflags`]).
    pub go_ldflags: Option<&'static str>,
    /// The unit's `args`, which a command Encore derives from its target
    /// (Go's `package`, Rust's `bin`, Python's `module`) ends with. A `dev`
    /// command of the unit's own gives the whole command, and takes none; a
    /// TypeScript unit's `<runtime> <entry>` has them from the parser.
    pub args: &'a [String],
}

impl<'a> LaunchContext<'a> {
    pub fn new(root_dir: &'a Path) -> Self {
        Self {
            root_dir,
            bin_dir: None,
            build: 0,
            ts_entry: None,
            gateway: false,
            go_mod: None,
            go_ldflags: None,
            args: &[],
        }
    }

    /// The context for a unit whose config gives `args`.
    pub fn with_args(mut self, args: &'a [String]) -> Self {
        self.args = args;
        self
    }

    /// The context for build `build` of a unit whose compiled binaries live
    /// under `bin_dir`.
    pub fn with_bin_dir(mut self, bin_dir: &'a Path, build: u64) -> Self {
        self.bin_dir = Some(bin_dir);
        self.build = build;
        self
    }

    /// The context for a TypeScript service with the generated entry `entry`.
    pub fn with_ts_entry(mut self, entry: &'a Path) -> Self {
        self.ts_entry = Some(entry);
        self
    }

    /// The context for a service that hosts a gateway, when `gateway`.
    pub fn with_gateway(mut self, gateway: bool) -> Self {
        self.gateway = gateway;
        self
    }

    /// The context for a Go unit built with the `-mod` flag `flag`, if any.
    pub fn with_go_mod(mut self, flag: Option<&'static str>) -> Self {
        self.go_mod = flag;
        self
    }

    /// The context for a Go unit whose binary links with `flag`, if any.
    pub fn with_go_ldflags(mut self, flag: Option<&'static str>) -> Self {
        self.go_ldflags = flag;
        self
    }

    /// The path a compiled binary named `name` is written to, if the run has a
    /// place for one.
    fn binary(&self, name: &str) -> Option<PathBuf> {
        let file = format!("{name}-{}{}", self.build, std::env::consts::EXE_SUFFIX);
        Some(self.bin_dir?.join(file))
    }

    /// The binary `launch`, launched in this context, is compiled into and
    /// run from, if it is one of the run's: this build's own, which nothing
    /// else runs and which can go when the build does.
    pub(super) fn own_binary(&self, launch: &Launch) -> Option<PathBuf> {
        let binary = self.binary("service")?;
        let runs_it = launch.argv()?.first().map(Path::new) == Some(binary.as_path());
        runs_it.then_some(binary)
    }
}

/// How a unit is launched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Launch {
    /// The program, its arguments, and the environment they need on top of the
    /// run's own.
    Command {
        argv: Vec<String>,
        env: BTreeMap<String, String>,
        /// The build step run to completion before `argv`, in the same
        /// directory and environment. `None` goes straight to `argv`.
        build: Option<Vec<String>>,
    },
    /// No run command: the built-in serve-stub stands in until the service ships
    /// one (a TypeScript or Python service without an explicit `run`).
    Stub,
}

impl Launch {
    /// A launch that needs no environment of its own.
    fn command(argv: Vec<String>) -> Self {
        Self::Command {
            argv,
            env: BTreeMap::new(),
            build: None,
        }
    }

    /// The launch with `key` set to `value` in its environment.
    fn with_env(self, key: &str, value: impl Into<String>) -> Self {
        match self {
            Self::Command {
                argv,
                mut env,
                build,
            } => {
                env.insert(key.to_string(), value.into());
                Self::Command { argv, env, build }
            }
            other => other,
        }
    }

    /// A launch that first runs `build` to completion. An empty `build` means
    /// there is no build step.
    fn built_by(self, build: Vec<String>) -> Self {
        match self {
            Self::Command { argv, env, .. } => Self::Command {
                argv,
                env,
                build: (!build.is_empty()).then_some(build),
            },
            other => other,
        }
    }

    /// The build step's program and arguments, or `None` if there is none.
    pub fn build(&self) -> Option<&[String]> {
        match self {
            Self::Command { build, .. } => build.as_deref(),
            Self::Stub => None,
        }
    }

    /// The command's program and arguments, or `None` if there is no command.
    pub fn argv(&self) -> Option<&[String]> {
        match self {
            Self::Command { argv, .. } => Some(argv),
            Self::Stub => None,
        }
    }

    /// The environment the command needs, empty when there is none.
    pub fn env(&self) -> BTreeMap<String, String> {
        match self {
            Self::Command { env, .. } => env.clone(),
            Self::Stub => BTreeMap::new(),
        }
    }

    /// Replaces the command's arguments, keeping its environment and build step.
    ///
    /// How a frontend's `${port}` substitution is applied without the caller
    /// having to know which variant it holds.
    pub fn with_argv(&self, replacement: Vec<String>) -> Self {
        match self {
            Self::Command { env, build, .. } => Self::Command {
                argv: replacement,
                env: env.clone(),
                build: build.clone(),
            },
            other => other.clone(),
        }
    }
}

/// How a service is launched. [`launch`](RunStrategy::launch) yields the command
/// to spawn in the context's `root_dir`.
pub(super) trait RunStrategy: Send + Sync {
    fn launch(&self, cx: &LaunchContext<'_>) -> Launch;
}

/// Resolve a [`RunConfig`] to the strategy that launches it.
pub(super) fn run_strategy(cfg: &RunConfig) -> Box<dyn RunStrategy> {
    match cfg {
        RunConfig::Go(g) => Box::new(GoRun(g.clone())),
        RunConfig::Rust(r) => Box::new(RustRun(r.clone())),
        RunConfig::Python(p) => Box::new(PythonRun(p.clone())),
        RunConfig::Script(s) => Box::new(ScriptRun(s.clone())),
        RunConfig::Custom(c) => Box::new(CustomRun(c.clone())),
        RunConfig::None => Box::new(NoneRun),
    }
}

/// A service with no main process (`"api": false`, parser ADR 0014), which
/// the run starts no unit for: nothing launches it, so this is never used to.
struct NoneRun;
impl RunStrategy for NoneRun {
    fn launch(&self, _cx: &LaunchContext<'_>) -> Launch {
        Launch::Stub
    }
}

struct GoRun(encore_parser::ir::GoRun);
impl RunStrategy for GoRun {
    fn launch(&self, cx: &LaunchContext<'_>) -> Launch {
        let package = self.0.package.clone();
        // The SDK core, linked statically, and its gateway variant for a
        // gateway program (see `go_link_args`).
        let go = |cmd: &str| {
            let mut argv = vec!["go".to_string(), cmd.to_string()];
            argv.extend(crate::daemon::build::go_link_args(cx.gateway));
            argv.extend(cx.go_mod.map(str::to_string));
            argv
        };
        // Compile to a binary and run that, so the compile is its own step.
        // With nowhere to put a binary, `go run` does both at once.

        match cx.binary("service") {
            None => {
                let mut argv = go("run");
                argv.push(package);
                argv.extend(cx.args.iter().cloned());
                Launch::command(argv)
            }
            Some(binary) => {
                let binary = binary.to_string_lossy().into_owned();
                let mut build = go("build");
                // `go run`, above, leaves the debug info out by itself.
                build.extend(cx.go_ldflags.map(str::to_string));
                build.extend(["-o".to_string(), binary.clone(), package]);
                let mut argv = vec![binary];
                argv.extend(cx.args.iter().cloned());
                Launch::command(argv).built_by(build)
            }
        }
    }
}

struct RustRun(encore_parser::ir::RustRun);
impl RunStrategy for RustRun {
    fn launch(&self, cx: &LaunchContext<'_>) -> Launch {
        // The SDK's providers for a local run.
        let features = crate::daemon::rust::features_arg(cx.root_dir, &["local"]);
        let Some(binary) = cx.binary("service") else {
            // With nowhere to put a binary, `cargo run` after `cargo build`
            // only re-checks freshness before it runs the binary in the
            // target directory. Both name the same features, or `cargo run`
            // would build again without them.
            let cargo = |cmd: &str| {
                let mut argv = vec!["cargo".to_string(), cmd.to_string()];
                // A Worker's `[[bin]]`, else the package's default binary.
                if let Some(bin) = &self.0.bin {
                    argv.extend(["--bin".to_string(), bin.clone()]);
                }
                argv.extend(features.clone());
                argv
            };
            let mut run = cargo("run");
            if !cx.args.is_empty() {
                run.push("--".to_string());
                run.extend(cx.args.iter().cloned());
            }
            return Launch::command(run).built_by(cargo("build"));
        };
        // Built into a binary of this build's own and run from there, as a Go
        // service is: never from the target directory, whose executable the
        // next build replaces, which Windows refuses while it runs.
        // `encore cargo-build` builds with cargo and copies the binary out.
        let binary = binary.to_string_lossy().into_owned();
        let mut build = vec![
            encore_exe(),
            "cargo-build".to_string(),
            "--out".to_string(),
            binary.clone(),
        ];
        if let Some(bin) = &self.0.bin {
            build.extend(["--bin".to_string(), bin.clone()]);
        }
        if let Some(features) = features {
            build.extend(["--".to_string(), features]);
        }
        let mut argv = vec![binary];
        argv.extend(cx.args.iter().cloned());
        Launch::command(argv).built_by(build)
    }
}

/// The CLI's own binary, which the daemon is, for a build step it runs.
fn encore_exe() -> String {
    std::env::current_exe()
        .map(|exe| exe.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "encore".to_string())
}

struct PythonRun(encore_parser::ir::PythonRun);
impl RunStrategy for PythonRun {
    fn launch(&self, cx: &LaunchContext<'_>) -> Launch {
        // The entry the config names, else a conventional one; none on disk
        // → no run command (serve-stub).
        let entry = match &self.0.entry {
            Some(entry) => entry.clone(),
            None => match python::detect_entrypoint(cx.root_dir) {
                Some(entry) => entry,
                None => return Launch::Stub,
            },
        };
        // Its dependencies are installed as its build step, where the tool
        // has one, and its process started without: what the process takes
        // to come up is then its own start, and the port it was given is
        // free for no longer than that.
        let tool = python::PythonTool::detect(cx.root_dir);
        let mut argv = tool.entry_command(&entry);
        argv.extend(cx.args.iter().cloned());
        Launch::command(argv).built_by(tool.sync_command())
    }
}

struct ScriptRun(encore_parser::ir::ScriptRun);
impl RunStrategy for ScriptRun {
    fn launch(&self, cx: &LaunchContext<'_>) -> Launch {
        let tool = js::JsTool::detect(cx.root_dir);
        let build = self
            .0
            .build
            .as_deref()
            .map(|script| tool.script_command(script))
            .unwrap_or_default();
        Launch::command(tool.script_command(&self.0.script)).built_by(build)
    }
}

struct CustomRun(encore_parser::ir::CustomCmd);
impl RunStrategy for CustomRun {
    fn launch(&self, cx: &LaunchContext<'_>) -> Launch {
        if self.0.cmd.is_empty() {
            // A TypeScript framework service runs the entry Encore generates.
            return match cx.ts_entry {
                Some(entry) => Launch::command(vec![
                    "bun".to_string(),
                    entry.to_string_lossy().into_owned(),
                ]),
                None => Launch::Stub,
            };
        }
        Launch::command(self.0.cmd.clone()).built_by(self.0.build.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The binary build `build` of a service is written to in `/bin`,
    /// spelled as the platform joins it.
    fn binary(build: u64) -> String {
        Path::new("/bin")
            .join(format!("service-{build}{}", std::env::consts::EXE_SUFFIX))
            .to_string_lossy()
            .into_owned()
    }

    fn go_users() -> Box<dyn RunStrategy> {
        run_strategy(&RunConfig::Go(encore_parser::ir::GoRun {
            package: "./cmd/users".to_string(),
        }))
    }

    #[test]
    fn a_go_service_is_compiled_to_a_binary_and_then_run() {
        let launch = go_users()
            .launch(&LaunchContext::new(Path::new("/app")).with_bin_dir(Path::new("/bin"), 0));
        let binary = binary(0);
        assert_eq!(
            launch.build().expect("a build step"),
            ["go", "build", "-o", binary.as_str(), "./cmd/users"]
        );
        assert_eq!(launch.argv().expect("a command"), [binary.as_str()]);
        assert!(launch.env().is_empty());
    }

    #[test]
    fn a_go_binary_links_without_debug_info_and_go_run_is_left_to_itself() {
        let flag = go_dev_ldflags(|_| None);
        assert_eq!(flag, Some("-ldflags=-s -w"));
        let cx = LaunchContext::new(Path::new("/app")).with_go_ldflags(flag);
        // `go run` leaves it out by itself.
        assert_eq!(
            go_users().launch(&cx).argv().expect("a command"),
            ["go", "run", "./cmd/users"]
        );
        let built = go_users().launch(&cx.with_bin_dir(Path::new("/bin"), 0));
        let binary = binary(0);
        assert_eq!(
            built.build().expect("a build step"),
            [
                "go",
                "build",
                "-ldflags=-s -w",
                "-o",
                binary.as_str(),
                "./cmd/users"
            ]
        );
    }

    #[test]
    fn go_ldflags_of_the_environment_s_own_are_left_alone() {
        let goflags = |flags: &'static str| {
            go_dev_ldflags(move |key| (key == "GOFLAGS").then(|| flags.into()))
        };
        // One on the command line would replace these.
        assert_eq!(goflags("-ldflags=-X=main.v=1"), None);
        assert_eq!(goflags("-mod=mod --ldflags=-compressdwarf=false"), None);
        assert_eq!(goflags("-ldflags"), None);
        // Other flags, and ones that only begin alike, are not `-ldflags`.
        assert_eq!(goflags("-mod=mod -trimpath"), Some("-ldflags=-s -w"));
        assert_eq!(goflags("-ldflagsx=1"), Some("-ldflags=-s -w"));
        assert_eq!(goflags(""), Some("-ldflags=-s -w"));
    }

    #[test]
    fn a_go_service_is_built_with_the_mod_flag_it_is_given() {
        let cx = LaunchContext::new(Path::new("/app")).with_go_mod(Some("-mod=mod"));
        let run = go_users().launch(&cx);
        assert_eq!(
            run.argv().expect("a command"),
            ["go", "run", "-mod=mod", "./cmd/users"]
        );
        let built = go_users().launch(&cx.with_bin_dir(Path::new("/bin"), 0));
        assert_eq!(
            built.build().expect("a build step")[..3],
            ["go", "build", "-mod=mod"]
        );
    }

    #[test]
    fn each_build_gets_its_own_go_binary() {
        let cx =
            |build| LaunchContext::new(Path::new("/app")).with_bin_dir(Path::new("/bin"), build);
        assert_ne!(
            go_users().launch(&cx(0)).argv(),
            go_users().launch(&cx(1)).argv()
        );
    }

    #[test]
    fn only_a_binary_the_run_built_is_the_builds_own() {
        let cx = LaunchContext::new(Path::new("/app")).with_bin_dir(Path::new("/bin"), 7);
        let binary = binary(7);
        assert_eq!(
            cx.own_binary(&go_users().launch(&cx)),
            Some(PathBuf::from(binary))
        );
        let custom = run_strategy(&RunConfig::Custom(encore_parser::ir::CustomCmd {
            cmd: vec!["./server".to_string()],
            build: vec!["make".to_string()],
            ..Default::default()
        }));
        assert_eq!(cx.own_binary(&custom.launch(&cx)), None);
        let nowhere = LaunchContext::new(Path::new("/app"));
        assert_eq!(nowhere.own_binary(&go_users().launch(&nowhere)), None);
    }

    #[test]
    fn a_go_service_with_nowhere_to_build_compiles_and_runs_in_one_go() {
        let launch = go_users().launch(&LaunchContext::new(Path::new("/app")));
        assert_eq!(
            launch.argv().expect("a command"),
            ["go", "run", "./cmd/users"]
        );
        assert_eq!(launch.build(), None);
    }

    #[test]
    fn a_go_service_hosting_a_gateway_links_the_gateway_runtime() {
        let built = go_users().launch(
            &LaunchContext::new(Path::new("/app"))
                .with_bin_dir(Path::new("/bin"), 0)
                .with_gateway(true),
        );
        let binary = binary(0);
        assert_eq!(
            built.build().expect("a build step"),
            [
                "go",
                "build",
                "-tags",
                "encore_gateway",
                "-o",
                binary.as_str(),
                "./cmd/users"
            ]
        );
        assert_eq!(built.argv().expect("a command"), [binary.as_str()]);

        let run = go_users().launch(&LaunchContext::new(Path::new("/app")).with_gateway(true));
        assert_eq!(
            run.argv().expect("a command"),
            ["go", "run", "-tags", "encore_gateway", "./cmd/users"]
        );
    }

    fn rust(bin: Option<&str>) -> Box<dyn RunStrategy> {
        run_strategy(&RunConfig::Rust(encore_parser::ir::RustRun {
            bin: bin.map(str::to_string),
        }))
    }

    #[test]
    fn a_rust_service_is_built_into_a_binary_of_its_own_and_then_run() {
        let cx = LaunchContext::new(Path::new("/app")).with_bin_dir(Path::new("/bin"), 3);
        let launch = rust(None).launch(&cx);
        let binary = binary(3);
        assert_eq!(
            launch.build().expect("a build step"),
            [&encore_exe(), "cargo-build", "--out", &binary]
        );
        assert_eq!(launch.argv().expect("a command"), [binary.as_str()]);
        // Which the build removes once it is down, as a Go service's.
        assert_eq!(cx.own_binary(&launch), Some(PathBuf::from(binary)));
    }

    #[test]
    fn each_build_gets_its_own_rust_binary() {
        let cx =
            |build| LaunchContext::new(Path::new("/app")).with_bin_dir(Path::new("/bin"), build);
        assert_ne!(
            rust(None).launch(&cx(0)).argv(),
            rust(None).launch(&cx(1)).argv()
        );
    }

    #[test]
    fn a_rust_service_with_nowhere_to_build_builds_and_runs_with_cargo() {
        let launch = rust(None).launch(&LaunchContext::new(Path::new("/app")));
        assert_eq!(launch.build().expect("a build step"), ["cargo", "build"]);
        assert_eq!(launch.argv().expect("a command"), ["cargo", "run"]);
    }

    #[test]
    fn a_rust_worker_builds_and_runs_its_bin() {
        let built = rust(Some("indexer"))
            .launch(&LaunchContext::new(Path::new("/app")).with_bin_dir(Path::new("/bin"), 0));
        let binary = binary(0);
        assert_eq!(
            built.build().expect("a build step"),
            [
                &encore_exe(),
                "cargo-build",
                "--out",
                &binary,
                "--bin",
                "indexer"
            ]
        );
        assert_eq!(built.argv().expect("a command"), [binary.as_str()]);

        let launch = rust(Some("indexer")).launch(&LaunchContext::new(Path::new("/app")));
        assert_eq!(
            launch.build().expect("a build step"),
            ["cargo", "build", "--bin", "indexer"]
        );
        assert_eq!(
            launch.argv().expect("a command"),
            ["cargo", "run", "--bin", "indexer"]
        );
    }

    #[test]
    fn a_python_entry_runs_a_file_or_a_module() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("uv.lock"), "").unwrap();
        let entry = |entry: &str| {
            run_strategy(&RunConfig::Python(encore_parser::ir::PythonRun {
                entry: Some(entry.into()),
            }))
            .launch(&LaunchContext::new(dir.path()))
        };
        assert_eq!(
            entry("worker.py").argv().expect("a command"),
            ["uv", "run", "--no-sync", "worker.py"]
        );
        assert_eq!(
            entry("-m orders.worker").argv().expect("a command"),
            ["uv", "run", "--no-sync", "python", "-m", "orders.worker"]
        );
    }

    #[test]
    fn a_python_service_installs_its_dependencies_before_it_starts() {
        let python = || {
            run_strategy(&RunConfig::Python(encore_parser::ir::PythonRun {
                entry: Some("main.py".into()),
            }))
        };
        // With uv, as a step of its own, which its process then skips.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("uv.lock"), "").unwrap();
        let launch = python().launch(&LaunchContext::new(dir.path()));
        assert_eq!(
            launch.build().expect("a build step"),
            ["uv", "sync", "--inexact", "--quiet"]
        );
        assert_eq!(
            launch.argv().expect("a command"),
            ["uv", "run", "--no-sync", "main.py"]
        );

        // The other tools install nothing when they run, so nothing first.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("poetry.lock"), "").unwrap();
        let launch = python().launch(&LaunchContext::new(dir.path()));
        assert_eq!(launch.build(), None);
        assert_eq!(
            launch.argv().expect("a command"),
            ["poetry", "run", "python", "main.py"]
        );
    }

    #[test]
    fn a_rust_service_on_the_sdk_builds_and_runs_with_local_providers() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"svc\"\n[dependencies]\nencore-dev = \"1\"\n",
        )
        .unwrap();
        let features = "--features=encore-dev/local";
        let built =
            rust(None).launch(&LaunchContext::new(dir.path()).with_bin_dir(Path::new("/bin"), 0));
        let binary = binary(0);
        assert_eq!(
            built.build().expect("a build step"),
            [
                &encore_exe(),
                "cargo-build",
                "--out",
                &binary,
                "--",
                features
            ]
        );

        let launch = rust(None).launch(&LaunchContext::new(dir.path()));
        assert_eq!(
            launch.build().expect("a build step"),
            ["cargo", "build", features]
        );
        assert_eq!(
            launch.argv().expect("a command"),
            ["cargo", "run", features]
        );
    }

    #[test]
    fn a_custom_command_builds_only_when_it_declares_a_build() {
        let custom = |build: &[&str]| {
            run_strategy(&RunConfig::Custom(encore_parser::ir::CustomCmd {
                cmd: vec!["node".to_string(), "dist/main.js".to_string()],
                output: None,
                build: build.iter().map(|s| s.to_string()).collect(),
            }))
            .launch(&LaunchContext::new(Path::new("/app")))
        };
        assert_eq!(custom(&[]).build(), None);
        assert_eq!(custom(&["tsc"]).build().expect("a build step"), ["tsc"]);
        assert_eq!(
            custom(&["tsc"]).argv().expect("a command"),
            ["node", "dist/main.js"]
        );
    }

    #[test]
    fn an_empty_custom_command_falls_back_to_the_stub() {
        let launch = run_strategy(&RunConfig::Custom(encore_parser::ir::CustomCmd {
            cmd: Vec::new(),
            output: None,
            build: Vec::new(),
        }))
        .launch(&LaunchContext::new(Path::new("/app")));
        assert_eq!(launch, Launch::Stub);
    }

    #[test]
    fn a_framework_service_without_a_command_runs_its_generated_entry() {
        let custom = |cmd: &[&str]| {
            run_strategy(&RunConfig::Custom(encore_parser::ir::CustomCmd {
                cmd: cmd.iter().map(|s| s.to_string()).collect(),
                output: None,
                build: Vec::new(),
            }))
        };
        let entry = Path::new("/app/node_modules/.encore/users/entry.ts");
        let cx = LaunchContext::new(Path::new("/app/users")).with_ts_entry(entry);
        assert_eq!(
            custom(&[]).launch(&cx).argv().expect("a command"),
            ["bun", "/app/node_modules/.encore/users/entry.ts"]
        );
        // A command of its own still wins.
        assert_eq!(
            custom(&["node", "main.js"])
                .launch(&cx)
                .argv()
                .expect("a command"),
            ["node", "main.js"]
        );
    }

    #[test]
    fn args_end_a_command_derived_from_the_target_and_no_other() {
        let args = ["serve".to_string(), "--verbose".to_string()];
        let binary = binary(0);
        let built = || {
            LaunchContext::new(Path::new("/app"))
                .with_bin_dir(Path::new("/bin"), 0)
                .with_args(&args)
        };

        // Go: the binary it builds, or `go run`'s package.
        let go = go_users().launch(&built());
        assert_eq!(go.argv().unwrap(), [binary.as_str(), "serve", "--verbose"]);
        assert_eq!(
            go.build().unwrap(),
            ["go", "build", "-o", binary.as_str(), "./cmd/users"],
            "the build takes none"
        );
        let go = go_users().launch(&LaunchContext::new(Path::new("/app")).with_args(&args));
        assert_eq!(
            go.argv().unwrap(),
            ["go", "run", "./cmd/users", "serve", "--verbose"]
        );

        // Rust: the binary it builds, or after `cargo run`'s `--`.
        let rs = rust(Some("api")).launch(&built());
        assert_eq!(rs.argv().unwrap(), [binary.as_str(), "serve", "--verbose"]);
        let rs = rust(Some("api")).launch(&LaunchContext::new(Path::new("/app")).with_args(&args));
        assert_eq!(
            rs.argv().unwrap(),
            ["cargo", "run", "--bin", "api", "--", "serve", "--verbose"]
        );
        assert_eq!(rs.build().unwrap(), ["cargo", "build", "--bin", "api"]);

        // Python: after its module.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("uv.lock"), "").unwrap();
        let py = run_strategy(&RunConfig::Python(encore_parser::ir::PythonRun {
            entry: Some("-m orders.api".into()),
        }))
        .launch(&LaunchContext::new(dir.path()).with_args(&args));
        assert_eq!(
            py.argv().unwrap(),
            [
                "uv",
                "run",
                "--no-sync",
                "python",
                "-m",
                "orders.api",
                "serve",
                "--verbose"
            ]
        );

        // A command of the unit's own is the whole command.
        let custom = run_strategy(&RunConfig::Custom(encore_parser::ir::CustomCmd {
            cmd: vec!["air".to_string()],
            ..Default::default()
        }))
        .launch(&LaunchContext::new(Path::new("/app")).with_args(&args));
        assert_eq!(custom.argv().unwrap(), ["air"]);
        let script = run_strategy(&RunConfig::Script(Default::default()))
            .launch(&LaunchContext::new(dir.path()).with_args(&args));
        assert_eq!(script.argv().unwrap(), ["npm", "run", "dev"]);
    }

    #[test]
    fn substituting_arguments_keeps_the_environment() {
        // How a frontend's `${port}` is filled in without the caller having to
        // know which variant it holds.
        let launch = Launch::Command {
            argv: vec!["npm".into(), "run".into(), "dev".into()],
            env: BTreeMap::from([("PORT".to_string(), "3000".to_string())]),
            build: Some(vec!["npm".into(), "run".into(), "build".into()]),
        };
        let substituted = launch.with_argv(vec!["npm".into(), "start".into()]);
        assert_eq!(substituted.argv().expect("a command"), ["npm", "start"]);
        assert_eq!(substituted.env(), launch.env());
        assert_eq!(substituted.build(), launch.build());

        // And a stub has no arguments to substitute.
        assert_eq!(Launch::Stub.with_argv(vec!["x".into()]), Launch::Stub);
    }
}
