//! Build strategies: how a service is turned into release artifacts, keyed on
//! its language (from its `encore.service.json` `build` config).
//!
//! Each variant of [`BuildConfig`](encore_parser::ir::BuildConfig) maps to a
//! [`BuildStrategy`]:
//!
//! - **Custom** — run the user's command with `ENCORE_OUTPUT_DIR` set (the
//!   historical behavior; the escape hatch for any language).
//! - **Go** — `go build -o <dest>/<service>[.exe] <package>`.
//! - **Rust** — `cargo build --release` in the service's own target directory,
//!   copying only the produced binary to `<dest>/<service>[.exe]`; or the
//!   binary one `cargo build` of its workspace's services built
//!   ([`super::cargo_workspace`]).
//! - **TypeScript** — bundle the entrypoints with `rolldown` and assemble a
//!   flat, self-contained `node_modules` (via the `encore_ts_build` crate).
//! - **Python** — copy the service source plus its dependency manifests and
//!   lockfile (skipping environments, caches, and build output); the deploy
//!   target recreates the environment with the detected package manager.
//!
//! All strategies run with the working directory set to the service's
//! `root_dir` and stream their output to the client through [`BuildCtx::tx`].

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use async_trait::async_trait;
use tokio::io::AsyncBufReadExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use encore_parser::ir::BuildConfig;

use super::BuildTx;

/// Everything a build strategy needs: the service name (for output prefixing),
/// its working directory, the output directory to produce artifacts in, the
/// client output channel, and the build's cancellation token.
pub(super) struct BuildCtx<'a> {
    pub name: &'a str,
    /// The root of the app the service is in, whose ignore files say what a
    /// Python release holds ([`copy_python_release`]).
    pub app_root: &'a Path,
    pub root_dir: &'a Path,
    pub dest: &'a Path,
    /// The target platform (`os/arch`) the build compiles for; empty targets the
    /// host. Used by strategies that cross-compile (e.g. Go's GOOS/GOARCH).
    pub platform: &'a str,
    /// The optional integrations to compile into the service's runtime.
    pub integrations: &'a std::collections::BTreeSet<encore_lib::settings::Integration>,
    /// The entry Encore generates for a TypeScript framework service (parser
    /// ADR 0010), which is bundled in place of its entrypoints.
    pub ts_entry: Option<&'a Path>,
    /// Whether a JavaScript service runs on Bun rather than Node.
    pub bun: bool,
    /// The service's language.
    pub lang: encore_parser::ir::ServiceLang,
    /// Whether the service hosts a gateway, which a Go service builds with the
    /// `encore_gateway` tag, and a Python or TypeScript service's image holds
    /// the runtime's gateway variant for.
    pub gateway: bool,
    /// The service's Workers (parser ADR 0014): each one's `entry` is built
    /// into the release layout beside the service, and its command reported
    /// in [`BuildOutput::workers`].
    pub workers: &'a [encore_parser::ir::Worker],
    /// Whether the service has a main process to build: not when its `run`
    /// is `"none"`, and only its Workers are built.
    pub main: bool,
    /// A Python service's entry, when its `run` names one: a file, or
    /// `-m module`. `None` detects it.
    pub python_entry: Option<&'a str>,
    /// The Python version a Python service's image runs (`"3.14"`, `"3.14t"`
    /// for free-threaded), which its wheels are installed for
    /// ([`super::packaging::image_python`]). `None` installs the build host's.
    pub python: Option<&'a str>,
    /// Whether the service is built for an image, which holds the SDK
    /// runtimes for all its services ([`BuildOutput::runtimes`]), rather than
    /// for a `dist` release, which holds its own.
    pub shared_runtimes: bool,
    /// The executables of a Rust service's package, when the `cargo build`
    /// of its workspace's services built them
    /// ([`super::cargo_workspace`]); `None` builds them with one of its own.
    pub cargo_built: Option<&'a [PathBuf]>,
    /// The environment every subprocess this build spawns runs in — the
    /// requesting CLI's, not the daemon's (see [`super::BuildEnv`]). Also the
    /// source for build configuration read from the environment, so what the
    /// strategy decides matches what its subprocesses see.
    pub env: &'a super::BuildEnv,
    pub tx: &'a BuildTx,
    pub cancel: &'a CancellationToken,
}

/// A recoverable build failure, reported to the client and mapped to exit 1.
#[derive(Debug, thiserror::Error)]
pub(super) enum BuildError {
    #[error("no \"build\" command (set \"build\".\"cmd\" in encore.service.json)")]
    NoBuildCommand,
    #[error("reading the service's source: {0}")]
    ReadSource(String),
    #[error(
        "the build command wrote nothing to {dir}: it is told where in ENCORE_OUTPUT_DIR, \
         and what it writes there is the service's release"
    )]
    EmptyOutput { dir: PathBuf },
    #[error(
        "service {service} hosts a gateway, whose program links the SDK core's gateway \
         runtime with cgo, which a cross-build for {platform} cannot do: build it on a \
         {platform} host, or with `encore build docker` without `--native`, which builds \
         it inside the image"
    )]
    GatewayCrossBuild { service: String, platform: String },
    #[error("Python runtime: {0}")]
    PythonRuntime(String),
    #[error("TypeScript runtime: {0}")]
    TsRuntime(String),
    #[error("failed to start {program:?}: {source}")]
    Spawn {
        program: String,
        source: std::io::Error,
    },
    #[error("build command exited with code {0}")]
    CommandFailed(i32),
    /// A build hook of `unit` (`service "web"`, `frontend "web"`) failed
    /// (ADR 0011).
    #[error("the {hook} hook of {unit} failed: {why}")]
    Hook {
        hook: &'static str,
        unit: String,
        why: String,
    },
    #[error("error waiting for build command: {0}")]
    Wait(String),
    #[error(transparent)]
    Bundle(#[from] encore_ts_build::BundleError),
    #[error("assembling node_modules: {0}")]
    NodeModules(#[from] encore_ts_build::AssembleError),
    #[error("node_modules assembly task failed: {0}")]
    Join(String),
    #[error("cargo build produced no binary artifact")]
    NoBinaryArtifact,
    #[error(
        "cargo build produced multiple binaries ({0}); name the service's with \"bin\" in its \
         encore.service.json, or build exactly one binary besides its Workers'"
    )]
    MultipleBinaryArtifacts(String),
    #[error("cargo build produced no binary {0:?}, the service's \"bin\"")]
    NoServiceBinary(String),
    #[error("cargo build produced no binary {bin:?}, which worker {worker} runs")]
    NoWorkerBinary { worker: String, bin: String },
    #[error("failed to copy build artifact {from} to {to}: {source}")]
    CopyArtifact {
        from: PathBuf,
        to: PathBuf,
        source: std::io::Error,
    },
    #[error("failed to rewrite dependency paths in {path}: {message}")]
    RewriteManifest { path: PathBuf, message: String },
    #[error("failed to read the build's output in {dir}: {source}")]
    ReadRelease {
        dir: PathBuf,
        source: std::io::Error,
    },
}

/// What a build strategy produces beyond the staged files in `cx.dest`: a
/// description of which `cx.dest` subpaths form the lower, cache-stable image
/// layers (dependencies, embedded assets). Everything in `cx.dest` not claimed
/// here becomes the implicit top "compiled" layer. `dist` ignores this — the
/// staging directory *is* the artifact; `oci`/`docker` map each layer to an
/// image layer. The container entrypoint is derived separately from the build
/// config by the image packager.
#[derive(Debug, Default)]
pub(super) struct BuildOutput {
    pub layers: Vec<LayerSpec>,
    /// The container entrypoint the strategy could derive (e.g. TypeScript's
    /// bundle entry). `None` lets the packager derive one or require
    /// `docker.entrypoint`.
    pub entrypoint: Option<Vec<String>>,
    /// Environment variables to bake into the image (e.g. Python's `PYTHONPATH`
    /// pointing at the vendored dependencies). Never infra config.
    pub env: Vec<(String, String)>,
    /// Each Worker's command, as staged at `/app`, by name: what its process
    /// runs, unless its `docker.entrypoint` says otherwise. A Worker the
    /// strategy cannot derive one for is absent.
    pub workers: std::collections::BTreeMap<String, Vec<String>>,
    /// The SDK runtimes the service loads, when [`BuildCtx::shared_runtimes`]
    /// leaves them out of its release: the image holds each once, for all its
    /// services, and `env` points the service's processes at them.
    pub runtimes: Vec<SharedRuntime>,
}

/// A native SDK runtime an image holds once under
/// [`RUNTIMES_ROOT`](super::packaging::RUNTIMES_ROOT), however many of its
/// services load it, so that their processes share its pages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SharedRuntime {
    /// Where it goes, relative to the runtimes root (`js/encore-runtime.node`).
    pub path: String,
    /// The file built for the image's platform.
    pub source: PathBuf,
}

/// Where a compiled Worker's executable is staged, relative to the release
/// layout: `bin/<worker>`, apart from the service's own at its root.
fn worker_executable(worker: &str, windows: bool) -> String {
    format!("bin/{}", executable_name(worker, windows))
}

/// The Workers of `cx`'s service with an `entry` to build, as name and
/// entry. One without gives its `docker.entrypoint` itself.
fn worker_entries<'a>(cx: &'a BuildCtx<'_>) -> impl Iterator<Item = (&'a str, &'a str)> {
    cx.workers
        .iter()
        .filter_map(|w| Some((w.name.as_str(), w.entry.as_deref()?)))
}

/// The command running a Python entry: a file under the service root, or
/// `-m module`.
pub(super) fn python_command(entry: &str) -> Vec<String> {
    match entry.strip_prefix("-m") {
        Some(module) if module.starts_with(char::is_whitespace) => vec![
            "python".to_string(),
            "-m".to_string(),
            module.trim().to_string(),
        ],
        _ => vec!["python".to_string(), format!("/app/{entry}")],
    }
}

/// One lower image layer: its role plus the `cx.dest`-relative paths it holds.
#[derive(Debug)]
#[allow(dead_code)]
pub(super) struct LayerSpec {
    pub kind: LayerKind,
    /// Paths relative to `cx.dest` (files or directories, the latter
    /// recursively).
    pub subpaths: Vec<String>,
}

/// The role a layer plays; mirrored to `encore_docker_build::LayerKind` when
/// packaging as an image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub(super) enum LayerKind {
    Dependencies,
    Embedded,
    Compiled,
}

#[async_trait]
pub(super) trait BuildStrategy: Send + Sync {
    async fn build(&self, cx: &BuildCtx<'_>) -> Result<BuildOutput, BuildError>;
}

/// Resolve a [`BuildConfig`] to the strategy that executes it.
pub(super) fn build_strategy(cfg: &BuildConfig) -> Box<dyn BuildStrategy> {
    match cfg {
        BuildConfig::Custom(c) => Box::new(CustomBuild(c.clone())),
        BuildConfig::Go(g) => Box::new(GoBuild(g.clone())),
        BuildConfig::Rust(r) => Box::new(RustBuild(r.clone())),
        BuildConfig::TypeScript(t) => Box::new(TsBuild(t.clone())),
        BuildConfig::Python(p) => Box::new(PythonBuild(p.clone())),
        BuildConfig::Script(s) => Box::new(ScriptBuild(s.clone())),
    }
}

/// Whether a build config is effectively "no build command" — an explicitly
/// configured custom strategy with an empty command. `encore build` fails a
/// selected service up front when this holds.
pub(super) fn build_missing(cfg: &BuildConfig) -> bool {
    matches!(cfg, BuildConfig::Custom(c) if c.cmd.is_empty())
}

struct CustomBuild(encore_parser::ir::CustomCmd);

/// Whether anything but directories is at or below `dir`.
pub(super) fn holds_a_file(dir: &Path) -> bool {
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => dirs.push(entry.path()),
                _ => return true,
            }
        }
    }
    false
}

#[async_trait]
impl BuildStrategy for CustomBuild {
    async fn build(&self, cx: &BuildCtx<'_>) -> Result<BuildOutput, BuildError> {
        let Some((program, args)) = self.0.cmd.split_first() else {
            return Err(BuildError::NoBuildCommand);
        };
        let envs = [
            (
                super::OUTPUT_DIR_ENV,
                cx.dest.to_string_lossy().into_owned(),
            ),
            (super::SERVICE_ENV, cx.name.to_string()),
        ];
        run_command(cx, program, args, &envs).await?;
        // A command that wrote elsewhere, as `tsc` to the service's own
        // `dist/`, would release nothing: directories alone hold nothing.
        if !holds_a_file(cx.dest) {
            return Err(BuildError::EmptyOutput {
                dir: cx.dest.to_path_buf(),
            });
        }
        let mut output = BuildOutput {
            entrypoint: self
                .0
                .output
                .as_deref()
                .map(|file| custom_entrypoint(cx, file)),
            ..Default::default()
        };
        // JavaScript the command compiled imports its dependencies and the
        // SDK, whose native runtime the npm package doesn't hold, as a
        // TypeScript build's bundle does.
        if cx.lang == encore_parser::ir::ServiceLang::TypeScript
            && !cx.dest.join("node_modules").exists()
            && cx.root_dir.join("package.json").is_file()
        {
            stage_ts_dependencies(cx).await?;
            output.layers.push(LayerSpec {
                kind: LayerKind::Dependencies,
                subpaths: vec!["node_modules".to_string()],
            });
        }
        // Otherwise the command's output shape is opaque: the whole staging
        // dir is one (compiled) layer.
        Ok(output)
    }
}

/// The command running a custom build's declared `output`, the file in its
/// output directory it runs from: with the JavaScript runtime the service
/// runs on for a script, else the file itself.
fn custom_entrypoint(cx: &BuildCtx<'_>, file: &str) -> Vec<String> {
    let path = format!("/app/{}", file.trim_start_matches("./"));
    let script = [".js", ".mjs", ".cjs", ".ts", ".mts"]
        .iter()
        .any(|ext| file.ends_with(ext));
    match script {
        true => vec![js_program(cx.bun).to_string(), path],
        false => vec![path],
    }
}

/// Assembles the runtime dependencies the `package.json` of a TypeScript
/// service names into its output. The SDK's native runtime is staged into it
/// after the build, as into every TypeScript service's release
/// ([`stage_ts_native_modules`]).
async fn stage_ts_dependencies(cx: &BuildCtx<'_>) -> Result<(), BuildError> {
    let text = std::fs::read_to_string(cx.root_dir.join("package.json")).map_err(|source| {
        BuildError::CopyArtifact {
            from: cx.root_dir.join("package.json"),
            to: cx.dest.to_path_buf(),
            source,
        }
    })?;
    let packages: Vec<String> = serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|pkg| {
            Some(
                pkg.get("dependencies")?
                    .as_object()?
                    .keys()
                    .cloned()
                    .collect(),
            )
        })
        .unwrap_or_default();
    cx.tx.status("assembling node_modules").await;
    let root = cx.root_dir.to_path_buf();
    let dest_node_modules = cx.dest.join("node_modules");
    let report = tokio::task::spawn_blocking(move || {
        encore_ts_build::assemble(&root, &dest_node_modules, &packages)
    })
    .await
    .map_err(|e| BuildError::Join(e.to_string()))??;
    for name in &report.unresolved {
        cx.tx
            .errline(format!("warning: unresolved dependency \"{name}\""))
            .await;
    }
    Ok(())
}

/// Runs the configured `package.json` script through the package manager
/// detected from the root's lockfile (the frontend default strategy). Like a
/// custom command, the script learns the output directory from the
/// environment.
struct ScriptBuild(encore_parser::ir::ScriptBuild);

#[async_trait]
impl BuildStrategy for ScriptBuild {
    async fn build(&self, cx: &BuildCtx<'_>) -> Result<BuildOutput, BuildError> {
        let cmd = crate::daemon::js::JsTool::detect(cx.root_dir).script_command(&self.0.script);
        let (program, args) = cmd.split_first().expect("script command is never empty");
        let envs = [
            (
                super::OUTPUT_DIR_ENV,
                cx.dest.to_string_lossy().into_owned(),
            ),
            (super::SERVICE_ENV, cx.name.to_string()),
        ];
        run_command(cx, program, args, &envs).await?;
        Ok(BuildOutput::default())
    }
}

struct GoBuild(encore_parser::ir::GoBuild);

#[async_trait]
impl BuildStrategy for GoBuild {
    async fn build(&self, cx: &BuildCtx<'_>) -> Result<BuildOutput, BuildError> {
        let mut output = BuildOutput::default();
        if cx.main {
            // The package, into a binary named after the service.
            let out = cx.dest.join(go_executable_name(cx.name, cx.platform));
            go_build(cx, &out, &self.0.package, cx.gateway).await?;
        }
        // Each Worker's main package, into `bin/<worker>`. A Worker of a
        // service hosting a gateway is no gateway program: it links the
        // plain core.
        let windows = go_executable_name("x", cx.platform).ends_with(".exe");
        for (worker, entry) in worker_entries(cx) {
            let staged = worker_executable(worker, windows);
            go_build(cx, &cx.dest.join(&staged), entry, false).await?;
            output
                .workers
                .insert(worker.to_string(), vec![format!("/app/{staged}")]);
        }
        // Binaries alone: one compiled layer (the implicit remainder).
        Ok(output)
    }
}

/// `go build` of `package` into `out`, for `cx`'s target, linking the SDK
/// core's gateway variant when `gateway`.
async fn go_build(
    cx: &BuildCtx<'_>,
    out: &Path,
    package: &str,
    gateway: bool,
) -> Result<(), BuildError> {
    {
        let mut args = vec![
            "build".to_string(),
            "-o".to_string(),
            out.to_string_lossy().into_owned(),
        ];
        // Cross-compile for the target platform — Go needs only GOOS/GOARCH, no
        // toolchain — so the binary matches the (Linux) image base rather than the
        // build host.
        let mut envs = go_cross_env(cx.platform);

        // A host build statically links the Encore SDK core (cgo), as every
        // Go build does (see `go_link_args`). Cross builds keep the
        // historical pure-Go behavior (cgo defaults off), since static cgo
        // cross-compilation would need a C cross-toolchain we don't require —
        // `dist` therefore targets the host (see `host_platform`).
        let host = platform_is_host(cx.platform);
        // A gateway program has no pure-Go fallback: its build tag selects the
        // gateway runtime's cgo link files, so a cgo-less cross-build could
        // only fail, late and obscurely.
        if gateway && !host {
            return Err(BuildError::GatewayCrossBuild {
                service: cx.name.to_string(),
                platform: cx.platform.to_string(),
            });
        }
        if host {
            envs.push(("CGO_ENABLED", "1".to_string()));
        }
        if host {
            args.extend(go_link_args(gateway));
        } else if gateway {
            args.extend(["-tags".to_string(), GO_GATEWAY_TAG.to_string()]);
        }
        let flag = go_mod_flag(cx.root_dir, |key| cx.env.var(key));
        args.extend(flag.map(str::to_string));

        args.push(package.to_string());
        run_command(cx, "go", &args, &envs).await
    }
}

/// The build tags of a Go service: `encore_gateway` for a service hosting a
/// gateway, which makes the Gateway Core's functions in the SDK core callable.
pub(super) fn go_build_tags(gateway: bool) -> Vec<&'static str> {
    if gateway {
        vec![GO_GATEWAY_TAG]
    } else {
        Vec::new()
    }
}

/// The Go build tag of a gateway program, which selects the SDK core's gateway
/// variant (see `sdk/go/appruntime/infrasdk/sdkcore`).
pub(crate) const GO_GATEWAY_TAG: &str = "encore_gateway";

/// The flags with which `encore build`, `run` and `test` build a Go program,
/// for the SDK core it links statically, the gateway variant for a gateway
/// program (`encore_gateway`). It links the static archive in its platform's
/// runtime module:
///
/// - A release's is published with the release: what the module's `go.mod`
///   requires, which Encore keeps on the release (see `sdk_deps`).
/// - Any other's is the local SDK's: a checkout's, staged by `cargo xtask
///   build-go-runtime`, or a bundle's. The module's `go.mod` replaces the SDK
///   and its runtime modules with it (see `sdk_deps`).
///
/// The go command resolves the module as it would for its author, who keeps
/// its `go.mod` complete, with `go mod tidy`; see [`go_mod_flag`] for who
/// can't.
pub(crate) fn go_link_args(gateway: bool) -> Vec<String> {
    let tags = go_build_tags(gateway);
    if tags.is_empty() {
        Vec::new()
    } else {
        vec!["-tags".to_string(), tags.join(",")]
    }
}

/// The environment variable that, set to `1`, makes Encore build Go modules
/// whose `go.mod` lacks requirements ([`go_mod_flag`]). Encore Cloud's builder
/// sets it: it replaces the SDK a module requires with its own, whose
/// requirements can be newer than those the module was tidied with, and the
/// module's author isn't there to run `go mod tidy` again.
const GO_UPDATE_MOD_ENV: &str = "ENCORE_GO_UPDATE_MOD";

/// The `-mod` flag the go command builds the module in `dir` with, where `var`
/// is its environment: none, unless [`GO_UPDATE_MOD_ENV`] asks for one that
/// builds it whatever its `go.mod` lacks.
///
/// - Outside a `go.work` that is `-mod=mod`, which adds what it lacks.
/// - In one, which refuses `-mod=mod`, it is `-mod=readonly`: the go command
///   then needs no module of the workspace to list what it lacks. Named rather
///   than left the default, it wins over a `vendor` directory, made before the
///   SDK was replaced, and over `GOFLAGS`.
pub(crate) fn go_mod_flag(
    dir: &Path,
    var: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<&'static str> {
    var(GO_UPDATE_MOD_ENV).filter(|value| value == "1")?;
    let work = encore_lib::gomod::find_go_work(dir, var("GOWORK").as_deref());
    Some(match work {
        Some(_) => "-mod=readonly",
        None => "-mod=mod",
    })
}

/// GOOS/GOARCH environment for a `os/arch` platform, or empty (a host build)
/// when unset or unparseable.
fn go_cross_env(platform: &str) -> Vec<(&'static str, String)> {
    match platform.split_once('/') {
        Some((os, arch)) if !os.is_empty() && !arch.is_empty() => {
            vec![("GOOS", os.to_string()), ("GOARCH", arch.to_string())]
        }
        _ => Vec::new(),
    }
}

fn go_executable_name(name: &str, platform: &str) -> String {
    // Match go_cross_env: an empty or malformed platform is a host build.
    let os = platform
        .split_once('/')
        .filter(|(os, arch)| !os.is_empty() && !arch.is_empty())
        .map(|(os, _)| os)
        .unwrap_or(std::env::consts::OS);
    executable_name(name, os == "windows")
}

fn rust_executable_name(name: &str, artifact: &Path) -> String {
    // Cargo may select a target via its configuration or environment. Use the
    // actual artifact rather than guessing from the daemon's host platform.
    let windows = artifact
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"));
    executable_name(name, windows)
}

fn executable_name(name: &str, windows: bool) -> String {
    if windows {
        format!("{name}.exe")
    } else {
        name.to_string()
    }
}

#[cfg(test)]
mod go_build_tag_tests {
    use super::*;

    #[test]
    fn a_service_hosting_a_gateway_links_the_gateway_runtime() {
        assert_eq!(go_build_tags(true), ["encore_gateway"]);
        assert!(go_build_tags(false).is_empty());
    }

    #[test]
    fn a_gateway_program_is_built_with_the_gateway_tag() {
        assert!(go_link_args(false).is_empty());
        assert_eq!(go_link_args(true), ["-tags", "encore_gateway"]);
    }

    #[test]
    fn only_a_builder_that_asks_for_it_updates_a_go_mod_and_never_in_a_go_work() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("orders");
        std::fs::create_dir(&dir).unwrap();
        let flag = |vars: &[(&str, &str)]| {
            go_mod_flag(&dir, |key| {
                let var = vars.iter().find(|(name, _)| *name == key);
                var.map(|(_, value)| value.into())
            })
        };
        let asked = (GO_UPDATE_MOD_ENV, "1");
        assert_eq!(flag(&[]), None);
        assert_eq!(flag(&[(GO_UPDATE_MOD_ENV, "")]), None);
        assert_eq!(flag(&[asked]), Some("-mod=mod"));

        std::fs::write(root.path().join("go.work"), "go 1.27\nuse ./orders\n").unwrap();
        assert_eq!(flag(&[]), None);
        assert_eq!(flag(&[asked]), Some("-mod=readonly"));
        assert_eq!(flag(&[asked, ("GOWORK", "off")]), Some("-mod=mod"));
    }
}

#[cfg(test)]
mod python_gateway_runtime_tests {
    use super::*;

    const PLAIN: [&str; 3] = [
        "_encore_runtime.abi3.so",
        "cp314t/_encore_runtime.so",
        "cp315t/_encore_runtime.so",
    ];
    const VARIANT: [&str; 3] = [
        "_encore_runtime_gateway.abi3.so",
        "cp314t/_encore_runtime_gateway.so",
        "cp315t/_encore_runtime_gateway.so",
    ];

    /// An installation's `runtimes/python`, with the runtime of each ABI and
    /// its gateway variant.
    fn installation() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for abi in ["cp314t", "cp315t"] {
            std::fs::create_dir_all(dir.path().join(abi)).unwrap();
        }
        for name in PLAIN.iter().chain(&VARIANT) {
            std::fs::write(dir.path().join(name), name).unwrap();
        }
        dir
    }

    fn deps_of(runtime: &Path, gateway: bool) -> Result<tempfile::TempDir, BuildError> {
        let deps = tempfile::tempdir().unwrap();
        copy_python_source(runtime, deps.path())?;
        gateway_runtimes_for(gateway, runtime, runtime, deps.path())?;
        Ok(deps)
    }

    /// What an image takes of the runtime in `runtime`, for a service hosting
    /// a gateway if `gateway`.
    async fn shared_of(
        runtime: &Path,
        gateway: bool,
    ) -> Result<(Vec<SharedRuntime>, (String, String)), BuildError> {
        let env = super::super::BuildEnv::new(
            [(
                "ENCORE_PYTHON_RUNTIME_DIR".to_string(),
                runtime.to_string_lossy().into_owned(),
            )]
            .into(),
        );
        image_python_runtime(&env, "", gateway).await
    }

    #[tokio::test]
    async fn an_image_takes_the_runtime_of_each_abi_once_for_its_services() {
        let runtime = installation();
        let named = |names: &[&str]| -> Vec<SharedRuntime> {
            names
                .iter()
                .map(|name| SharedRuntime {
                    path: format!("python/{name}"),
                    source: runtime.path().join(name),
                })
                .collect()
        };

        let (runtimes, var) = shared_of(runtime.path(), false).await.unwrap();
        assert_eq!(runtimes, named(&PLAIN));
        assert_eq!(
            var,
            (
                "ENCORE_PYTHON_RUNTIME_DIR".to_string(),
                "/encore/runtimes/python".to_string()
            )
        );
        let (runtimes, _) = shared_of(runtime.path(), true).await.unwrap();
        assert_eq!(runtimes, named(&[PLAIN, VARIANT].concat()));

        // Without the variant, a gateway service's build fails.
        std::fs::remove_file(runtime.path().join(VARIANT[0])).unwrap();
        assert!(shared_of(runtime.path(), true).await.is_err());
    }

    /// The `runtime/python` and `runtime/python-gateway` components: each
    /// variant in a directory of its own, with the store's own files beside.
    #[test]
    fn components_give_the_variants_from_two_directories_without_their_metadata() {
        let plain = tempfile::tempdir().unwrap();
        let variant = tempfile::tempdir().unwrap();
        for (dir, names) in [(&plain, PLAIN), (&variant, VARIANT)] {
            for abi in ["cp314t", "cp315t"] {
                std::fs::create_dir_all(dir.path().join(abi)).unwrap();
            }
            for name in names {
                std::fs::write(dir.path().join(name), name).unwrap();
            }
            std::fs::write(dir.path().join(".component.json"), "{}").unwrap();
            std::fs::write(dir.path().join(".last-used"), "").unwrap();
        }
        let deps = tempfile::tempdir().unwrap();
        copy_python_source(plain.path(), deps.path()).unwrap();
        copy_python_source(variant.path(), deps.path()).unwrap();
        gateway_runtimes_for(true, plain.path(), variant.path(), deps.path()).unwrap();
        for name in PLAIN.iter().chain(&VARIANT) {
            assert!(deps.path().join(name).is_file(), "{name}");
        }
        assert!(!deps.path().join(".component.json").exists());
        assert!(!deps.path().join(".last-used").exists());

        // Without the variant's component, a gateway service's build fails.
        let empty = tempfile::tempdir().unwrap();
        assert!(gateway_runtimes_for(true, plain.path(), empty.path(), deps.path()).is_err());
    }

    #[test]
    fn only_a_gateway_service_s_image_holds_the_runtime_s_gateway_variant() {
        let runtime = installation();
        let service = deps_of(runtime.path(), false).unwrap();
        let gateway = deps_of(runtime.path(), true).unwrap();
        for name in PLAIN {
            assert!(service.path().join(name).is_file(), "{name}");
            assert!(gateway.path().join(name).is_file(), "{name}");
        }
        for name in VARIANT {
            assert!(!service.path().join(name).exists(), "{name}");
            assert!(gateway.path().join(name).is_file(), "{name}");
        }
    }

    #[test]
    fn a_gateway_service_without_the_variant_fails_the_build() {
        let runtime = installation();
        std::fs::remove_file(runtime.path().join(VARIANT[0])).unwrap();
        let err = deps_of(runtime.path(), true).expect_err("an error");
        assert!(
            matches!(&err, BuildError::PythonRuntime(msg) if msg.contains("gateway variant")),
            "{err}"
        );
        // Not without the plain runtime of that ABI, which nothing loads.
        std::fs::remove_file(runtime.path().join(PLAIN[0])).unwrap();
        deps_of(runtime.path(), true).unwrap();
    }
}

#[cfg(test)]
mod python_source_tests {
    use super::*;

    /// A release has the service's source, without environments, caches
    /// or a virtual environment by any name.
    #[test]
    fn python_source_is_copied_without_environments() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let write = |rel: &str| {
            let path = src.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        };
        write("main.py");
        write("env/settings.py");
        write(".venv/lib/pkg.py");
        write(".tox/py312/lib/pkg.py");
        write("svc/__pycache__/main.cpython-312.pyc");
        write("pyenv/pyvenv.cfg");
        write("pyenv/lib/pkg.py");

        assert_eq!(copy_python_source(src.path(), dst.path()).unwrap(), 2);
        assert!(dst.path().join("main.py").is_file());
        assert!(dst.path().join("env/settings.py").is_file());
    }

    fn write(root: &Path, rel: &str, contents: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
    }

    /// Every file under `dir`, relative to it, sorted.
    fn files(dir: &Path) -> Vec<String> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(at) = stack.pop() {
            for entry in std::fs::read_dir(&at).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    let rel = path.strip_prefix(dir).unwrap();
                    out.push(rel.to_string_lossy().replace('\\', "/"));
                }
            }
        }
        out.sort();
        out
    }

    /// A service at the app root ships what git would have, and its
    /// generated clients, but none of the developer's own files, however
    /// they are ignored.
    #[test]
    fn a_release_holds_what_git_would_and_the_generated_clients() {
        let app = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let root = app.path();
        write(root, ".gitignore", "*.log\n*.bin\n/scratch/\n");
        write(root, ".encoreignore", "!models/keep.bin\n");
        write(root, "encore.app.json", "{}");
        write(root, "main.py", "");
        write(root, "pkg/mod.py", "");
        write(root, ".env", "A=1\n");
        write(root, "checkout.config.toml", "");
        write(root, "models/keep.bin", "");
        // Ignored.
        write(root, "debug.log", "");
        write(root, "models/big.bin", "");
        write(root, "scratch/notes.py", "");
        // The developer's own, not ignored: left out all the same.
        write(root, "secrets.user.toml", "[shared]\nKey = \"real\"\n");
        write(root, "secrets.test.toml", "");
        write(root, "secrets.test.user.toml", "[shared]\nKey = \"real\"\n");
        write(root, ".env.local", "A=2\n");
        write(root, "checkout.user.config.toml", "");
        // Environments, caches and the build's own output.
        write(root, ".venv/pyvenv.cfg", "");
        write(root, "env/pyvenv.cfg", "");
        write(root, "env/lib/pkg.py", "");
        write(root, "pkg/__pycache__/mod.cpython-314.pyc", "");
        write(root, "dist/out.txt", "");
        write(root, ".git/HEAD", "");
        write(root, ".encore/state", "");
        // Ignores itself, and is shipped.
        write(root, "encore_gen/.gitignore", "*\n");
        write(root, "encore_gen/clients/billing.py", "");

        let copied = copy_python_release(root, root, dst.path()).unwrap();

        let want = [
            ".encoreignore",
            ".env",
            ".gitignore",
            "checkout.config.toml",
            "encore.app.json",
            "encore_gen/.gitignore",
            "encore_gen/clients/billing.py",
            "main.py",
            "models/keep.bin",
            "pkg/mod.py",
        ];
        assert_eq!(files(dst.path()), want);
        assert_eq!(copied, want.len() as u64);
    }

    /// A symlink is followed only to what is in the app: none brings a file
    /// of the developer's elsewhere on the machine into the release, and a
    /// link back up the tree is copied once. The generated clients go
    /// through the same rules.
    #[cfg(unix)]
    #[test]
    fn a_release_follows_symlinks_only_within_the_app() {
        use std::os::unix::fs::symlink;
        let home = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        write(home.path(), ".aws/credentials", "secret");
        let root = home.path().join("app");
        write(&root, "main.py", "");
        write(&root, "lib/real.py", "");
        write(&root, "pkgs/util.py", "");
        write(&root, "pkgs/secrets.user.toml", "");
        symlink(home.path().join(".aws/credentials"), root.join("config.py")).unwrap();
        symlink(home.path().join(".aws"), root.join("aws")).unwrap();
        symlink(root.join("lib/real.py"), root.join("shared.py")).unwrap();
        symlink(root.join("missing.py"), root.join("dangling.py")).unwrap();
        symlink(root.join("pkgs"), root.join("linked")).unwrap();
        symlink(&root, root.join("pkgs/up")).unwrap();
        // Aliases of files the release leaves out, in the app.
        write(&root, ".gitignore", "ignored/\n");
        write(&root, "ignored/key.pem", "secret");
        write(&root, "secrets.user.toml", "[shared]\nKey = \"real\"\n");
        symlink(root.join("ignored/key.pem"), root.join("key.py")).unwrap();
        symlink(root.join("secrets.user.toml"), root.join("settings.py")).unwrap();
        symlink(root.join("ignored"), root.join("keys")).unwrap();
        write(&root, "encore_gen/.gitignore", "*\n");
        write(&root, "encore_gen/clients/billing.py", "");
        write(&root, "encore_gen/secrets.user.toml", "");

        copy_python_release(&root, &root, dst.path()).unwrap();

        let got = files(dst.path());
        assert!(
            !got.iter()
                .any(|f| f.starts_with("config.py") || f.starts_with("aws")),
            "{got:?}"
        );
        assert!(
            !got.iter().any(|f| f.ends_with("secrets.user.toml")),
            "{got:?}"
        );
        assert!(!got.contains(&"dangling.py".to_string()), "{got:?}");
        assert!(!got.iter().any(|f| f.starts_with("pkgs/up")), "{got:?}");
        for alias in ["key.py", "settings.py", "keys/key.pem", "ignored/key.pem"] {
            assert!(!got.contains(&alias.to_string()), "{alias} in {got:?}");
        }
        for want in [
            "main.py",
            "lib/real.py",
            "shared.py",
            "pkgs/util.py",
            "linked/util.py",
            "encore_gen/clients/billing.py",
        ] {
            assert!(got.contains(&want.to_string()), "no {want} in {got:?}");
        }
    }

    /// A service below the app root is copied from its own root, with the
    /// app root's ignore files applied to it, and nothing beside it.
    #[test]
    fn a_service_below_the_app_root_follows_the_apps_ignore_files() {
        let app = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let root = app.path();
        write(root, ".gitignore", "users/local/\n");
        write(root, "secrets.user.toml", "");
        write(root, "billing/main.py", "");
        write(root, "users/main.py", "");
        write(root, "users/.gitignore", "*.csv\n");
        write(root, "users/data.csv", "");
        write(root, "users/local/notes.py", "");

        copy_python_release(root, &root.join("users"), dst.path()).unwrap();

        assert_eq!(files(dst.path()), [".gitignore", "main.py"]);
    }
}

#[cfg(test)]
mod executable_name_tests {
    use super::*;

    #[test]
    fn go_names_follow_the_target_os() {
        for (platform, expected) in [
            ("windows/amd64", "service.exe"),
            ("windows/arm64", "service.exe"),
            ("linux/amd64", "service"),
            ("linux/arm64", "service"),
            ("darwin/arm64", "service"),
        ] {
            assert_eq!(go_executable_name("service", platform), expected);
        }
        assert_eq!(
            go_executable_name("service", ""),
            if cfg!(windows) {
                "service.exe"
            } else {
                "service"
            }
        );
    }

    #[test]
    fn rust_names_preserve_the_artifact_suffix() {
        for (artifact, expected) in [
            ("target/release/original.exe", "service.exe"),
            ("target/release/original", "service"),
            (
                "target/x86_64-pc-windows-msvc/release/original.exe",
                "service.exe",
            ),
            (
                "target/x86_64-unknown-linux-gnu/release/original",
                "service",
            ),
        ] {
            assert_eq!(
                rust_executable_name("service", Path::new(artifact)),
                expected
            );
        }
    }
}

struct RustBuild(encore_parser::ir::RustBuild);

#[async_trait]
impl BuildStrategy for RustBuild {
    async fn build(&self, cx: &BuildCtx<'_>) -> Result<BuildOutput, BuildError> {
        // Build in the project's own target directory (so cargo's incremental
        // cache is reused and stays out of the release output), locating the
        // produced binary from cargo's JSON artifact messages. Only the binary
        // ships: copy it to `<dest>/<service>`, preserving a Windows .exe suffix.
        let executables = match cx.cargo_built {
            Some(executables) => executables.to_vec(),
            None => {
                let mut args = vec![
                    "build".to_string(),
                    "--release".to_string(),
                    "--message-format=json-render-diagnostics".to_string(),
                ];
                match crate::daemon::rust::integrations_arg(cx.root_dir, cx.integrations) {
                    Ok(features) => args.extend(features),
                    Err(warning) => cx.tx.errline(warning).await,
                }
                run_cargo_artifacts(cx, &args).await?
            }
        };
        let bin_name = |exe: &PathBuf| {
            exe.file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default()
        };

        // Each Worker's `[[bin]]`, into `bin/<worker>`; the one binary left is
        // the service's own.
        let mut output = BuildOutput::default();
        let mut own: Vec<&PathBuf> = executables.iter().collect();
        for (worker, entry) in worker_entries(cx) {
            let exe = executables
                .iter()
                .find(|exe| bin_name(exe) == entry)
                .ok_or_else(|| BuildError::NoWorkerBinary {
                    worker: worker.to_string(),
                    bin: entry.to_string(),
                })?;
            own.retain(|e| *e != exe);
            let windows = rust_executable_name("x", exe).ends_with(".exe");
            let staged = worker_executable(worker, windows);
            copy_artifact(exe, &cx.dest.join(&staged)).await?;
            output
                .workers
                .insert(worker.to_string(), vec![format!("/app/{staged}")]);
        }
        if cx.main {
            let exe = service_binary(&executables, &own, self.0.bin.as_deref())?;
            copy_artifact(exe, &cx.dest.join(rust_executable_name(cx.name, exe))).await?;
        }
        // Static binaries: one compiled layer (the implicit remainder).
        Ok(output)
    }
}

/// The service's own binary among `executables`, what `cargo build` produced:
/// the one named `bin` when the service names one, else the one binary of
/// `own`, those left once the Workers' are set apart.
fn service_binary<'a>(
    executables: &'a [PathBuf],
    own: &[&'a PathBuf],
    bin: Option<&str>,
) -> Result<&'a PathBuf, BuildError> {
    if let Some(bin) = bin {
        return executables
            .iter()
            .find(|exe| exe.file_stem().is_some_and(|s| s == bin))
            .ok_or_else(|| BuildError::NoServiceBinary(bin.to_string()));
    }
    match own {
        [exe] => Ok(exe),
        [] => Err(BuildError::NoBinaryArtifact),
        many => {
            let names: Vec<String> = many.iter().map(|p| p.display().to_string()).collect();
            Err(BuildError::MultipleBinaryArtifacts(names.join(", ")))
        }
    }
}

#[cfg(test)]
mod service_binary_tests {
    use super::*;

    #[test]
    fn a_named_bin_is_the_services_binary_among_several() {
        let exes: Vec<PathBuf> = ["target/release/server", "target/release/migrate"]
            .into_iter()
            .map(PathBuf::from)
            .collect();
        let own: Vec<&PathBuf> = exes.iter().collect();
        let exe = service_binary(&exes, &own, Some("server")).unwrap();
        assert_eq!(exe, &exes[0]);
        assert!(matches!(
            service_binary(&exes, &own, Some("missing")),
            Err(BuildError::NoServiceBinary(bin)) if bin == "missing"
        ));
        assert!(matches!(
            service_binary(&exes, &own, None),
            Err(BuildError::MultipleBinaryArtifacts(_))
        ));
    }

    #[test]
    fn a_named_bin_keeps_its_windows_suffix() {
        let exes = vec![PathBuf::from("target/release/server.exe")];
        let exe = service_binary(&exes, &[], Some("server")).unwrap();
        assert_eq!(exe, &exes[0]);
    }

    #[test]
    fn without_a_bin_the_one_left_is_the_services() {
        let exes = vec![PathBuf::from("target/release/api")];
        let own: Vec<&PathBuf> = exes.iter().collect();
        assert_eq!(service_binary(&exes, &own, None).unwrap(), &exes[0]);
        assert!(matches!(
            service_binary(&exes, &[], None),
            Err(BuildError::NoBinaryArtifact)
        ));
    }
}

/// Copies the built `exe` to `out`, creating its directory.
async fn copy_artifact(exe: &Path, out: &Path) -> Result<(), BuildError> {
    let copy_err = |source| BuildError::CopyArtifact {
        from: exe.to_path_buf(),
        to: out.to_path_buf(),
        source,
    };
    if let Some(dir) = out.parent() {
        tokio::fs::create_dir_all(dir).await.map_err(copy_err)?;
    }
    tokio::fs::copy(exe, out).await.map_err(copy_err)?;
    Ok(())
}

struct PythonBuild(#[allow(dead_code)] encore_parser::ir::PythonBuild);

/// Directories never copied into a Python release, with the parser's
/// environments and tools' caches ([`ENVIRONMENT_DIRS`]): VCS state, the
/// daemon's per-app state, and (crucially) the build output itself, which may
/// live under the service root. A virtual environment by any other name is
/// left out too.
///
/// [`ENVIRONMENT_DIRS`]: encore_parser::discover::ENVIRONMENT_DIRS
const PYTHON_COPY_EXCLUDES: &[&str] = &[
    ".git",
    ".encore",
    "dist",
    "node_modules",
    "_encore_pkgs",
    // What the component store keeps beside a runtime it installed.
    encore_lib::components::METADATA_FILE,
    ".last-used",
];

/// The directory the daemon writes a service's generated clients to
/// (`daemon::clients`). It ignores itself, being generated, but a Python
/// service imports the clients in it. A build writes them from its own parse
/// before any service is built (`parsed_app`), removing what that parse no
/// longer generates, so copying the directory ships exactly this build's.
const GENERATED_DIR: &str = "encore_gen";

#[async_trait]
impl BuildStrategy for PythonBuild {
    async fn build(&self, cx: &BuildCtx<'_>) -> Result<BuildOutput, BuildError> {
        // Python ships as source: copy the service tree (minus environments,
        // caches, and build output) into the release directory. The dependency
        // manifests/lockfile travel with it, so the deploy target can recreate
        // the environment with the same package manager (`uv sync`, …).
        let tool = crate::daemon::python::PythonTool::detect(cx.root_dir);
        cx.tx
            .status(format!(
                "copying source ({}-managed dependencies)",
                tool.name()
            ))
            .await;

        if tool == crate::daemon::python::PythonTool::Plain
            && !cx.root_dir.join("requirements.txt").exists()
        {
            cx.tx
                .errline(
                    "warning: no lockfile or requirements.txt found; dependencies are not pinned",
                )
                .await;
        }

        let app_root = cx.app_root.to_path_buf();
        let root = cx.root_dir.to_path_buf();
        let dest = cx.dest.to_path_buf();
        let (copied, rewritten) =
            tokio::task::spawn_blocking(move || -> Result<(u64, u32), BuildError> {
                let copied = copy_python_release(&app_root, &root, &dest)?;
                let rewritten = absolutize_manifest_paths(&root, &dest)?;
                Ok((copied, rewritten))
            })
            .await
            .map_err(|e| BuildError::Join(e.to_string()))??;

        cx.tx.status(format!("copied {copied} file(s)")).await;
        if rewritten > 0 {
            cx.tx
                .status(format!(
                    "rewrote {rewritten} relative path dependenc(ies) to absolute"
                ))
                .await;
        }
        // Install dependencies at build time into the deps layer (ADR 0002), so
        // the image is self-contained (no environment recreation at deploy).
        cx.tx.status("installing dependencies").await;
        let deps = install_python_deps(cx, tool).await?;
        let installed = deps != PythonDeps::None;
        if deps == PythonDeps::ForHost && !platform_is_host(cx.platform) {
            cx.tx
                .errline(format!(
                    "warning: dependencies installed for the build host; native \
                     (non-pure-Python) packages may not match the target platform {}",
                    cx.platform
                ))
                .await;
        } else if deps == PythonDeps::ForHost {
            cx.tx
                .errline(
                    "warning: dependencies installed using the host's unpinned Python (no \
                     `uv` or declared Python version); native packages will only work if the \
                     image uses the same Python version",
                )
                .await;
        }

        // Deps (when present) are the cache-stable lower layer; the source tree is
        // the compiled remainder. The entrypoint runs the detected module with the
        // vendored deps on PYTHONPATH.
        let mut layers = Vec::new();
        if installed {
            layers.push(LayerSpec {
                kind: LayerKind::Dependencies,
                subpaths: vec![PYTHON_DEPS_DIR.to_string()],
            });
        }
        let entrypoint = match cx.python_entry {
            Some(entry) => Some(python_command(entry)),
            None => detect_python_entry(cx.root_dir).map(|entry| python_command(&entry)),
        };
        let env = if installed {
            vec![("PYTHONPATH".to_string(), format!("/app/{PYTHON_DEPS_DIR}"))]
        } else {
            Default::default()
        };
        let mut output = BuildOutput {
            layers,
            entrypoint,
            env,
            workers: worker_entries(cx)
                .map(|(worker, entry)| (worker.to_string(), python_command(entry)))
                .collect(),
            runtimes: Vec::new(),
        };
        let deps_dir = cx.dest.join(PYTHON_DEPS_DIR);
        if deps_dir.join("encore").is_dir() {
            if cx.shared_runtimes {
                let (runtimes, var) = image_python_runtime(cx.env, cx.platform, cx.gateway).await?;
                output.runtimes.extend(runtimes);
                output.env.push(var);
            } else {
                copy_python_runtime(cx, &deps_dir).await?;
            }
        }
        Ok(output)
    }
}

/// The subdirectory build-time-installed dependencies are vendored into (a
/// `pip --target` site-packages); the image's dependencies layer.
const PYTHON_DEPS_DIR: &str = "_encore_pkgs";

/// What [`install_python_deps`] installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PythonDeps {
    /// Nothing: the service has no requirements.
    None,
    /// Wheels for the build host's interpreter, which the image's can only
    /// hope to match.
    ForHost,
    /// Wheels for the image's platform and Python version.
    ForTarget,
}

/// The wheel platform tag a cross-build installs for, as `uv --python-platform`
/// names it: manylinux at the glibc the SDK's runtimes need themselves (2.39,
/// see the build DESIGN.md's base image defaults). `None` for a platform no
/// wheel is selected for.
fn wheel_platform(platform: &encore_docker_build::Platform) -> Option<String> {
    let arch = match platform.arch.as_str() {
        "amd64" => "x86_64",
        "arm64" => "aarch64",
        _ => return None,
    };
    (platform.os == "linux").then(|| format!("{arch}-manylinux_2_39"))
}

/// The uv flags that select wheels for `wheel_platform` and Python `version`
/// (`major.minor`, with a `t` for free-threaded). uv takes a manylinux tag as
/// the newest glibc to accept, wheels for older ones included. pip's
/// `--platform` matches only the tag it names, which no wheel built for an
/// older glibc has, so pip installs for the host.
///
/// `--python-version` can't name a free-threaded Python, so for one uv is
/// told to resolve with such an interpreter (`--python 3.14t`), which it finds
/// or downloads, and selects its ABI's wheels (`cp314t`).
fn cross_install_args(wheel_platform: &str, version: &str) -> Vec<String> {
    let python = match version.ends_with('t') {
        true => "--python",
        false => "--python-version",
    };
    vec![
        "--python-platform".to_string(),
        wheel_platform.to_string(),
        python.to_string(),
        version.to_string(),
    ]
}

/// The uv flags that install the wheels the image can load, for a build
/// targeting `platform` (empty for the host) of a Python service whose image
/// runs Python `python` ([`super::packaging::image_python`]): its platform's
/// and its Python version's. `None` when either is unknown, or the platform
/// has no wheel tag (no Linux image).
///
/// Whether the build is a cross-build makes no difference: the image runs the
/// base image's interpreter, which need not be the builder's, so a native
/// build pins the version too.
fn image_wheel_args(platform: &str, python: Option<&str>) -> Option<Vec<String>> {
    let platform = if platform.is_empty() {
        host_platform()
    } else {
        platform.to_string()
    };
    let wheels = wheel_platform(&encore_docker_build::Platform::parse(&platform)?)?;
    Some(cross_install_args(&wheels, python?))
}

/// Installs the service's dependencies into `<dest>/_encore_pkgs` at build time,
/// sourcing a requirements list from `requirements.txt` or (for uv projects)
/// `uv export`, and reports what it installed.
///
/// It installs the wheels for the image's platform and Python version when it
/// installs with uv and knows them ([`image_wheel_args`]), on a native build
/// as on a cross-build, and for the host otherwise.
///
/// The public SDK is installed from the app's requirements. Its native runtime
/// is placed separately ([`copy_python_runtime`], [`image_python_runtime`]).
async fn install_python_deps(
    cx: &BuildCtx<'_>,
    tool: crate::daemon::python::PythonTool,
) -> Result<PythonDeps, BuildError> {
    use crate::daemon::python::PythonTool;
    let deps_dir = cx.dest.join(PYTHON_DEPS_DIR);
    let exported = cx.dest.join("_encore_requirements.txt");

    let requirements = if cx.root_dir.join("requirements.txt").exists() {
        "requirements.txt".to_string()
    } else if tool == PythonTool::Uv && cx.root_dir.join("uv.lock").exists() {
        let args = vec![
            "export".to_string(),
            "--frozen".to_string(),
            "--no-dev".to_string(),
            "--no-hashes".to_string(),
            "--no-emit-project".to_string(),
            // Deployment output must contain the SDK, not a link to its source.
            "--no-editable".to_string(),
            "-o".to_string(),
            exported.to_string_lossy().into_owned(),
        ];
        run_command(cx, "uv", &args, &[]).await?;
        exported.to_string_lossy().into_owned()
    } else {
        return Ok(PythonDeps::None);
    };

    tokio::fs::create_dir_all(&deps_dir)
        .await
        .map_err(|source| BuildError::CopyArtifact {
            from: cx.root_dir.to_path_buf(),
            to: deps_dir.clone(),
            source,
        })?;

    // Install with uv when available (fast), else pip3.
    let use_uv = have_uv(cx.env).await;
    cx.tx
        .status(format!(
            "installing dependencies with {}",
            if use_uv { "uv" } else { "pip3" }
        ))
        .await;

    let mut args: Vec<String> = if use_uv {
        vec!["pip".to_string(), "install".to_string()]
    } else {
        vec!["install".to_string()]
    };
    args.push("--target".to_string());
    args.push(deps_dir.to_string_lossy().into_owned());
    let mut deps = PythonDeps::ForHost;
    if let Some(pinned) = image_wheel_args(cx.platform, cx.python).filter(|_| use_uv) {
        args.extend(pinned);
        deps = PythonDeps::ForTarget;
    }
    args.push("-r".to_string());
    args.push(requirements);
    run_command(cx, if use_uv { "uv" } else { "pip3" }, &args, &[]).await?;

    // The exported requirements file is build scratch — don't ship it.
    let _ = tokio::fs::remove_file(&exported).await;
    Ok(deps)
}

/// The override of the Python runtime the build's environment names, which
/// is kept without guessing its ABI. A cross-build has none: it is the host's.
fn python_runtime_override(env: &super::BuildEnv) -> Option<PathBuf> {
    env.var("ENCORE_PYTHON_RUNTIME_LIB")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
}

/// The directories holding the host's Python runtime and its gateway variant:
/// one holding both, when the build's environment names it, else the
/// installation's, or the components', installed now if they aren't at hand.
async fn python_runtime_dirs(
    env: &super::BuildEnv,
    gateway: bool,
) -> Result<(PathBuf, PathBuf), BuildError> {
    let named = env
        .var("ENCORE_PYTHON_RUNTIME_DIR")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env.var("ENCORE_RUNTIMES_PATH")
                .map(|p| PathBuf::from(p).join("python"))
        });
    if let Some(dir) = named {
        return Ok((dir.clone(), dir));
    }
    let wanted = crate::components::runtimes::for_service("py", gateway);
    crate::components::runtimes::ensure_all(&wanted)
        .await
        .map_err(|error| BuildError::PythonRuntime(error.to_string()))?;
    let dir = |found: Result<PathBuf, encore_lib::toolchain::Error>| {
        found.map_err(|error| BuildError::PythonRuntime(error.to_string()))
    };
    Ok((
        dir(encore_lib::toolchain::python_runtime_dir())?,
        dir(encore_lib::toolchain::python_gateway_runtime_dir())?,
    ))
}

/// The Python runtimes of the image's platform a cross-build takes, the
/// gateway variants too for a service hosting a gateway, as each one's path
/// under `runtimes/python` and its file.
async fn cross_python_runtimes(
    platform: &encore_docker_build::Platform,
    gateway: bool,
) -> Result<Vec<(String, PathBuf)>, BuildError> {
    let gateway: &[&str] = if gateway {
        super::image_bins::PYTHON_GATEWAY_RUNTIMES
    } else {
        &[]
    };
    let mut runtimes = Vec::new();
    for name in super::image_bins::PYTHON_RUNTIMES.iter().chain(gateway) {
        let runtime = super::image_bins::resolve(name, platform)
            .await
            .map_err(|error| BuildError::PythonRuntime(error.to_string()))?;
        runtimes.push((python_runtime_relative(name), runtime));
    }
    Ok(runtimes)
}

/// `name`, one of [`super::image_bins::PYTHON_RUNTIMES`] or their gateway
/// variants, relative to `runtimes/python`.
fn python_runtime_relative(name: &str) -> String {
    name.strip_prefix("runtimes/python/")
        .expect("the Python runtimes are under runtimes/python")
        .to_string()
}

/// The name the build gives an override of the Python runtime, which the
/// loader looks for before the runtime of its ABI.
fn python_runtime_override_name() -> &'static str {
    if cfg!(windows) {
        "_encore_runtime_override.pyd"
    } else {
        "_encore_runtime_override.so"
    }
}

/// Copies the Python runtime into the vendored dependencies at `deps_dir`, of
/// a `dist` release, where the SDK's loader finds it walking up from itself:
/// from the CLI installation, or for a cross-build the target platform's (see
/// [`super::image_bins::PYTHON_RUNTIMES`]).
async fn copy_python_runtime(cx: &BuildCtx<'_>, deps_dir: &Path) -> Result<(), BuildError> {
    if let Some(platform) = cross_platform(cx.platform) {
        for (relative, runtime) in cross_python_runtimes(&platform, cx.gateway).await? {
            copy_file(&runtime, &deps_dir.join(relative)).await?;
        }
    } else if let Some(runtime) = python_runtime_override(cx.env) {
        let dest = deps_dir.join(python_runtime_override_name());
        std::fs::copy(&runtime, &dest).map_err(|source| BuildError::CopyArtifact {
            from: runtime,
            to: dest,
            source,
        })?;
    } else {
        let (runtime_dir, gateway_dir) = python_runtime_dirs(cx.env, cx.gateway).await?;
        // The deployment interpreter selects its ABI at import time.
        copy_python_source(&runtime_dir, deps_dir)?;
        if cx.gateway && gateway_dir != runtime_dir {
            copy_python_source(&gateway_dir, deps_dir)?;
        }
        gateway_runtimes_for(cx.gateway, &runtime_dir, &gateway_dir, deps_dir)?;
    }
    Ok(())
}

/// The Python runtime an image holds once for all its services
/// ([`BuildOutput::runtimes`]), for a service hosting a gateway if `gateway`,
/// as [`copy_python_runtime`] finds it for `platform`, and the variable that
/// points the service's processes at it: the loader takes the file of its ABI
/// from `ENCORE_PYTHON_RUNTIME_DIR`, or an override from
/// `ENCORE_PYTHON_RUNTIME_LIB`.
pub(super) async fn image_python_runtime(
    env: &super::BuildEnv,
    platform: &str,
    gateway: bool,
) -> Result<(Vec<SharedRuntime>, (String, String)), BuildError> {
    let dir = format!("{}/python", super::packaging::RUNTIMES_ROOT);
    let runtimes = if let Some(platform) = cross_platform(platform) {
        cross_python_runtimes(&platform, gateway).await?
    } else if let Some(runtime) = python_runtime_override(env) {
        let name = python_runtime_override_name();
        let runtime = SharedRuntime {
            path: format!("python/{name}"),
            source: runtime,
        };
        let var = (
            "ENCORE_PYTHON_RUNTIME_LIB".to_string(),
            format!("{dir}/{name}"),
        );
        return Ok((vec![runtime], var));
    } else {
        let (runtime_dir, gateway_dir) = python_runtime_dirs(env, gateway).await?;
        if gateway {
            check_gateway_runtimes(&runtime_dir, &gateway_dir)?;
        }
        let variants: &[&str] = if gateway {
            super::image_bins::PYTHON_GATEWAY_RUNTIMES
        } else {
            &[]
        };
        let plain = super::image_bins::PYTHON_RUNTIMES
            .iter()
            .map(|name| (&runtime_dir, name));
        let variants = variants.iter().map(|name| (&gateway_dir, name));
        // Each ABI the installation has: the interpreter selects its own at
        // import time.
        plain
            .chain(variants)
            .map(|(dir, name)| {
                let relative = python_runtime_relative(name);
                let runtime = dir.join(&relative);
                (relative, runtime)
            })
            .filter(|(_, runtime)| runtime.is_file())
            .collect()
    };
    let runtimes = runtimes
        .into_iter()
        .map(|(relative, source)| SharedRuntime {
            path: format!("python/{relative}"),
            source,
        })
        .collect();
    Ok((runtimes, ("ENCORE_PYTHON_RUNTIME_DIR".to_string(), dir)))
}

/// Fails the build of a service hosting a gateway whose installation has a
/// plain runtime, in `runtime_dir`, without its gateway variant in
/// `gateway_dir`, which the service's program loads, rather than fail at
/// import in the image.
fn check_gateway_runtimes(runtime_dir: &Path, gateway_dir: &Path) -> Result<(), BuildError> {
    for (plain, variant) in super::image_bins::PYTHON_RUNTIMES
        .iter()
        .zip(super::image_bins::PYTHON_GATEWAY_RUNTIMES)
        .map(|(plain, variant)| {
            (
                python_runtime_relative(plain),
                python_runtime_relative(variant),
            )
        })
    {
        if runtime_dir.join(&plain).is_file() && !gateway_dir.join(&variant).is_file() {
            return Err(BuildError::PythonRuntime(format!(
                "the service hosts a gateway, whose program loads the runtime's gateway \
                 variant, and {} has none: build it with `cargo xtask build-py-runtime`",
                gateway_dir.join(variant).display()
            )));
        }
    }
    Ok(())
}

/// Keeps the runtime's gateway variant, copied from `runtime_dir` into
/// `deps_dir` with the rest, only for a service hosting a gateway, which
/// loads it; another's image has no use for it. A service hosting one fails
/// the build without it, rather than at import in the image.
fn gateway_runtimes_for(
    gateway: bool,
    runtime_dir: &Path,
    gateway_dir: &Path,
    deps_dir: &Path,
) -> Result<(), BuildError> {
    if gateway {
        return check_gateway_runtimes(runtime_dir, gateway_dir);
    }
    for name in super::image_bins::PYTHON_GATEWAY_RUNTIMES
        .iter()
        .map(|name| python_runtime_relative(name))
    {
        match std::fs::remove_file(deps_dir.join(&name)) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(BuildError::CopyArtifact {
                    from: runtime_dir.join(&name),
                    to: deps_dir.join(name),
                    source,
                });
            }
        }
    }
    Ok(())
}

/// Whether the `uv` package manager is on PATH (probed with `uv --version`).
///
/// Probed in the build's own environment: deciding with the daemon's PATH and
/// then spawning with the client's would pick `uv` and fail to find it.
async fn have_uv(env: &super::BuildEnv) -> bool {
    let mut cmd = Command::new("uv");
    env.apply(&mut cmd);
    cmd.arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Detects the Python entry module, relative to the service root.
pub(super) fn detect_python_entry(root: &Path) -> Option<String> {
    ["main.py", "app.py", "__main__.py", "src/main.py"]
        .into_iter()
        .find(|c| root.join(c).exists())
        .map(String::from)
}

/// The target `platform` (os/arch) when it is not the build host's: a build
/// for it needs the SDK runtimes built for it rather than the installation's.
fn cross_platform(platform: &str) -> Option<encore_docker_build::Platform> {
    if platform_is_host(platform) {
        return None;
    }
    encore_docker_build::Platform::parse(platform)
}

/// Copies `from` to `to`, creating `to`'s directory.
async fn copy_file(from: &Path, to: &Path) -> Result<(), BuildError> {
    let copy_err = |source| BuildError::CopyArtifact {
        from: from.to_path_buf(),
        to: to.to_path_buf(),
        source,
    };
    if let Some(dir) = to.parent() {
        tokio::fs::create_dir_all(dir).await.map_err(copy_err)?;
    }
    tokio::fs::copy(from, to).await.map_err(copy_err)?;
    Ok(())
}

/// The build host's platform, as `os/arch` names it (`linux/amd64`,
/// `darwin/arm64`).
fn host_platform() -> String {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        other => other,
    };
    format!("{os}/{arch}")
}

/// Whether the target `platform` (os/arch) matches the build host, so a host-side
/// dependency install is correct for it.
fn platform_is_host(platform: &str) -> bool {
    match platform.split_once('/') {
        Some(_) => platform == host_platform(),
        None => true,
    }
}

/// Copies the Python service at `root`, in the app at `app_root`, into `dest`
/// as its release, returning the number of files copied.
///
/// A release holds what a checkout of the app's repository would: the files
/// the app's `.gitignore` and `.encoreignore` files leave, read as the parser
/// reads them ([`app_walker`]). So a build on a developer's machine ships what
/// a build from git does, and nothing the developer keeps to themselves. An
/// `.encoreignore` entry such as `!models/local.bin` puts a file back. Left
/// out whatever the ignore files say: [`is_local_file`]s,
/// [`PYTHON_COPY_EXCLUDES`], environments and caches. Copied whatever they
/// say: the service's [`GENERATED_DIR`].
///
/// [`app_walker`]: encore_parser::discover::app_walker
pub(super) fn copy_python_release(
    app_root: &Path,
    root: &Path,
    dest: &Path,
) -> Result<u64, BuildError> {
    // From the app root, so its ignore files apply to a service below it.
    let start = if root.starts_with(app_root) {
        app_root
    } else {
        root
    };
    let service = root.to_path_buf();
    let walk = encore_parser::discover::app_walker(start)
        .filter_entry(move |entry| {
            let path = entry.path();
            if !entry.file_type().is_some_and(|t| t.is_dir()) || path == service {
                return true;
            }
            if !path.starts_with(&service) {
                // Only the way down to the service.
                return service.starts_with(path);
            }
            !is_left_out_dir(&service, path)
        })
        .build();

    let copy_err = |from: &Path, to: &Path, source: std::io::Error| BuildError::CopyArtifact {
        from: from.to_path_buf(),
        to: to.to_path_buf(),
        source,
    };
    std::fs::create_dir_all(dest).map_err(|e| copy_err(root, dest, e))?;
    // What a symlink may lead to: a file of the app the release would hold
    // anyway, never one it leaves out nor one of the developer's elsewhere
    // on the machine.
    let app = encore_lib::paths::canonicalize(start).map_err(|e| copy_err(start, dest, e))?;
    let mut copier = Copier {
        shipped: shipped_files(start)?,
        app,
        copying: Vec::new(),
    };
    let mut copied = 0;
    for entry in walk {
        let entry = entry.map_err(|e| BuildError::ReadSource(e.to_string()))?;
        let from = entry.path();
        let Ok(rel) = from.strip_prefix(root) else {
            continue;
        };
        // The walk goes into directories itself; a symlink is the copier's.
        if rel.as_os_str().is_empty() || entry.file_type().is_some_and(|t| t.is_dir()) {
            continue;
        }
        copied += copier.copy(from, &dest.join(rel), false)?;
    }

    let generated = root.join(GENERATED_DIR);
    if generated.is_dir() {
        copied += copier.copy(&generated, &dest.join(GENERATED_DIR), false)?;
    }
    Ok(copied)
}

/// The files of the app at `app_root` a release would hold, canonical: what
/// the ignore files leave, but for [`is_local_file`]s and what is in an
/// [`is_excluded_dir`]. What a symlink may be followed to.
fn shipped_files(app_root: &Path) -> Result<HashSet<PathBuf>, BuildError> {
    let walk = encore_parser::discover::app_walker(app_root)
        .filter_entry(|entry| {
            !(entry.file_type().is_some_and(|t| t.is_dir()) && is_excluded_dir(entry.path()))
        })
        .build();
    let mut shipped = HashSet::new();
    for entry in walk {
        let entry = entry.map_err(|e| BuildError::ReadSource(e.to_string()))?;
        let local = entry.file_name().to_str().is_some_and(is_local_file);
        if entry.file_type().is_some_and(|t| t.is_file())
            && !local
            && let Ok(path) = encore_lib::paths::canonicalize(entry.path())
        {
            shipped.insert(path);
        }
    }
    Ok(shipped)
}

/// Copies what a Python release holds of a file or directory the release
/// walk reached, or its whole [`GENERATED_DIR`]: without [`is_local_file`]s
/// and the directories [`is_left_out_dir`] names, and following a symlink
/// only to what is in the app. One leading out of it, or to nothing, is left
/// out, as the parser leaves out a `.env` file reached through one, and so is
/// one leading to a directory it is in itself: a link back up the tree. A file
/// reached through one is copied only if the release would hold it anyway, so
/// no link copies an ignored or local file under a name of its own.
struct Copier {
    /// The files the release may hold, canonical: see [`shipped_files`].
    shipped: HashSet<PathBuf>,
    /// The app's root, canonical.
    app: PathBuf,
    /// The directories being copied, canonical, outermost first.
    copying: Vec<PathBuf>,
}

impl Copier {
    /// Copies `from` to `to`, returning the number of files copied. `linked`
    /// says a symlink led to it.
    fn copy(&mut self, from: &Path, to: &Path, linked: bool) -> Result<u64, BuildError> {
        let copy_err = |source: std::io::Error| BuildError::CopyArtifact {
            from: from.to_path_buf(),
            to: to.to_path_buf(),
            source,
        };
        let name = from.file_name().and_then(|name| name.to_str());
        if name.is_some_and(is_local_file) {
            return Ok(0);
        }
        let link = std::fs::symlink_metadata(from)
            .map_err(copy_err)?
            .file_type()
            .is_symlink();
        if link {
            let Ok(target) = encore_lib::paths::canonicalize(from) else {
                return Ok(0);
            };
            let within = |dir: &Path| dir.starts_with(&target);
            let up_the_tree = from
                .parent()
                .and_then(|dir| encore_lib::paths::canonicalize(dir).ok())
                .is_some_and(|dir| within(&dir))
                || self.copying.iter().any(|dir| within(dir));
            if !target.starts_with(&self.app) || up_the_tree {
                return Ok(0);
            }
        }
        let linked = linked || link;
        if !from.is_dir() {
            let shipped = encore_lib::paths::canonicalize(from)
                .is_ok_and(|path| self.shipped.contains(&path));
            if linked && !shipped {
                return Ok(0);
            }
            if let Some(dir) = to.parent() {
                std::fs::create_dir_all(dir).map_err(copy_err)?;
            }
            std::fs::copy(from, to).map_err(copy_err)?;
            return Ok(1);
        }
        std::fs::create_dir_all(to).map_err(copy_err)?;
        self.copying
            .push(encore_lib::paths::canonicalize(from).map_err(copy_err)?);
        let mut copied = 0;
        let entries = std::fs::read_dir(from).map_err(copy_err);
        let outcome = entries.and_then(|entries| {
            for entry in entries {
                let path = entry.map_err(copy_err)?.path();
                if !(path.is_dir() && is_excluded_dir(&path)) {
                    let name = path.file_name().unwrap_or_default().to_owned();
                    copied += self.copy(&path, &to.join(name), linked)?;
                }
            }
            Ok(copied)
        });
        self.copying.pop();
        outcome
    }
}

/// Whether the directory `dir`, below the Python service at `root`, is left
/// out of the release walk: one [`is_excluded_dir`] names, or its
/// [`GENERATED_DIR`], which is copied whatever the ignore files say.
fn is_left_out_dir(root: &Path, dir: &Path) -> bool {
    is_excluded_dir(dir)
        || (dir.parent() == Some(root) && dir.file_name() == Some(GENERATED_DIR.as_ref()))
}

/// Whether the directory `dir` is never in a Python release, whatever the
/// ignore files say: [`PYTHON_COPY_EXCLUDES`], an environment or a tool's
/// cache.
fn is_excluded_dir(dir: &Path) -> bool {
    dir.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            PYTHON_COPY_EXCLUDES.contains(&name)
                || encore_parser::discover::ENVIRONMENT_DIRS.contains(&name)
        })
        || encore_parser::discover::is_virtualenv(dir)
}

/// Whether a file called `name` is one a release never holds, wherever it
/// is: the developer's own values (`secrets.user.toml`, a
/// `<name>.user.config.<ext>`, `.env.local`), and the values tests read
/// (`secrets.test.toml`, and the developer's own `secrets.test.user.toml`,
/// which may hold real credentials). A deployed service gets its secrets and configs
/// through its runtime config, and what `.env` files set through the
/// metadata, so it reads none of them.
pub(super) fn is_local_file(name: &str) -> bool {
    name == encore_lib::secrets_user::FILE
        || name == encore_lib::secrets_user::TEST_FILE
        || name == encore_lib::secrets_user::TEST_USER_FILE
        || name == ".env.local"
        || name.contains(".user.config.")
}

/// Recursively copies `src` into `dst`, skipping [`PYTHON_COPY_EXCLUDES`]
/// and virtual environments at every level. Returns the number of files
/// copied.
fn copy_python_source(src: &Path, dst: &Path) -> Result<u64, BuildError> {
    let copy_err = |from: &Path, to: &Path, source: std::io::Error| BuildError::CopyArtifact {
        from: from.to_path_buf(),
        to: to.to_path_buf(),
        source,
    };

    std::fs::create_dir_all(dst).map_err(|e| copy_err(src, dst, e))?;
    let mut copied = 0;
    let entries = std::fs::read_dir(src).map_err(|e| copy_err(src, dst, e))?;
    for entry in entries {
        let entry = entry.map_err(|e| copy_err(src, dst, e))?;
        let name = entry.file_name();
        let from = entry.path();
        if name.to_str().is_some_and(|name| {
            PYTHON_COPY_EXCLUDES.contains(&name)
                || encore_parser::discover::ENVIRONMENT_DIRS.contains(&name)
        }) || encore_parser::discover::is_virtualenv(&from)
        {
            continue;
        }
        let to = dst.join(&name);
        let file_type = entry.file_type().map_err(|e| copy_err(&from, &to, e))?;
        if file_type.is_dir() {
            copied += copy_python_source(&from, &to)?;
        } else {
            std::fs::copy(&from, &to).map_err(|e| copy_err(&from, &to, e))?;
            copied += 1;
        }
    }
    Ok(copied)
}

/// TOML keys whose string values are filesystem references in Python
/// dependency manifests (`[tool.uv.sources] pkg = { path = ".." }`, uv.lock's
/// `source = { editable = ".." }`, …).
const MANIFEST_PATH_KEYS: &[&str] = &["path", "editable", "directory"];

/// Rewrites relative filesystem references in the copied dependency manifests
/// (`pyproject.toml`, `uv.lock`) to absolute paths resolved against the
/// original service root. The artifact lives at a different directory depth
/// than the source, so a relative path dependency (e.g. a monorepo-local
/// package) would otherwise dangle. Only values that name an existing path
/// relative to the service root are touched, and the resulting artifact is
/// machine-local — inherent to path dependencies. Returns the number of
/// rewritten values.
fn absolutize_manifest_paths(root: &Path, dest: &Path) -> Result<u32, BuildError> {
    let mut rewritten = 0;
    for name in ["pyproject.toml", "uv.lock"] {
        let file = dest.join(name);
        let text = match std::fs::read_to_string(&file) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(BuildError::RewriteManifest {
                    path: file,
                    message: e.to_string(),
                });
            }
        };
        let mut doc: toml_edit::DocumentMut =
            text.parse()
                .map_err(|e: toml_edit::TomlError| BuildError::RewriteManifest {
                    path: file.clone(),
                    message: e.to_string(),
                })?;

        let changed = absolutize_item(None, doc.as_item_mut(), root);
        if changed > 0 {
            std::fs::write(&file, doc.to_string()).map_err(|e| BuildError::RewriteManifest {
                path: file,
                message: e.to_string(),
            })?;
            rewritten += changed;
        }
    }
    Ok(rewritten)
}

fn absolutize_item(key: Option<&str>, item: &mut toml_edit::Item, root: &Path) -> u32 {
    match item {
        toml_edit::Item::Table(table) => table
            .iter_mut()
            .map(|(k, v)| absolutize_item(Some(k.get()), v, root))
            .sum(),
        toml_edit::Item::ArrayOfTables(tables) => tables
            .iter_mut()
            .flat_map(|t| {
                t.iter_mut()
                    .map(|(k, v)| absolutize_item(Some(k.get()), v, root))
            })
            .sum(),
        toml_edit::Item::Value(value) => absolutize_value(key, value, root),
        toml_edit::Item::None => 0,
    }
}

fn absolutize_value(key: Option<&str>, value: &mut toml_edit::Value, root: &Path) -> u32 {
    match value {
        toml_edit::Value::InlineTable(table) => table
            .iter_mut()
            .map(|(k, v)| absolutize_value(Some(k.get()), v, root))
            .sum(),
        toml_edit::Value::Array(array) => array
            .iter_mut()
            .map(|v| absolutize_value(None, v, root))
            .sum(),
        toml_edit::Value::String(s) => {
            let Some(key) = key else { return 0 };
            if !MANIFEST_PATH_KEYS.contains(&key) {
                return 0;
            }
            let raw = Path::new(s.value());
            if !raw.is_relative() {
                return 0;
            }
            let joined = root.join(raw);
            if !joined.exists() {
                return 0;
            }
            let abs = encore_lib::paths::canonicalize(&joined).unwrap_or(joined);
            let decor = s.decor().clone();
            *s = toml_edit::Formatted::new(abs.to_string_lossy().into_owned());
            *s.decor_mut() = decor;
            1
        }
        _ => 0,
    }
}

/// Spawns `cargo args` in the service's `root_dir`, streaming its stderr (the
/// human-readable build progress and diagnostics) to the client while parsing
/// the JSON artifact messages on stdout. Returns the executables produced by
/// binary targets, honoring build cancellation.
async fn run_cargo_artifacts(
    cx: &BuildCtx<'_>,
    args: &[String],
) -> Result<Vec<PathBuf>, BuildError> {
    let (status, executables) = run_cargo(
        cx.env,
        cx.root_dir,
        args,
        cx.tx.clone(),
        cx.cancel,
        |mut lines| async move {
            let mut executables = Vec::new();
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(built) = crate::daemon::rust::BuiltBinary::from_message(&line) {
                    executables.push(built.executable);
                }
            }
            executables
        },
    )
    .await?;
    match status.success() {
        true => Ok(executables),
        false => Err(BuildError::CommandFailed(status.code().unwrap_or(1))),
    }
}

/// The lines of a cargo command's stdout.
pub(super) type CargoStdout = tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>;

/// Runs cargo with `args` in `dir`, streaming its stderr (progress, and
/// diagnostics unless `args` ask for them on stdout) to `stderr` while `read`
/// reads its stdout, and returns how it exited with what `read` made of it.
/// Cancelling `cancel` kills it.
pub(super) async fn run_cargo<T, F, Fut>(
    env: &super::BuildEnv,
    dir: &Path,
    args: &[String],
    stderr: BuildTx,
    cancel: &CancellationToken,
    read: F,
) -> Result<(std::process::ExitStatus, T), BuildError>
where
    T: Send + 'static,
    F: FnOnce(CargoStdout) -> Fut,
    Fut: std::future::Future<Output = T> + Send + 'static,
{
    let mut cmd = Command::new("cargo");
    env.apply(&mut cmd);
    cmd.args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Kill the child if this task is dropped (build cancelled).
        .kill_on_drop(true);

    let mut child = cmd.spawn().map_err(|source| BuildError::Spawn {
        program: "cargo".to_string(),
        source,
    })?;

    let err_pump = tokio::spawn(super::pump(
        child.stderr.take().expect("stderr is piped"),
        stderr,
        true,
    ));
    let stdout = child.stdout.take().expect("stdout is piped");
    let out_task = tokio::spawn(read(tokio::io::BufReader::new(stdout).lines()));

    let status = tokio::select! {
        status = child.wait() => status,
        _ = cancel.cancelled() => {
            let _ = child.start_kill();
            child.wait().await
        }
    };
    let read = out_task
        .await
        .map_err(|e| BuildError::Join(e.to_string()))?;
    let _ = err_pump.await;

    let status = status.map_err(|e| BuildError::Wait(e.to_string()))?;
    Ok((status, read))
}

struct TsBuild(encore_parser::ir::TsBuild);

#[async_trait]
impl BuildStrategy for TsBuild {
    async fn build(&self, cx: &BuildCtx<'_>) -> Result<BuildOutput, BuildError> {
        let external = ts_external(cx.root_dir, &self.0, cx.ts_entry.is_some(), cx.bun)?;

        // 1. Bundle the entrypoints into the output directory with rolldown:
        //    the entry Encore generates for a framework service, else the
        //    configured (or detected) ones.
        cx.tx.status("bundling with rolldown").await;
        let entrypoints = match cx.ts_entry {
            Some(entry) => vec![entry.to_string_lossy().into_owned()],
            None => self.0.entrypoints.clone(),
        };
        let workers: Vec<(String, String)> = worker_entries(cx)
            .map(|(worker, entry)| (worker.to_string(), entry.to_string()))
            .collect();
        let program = js_program(cx.bun);
        let (entry, worker_commands) = if workers.is_empty() && cx.main {
            let entry =
                encore_ts_build::bundle(cx.root_dir, cx.dest, &entrypoints, &external).await?;
            (entry, Default::default())
        } else {
            // The Workers' entries in the same bundle, sharing its chunks.
            let main = cx.main.then_some(entrypoints.as_slice());
            let bundled = encore_ts_build::bundle_with_workers(
                cx.root_dir,
                cx.dest,
                main,
                &workers,
                &external,
            )
            .await?;
            let commands = bundled
                .workers
                .into_iter()
                .map(|(worker, file)| (worker, vec![program.to_string(), format!("/app/{file}")]))
                .collect();
            (bundled.main, commands)
        };

        // 2. Assemble a flat, self-contained node_modules of the packages kept
        //    out of the bundle — the externals plus any force-hoisted extras —
        //    and their runtime dependency closures; everything else is inlined
        //    in the bundle (blocking fs work → spawn_blocking).
        cx.tx.status("assembling node_modules").await;
        let root = cx.root_dir.to_path_buf();
        let dest_node_modules = cx.dest.join("node_modules");
        // Bun's modules come with Bun.
        let mut packages: Vec<String> = external.into_iter().filter(|p| p != "bun").collect();
        packages.extend(self.0.hoist.iter().cloned());
        let report = tokio::task::spawn_blocking(move || {
            encore_ts_build::assemble(&root, &dest_node_modules, &packages)
        })
        .await
        .map_err(|e| BuildError::Join(e.to_string()))??;

        // Surface non-fatal problems as warnings.
        for name in &report.unresolved {
            cx.tx
                .errline(format!("warning: unresolved dependency \"{name}\""))
                .await;
        }
        for c in &report.conflicts {
            cx.tx
                .errline(format!(
                    "warning: version conflict for \"{}\" (kept {}, dropped {})",
                    c.name,
                    c.kept.display(),
                    c.ignored.display()
                ))
                .await;
        }
        cx.tx
            .status(format!("bundled {} dependenc(ies)", report.copied.len()))
            .await;

        // The native modules `@encore.dev/sdk` and `@encore.dev/framework` load are
        // staged into them after the build, as for every TypeScript service
        // ([`stage_ts_native_modules`]).
        if !platform_is_host(cx.platform) {
            cx.tx
                .errline(format!(
                    "warning: node_modules is the build host's install; packages with \
                     native addons may not match the target platform {}",
                    cx.platform
                ))
                .await;
        }
        // The assembled `node_modules` is the cache-stable dependencies layer;
        // the bundle is the implicit compiled layer.
        Ok(BuildOutput {
            layers: vec![LayerSpec {
                kind: LayerKind::Dependencies,
                subpaths: vec!["node_modules".to_string()],
            }],
            // A single-entry bundle has a known ESM entry; run it as `encore
            // run` does.
            entrypoint: entry.map(|f| vec![program.to_string(), format!("/app/{f}")]),
            env: Vec::new(),
            workers: worker_commands,
            runtimes: Vec::new(),
        })
    }
}

/// The packages a TypeScript service's bundle leaves as runtime imports: the
/// SDK, which wraps the native runtime (its napi.cjs loads
/// `encore-runtime.node` at runtime), so it must stay a real node_modules
/// package rather than be inlined into the bundle; a framework service's
/// `@encore.dev/framework`, which likewise wraps a native module of its own (the
/// request decoder); Bun's own modules on Bun; the dependencies of the
/// service at `root` a bundle can't hold, as Prisma's client and native
/// addons (see [`encore_ts_build::unbundleable`]), but for those configured
/// to be inlined; and the configured ones.
pub(super) fn ts_external(
    root: &Path,
    ts: &encore_parser::ir::TsBuild,
    framework: bool,
    bun: bool,
) -> Result<Vec<String>, encore_ts_build::AssembleError> {
    let mut external = vec!["@encore.dev/sdk".to_string()];
    if framework {
        external.push("@encore.dev/framework".to_string());
    }
    if bun {
        external.push("bun".to_string());
    }
    let detected = encore_ts_build::unbundleable(root)?;
    for pkg in detected
        .iter()
        .filter(|pkg| !ts.inline.contains(pkg))
        .chain(&ts.external)
    {
        if !external.contains(pkg) {
            external.push(pkg.clone());
        }
    }
    Ok(external)
}

/// The program a TypeScript service's bundle runs with.
pub(super) fn js_program(bun: bool) -> &'static str {
    if bun { "bun" } else { "node" }
}

/// A native module an npm package of Encore's loads, which the package as
/// published does not hold, and how a build finds it.
pub(super) struct NativeModule {
    /// Its file name, which the package looks for.
    pub file: &'static str,
    /// The variable naming the file, which the package reads first.
    pub env: &'static str,
    /// The target platform's, for a cross-build (see [`super::image_bins`]).
    image_bin: &'static str,
    /// The installation's, or the component's.
    installed: fn() -> Result<PathBuf, encore_lib::toolchain::Error>,
    /// The component that has it, when the installation doesn't.
    component: &'static str,
    /// What a build that needs it but finds none on the host says: why it
    /// is needed and how to get it. Such a build fails, rather than its
    /// program at startup. `None` leaves a missing one to fail the copy.
    missing: Option<&'static str>,
}

/// `@encore.dev/sdk`'s native runtime.
pub(super) const SDK_RUNTIME: NativeModule = NativeModule {
    file: "encore-runtime.node",
    env: "ENCORE_RUNTIME_LIB",
    image_bin: super::image_bins::TS_RUNTIME,
    installed: encore_lib::toolchain::ts_runtime_path,
    component: "runtime/ts",
    missing: None,
};

/// `@encore.dev/sdk`'s native runtime's gateway variant (`encore-sdk-ts` with
/// its `gateway` feature), which a gateway program, one `ENCORE_GATEWAY_LISTEN`
/// is set for, loads instead of [`SDK_RUNTIME`].
pub(super) const SDK_GATEWAY_RUNTIME: NativeModule = NativeModule {
    file: "encore-runtime-gateway.node",
    env: "ENCORE_GATEWAY_RUNTIME_LIB",
    image_bin: super::image_bins::TS_GATEWAY_RUNTIME,
    installed: encore_lib::toolchain::ts_gateway_runtime_path,
    component: "runtime/ts-gateway",
    missing: Some(
        "the service hosts a gateway, whose program loads the runtime's gateway variant: \
         build it with `cargo xtask build-ts-runtime`, or set ENCORE_GATEWAY_RUNTIME_LIB to it",
    ),
};

/// `@encore.dev/framework`'s request decoder (parser ADR 0010).
pub(super) const API_RUNTIME: NativeModule = NativeModule {
    file: "encore-api.node",
    env: "ENCORE_API_RUNTIME_LIB",
    image_bin: super::image_bins::TS_API_RUNTIME,
    installed: encore_lib::toolchain::ts_api_runtime_path,
    component: "runtime/ts",
    missing: None,
};

/// Copies the native modules Encore's npm packages load, which they are
/// published without, into each copy of those packages in the release of a
/// TypeScript service: the SDK's runtime into `@encore.dev/sdk`, the request
/// decoder into `@encore.dev/framework`. By the service's language, whatever built
/// it: the `node_modules` a TypeScript build assembles, or one a package
/// script or custom command wrote, such as a Next.js standalone server's,
/// which traces the SDK's loader but not the runtime it looks for at startup.
///
/// Each package looks for its module walking up from its loader, trying each
/// directory's `dist/` too, so the package's `dist/` comes before its own
/// directory: that is where they go, over the host's copies a package built
/// in a checkout has.
///
/// A service built for an image gets none in its release: it names them in
/// `output` for the image to hold once ([`BuildOutput::runtimes`]), and the
/// variable each package reads first points its processes at them.
pub(super) async fn stage_ts_native_modules(
    cx: &BuildCtx<'_>,
    output: &mut BuildOutput,
) -> Result<(), BuildError> {
    if cx.lang != encore_parser::ir::ServiceLang::TypeScript {
        return Ok(());
    }
    let dest = cx.dest.to_path_buf();
    let (sdks, apis) = tokio::task::spawn_blocking(move || encore_packages(&dest))
        .await
        .map_err(|e| BuildError::Join(e.to_string()))?
        .map_err(|source| BuildError::ReadRelease {
            dir: cx.dest.to_path_buf(),
            source,
        })?;
    if cx.shared_runtimes {
        let mut modules = Vec::new();
        if !sdks.is_empty() {
            modules.push(&SDK_RUNTIME);
            if cx.gateway {
                modules.push(&SDK_GATEWAY_RUNTIME);
            }
        }
        if !apis.is_empty() {
            modules.push(&API_RUNTIME);
        }
        for module in modules {
            let path = format!("js/{}", module.file);
            output.env.push((
                module.env.to_string(),
                format!("{}/{path}", super::packaging::RUNTIMES_ROOT),
            ));
            output.runtimes.push(SharedRuntime {
                path,
                source: native_module(cx.env, cx.platform, module).await?,
            });
        }
        return Ok(());
    }
    for sdk in &sdks {
        stage_sdk_runtimes(cx, &sdk.join("dist")).await?;
    }
    for api in &apis {
        stage_native(cx, &API_RUNTIME, &api.join("dist")).await?;
    }
    Ok(())
}

/// The copies of `@encore.dev/sdk` and of `@encore.dev/framework` in a
/// `node_modules` below `dest`, at any depth: a package manager may nest one,
/// and pnpm keeps the real one in its store, `node_modules/.pnpm`. Links are
/// not followed: one leads to a copy that is not the release's own, or to
/// none in the image. So a package is the release's own only when it and its
/// `dist/`, if it has one, are directories, not links to them.
fn encore_packages(dest: &Path) -> std::io::Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    let (mut sdks, mut apis) = (Vec::new(), Vec::new());
    let mut dirs = vec![dest.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let in_node_modules = dir.file_name().is_some_and(|name| name == "node_modules");
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let path = entry.path();
            if in_node_modules && entry.file_name() == "@encore.dev" {
                for (name, found) in [("sdk", &mut sdks), ("framework", &mut apis)] {
                    let package = path.join(name);
                    let dist = match std::fs::symlink_metadata(package.join("dist")) {
                        Ok(meta) => meta.is_dir(),
                        Err(err) => err.kind() == std::io::ErrorKind::NotFound,
                    };
                    if dist && std::fs::symlink_metadata(&package).is_ok_and(|meta| meta.is_dir()) {
                        found.push(package);
                    }
                }
            }
            dirs.push(path);
        }
    }
    sdks.sort();
    apis.sort();
    Ok((sdks, apis))
}

/// Copies `@encore.dev/sdk`'s native runtime into `dir`, the assembled
/// package's `dist/`, and for a service hosting a gateway, the runtime's
/// gateway variant, which its program loads instead; another's image has no
/// use for it. A service hosting one fails the build without it, rather than
/// at startup in the image.
async fn stage_sdk_runtimes(cx: &BuildCtx<'_>, dir: &Path) -> Result<(), BuildError> {
    stage_native(cx, &SDK_RUNTIME, dir).await?;
    if cx.gateway {
        stage_native(cx, &SDK_GATEWAY_RUNTIME, dir).await?;
    }
    Ok(())
}

/// Copies the native module `module` into the directory `dir` of an
/// assembled package, as [`native_module`] finds it. A file already there is
/// replaced, not written to: it may be a link, or a hard link, to a file
/// outside the release.
async fn stage_native(
    cx: &BuildCtx<'_>,
    module: &NativeModule,
    dir: &Path,
) -> Result<(), BuildError> {
    let runtime = native_module(cx.env, cx.platform, module).await?;
    let to = dir.join(module.file);
    match tokio::fs::remove_file(&to).await {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
            return Err(BuildError::CopyArtifact {
                from: runtime,
                to,
                source: err,
            });
        }
        _ => {}
    }
    copy_file(&runtime, &to).await
}

/// The native module `module` built for `platform`. It is found the way
/// `encore run` finds it, but in the build's environment `env`: its variable,
/// else `js/` under `ENCORE_RUNTIMES_PATH`, else the installation's copy.
/// Those are built for the host, so a cross-build takes the target
/// platform's instead. A module with a [`NativeModule::missing`] message
/// must exist.
pub(super) async fn native_module(
    env: &super::BuildEnv,
    platform: &str,
    module: &NativeModule,
) -> Result<PathBuf, BuildError> {
    if let Some(platform) = cross_platform(platform) {
        return super::image_bins::resolve(module.image_bin, &platform)
            .await
            .map_err(|error| BuildError::TsRuntime(error.to_string()));
    }
    let named = env
        .var(module.env)
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env.var("ENCORE_RUNTIMES_PATH")
                .filter(|p| !p.is_empty())
                .map(|p| PathBuf::from(p).join("js").join(module.file))
        });
    let path = match named {
        Some(path) => path,
        None => {
            // The installation's, or the component's, installed now if it
            // isn't at hand.
            crate::components::runtimes::ensure(module.component)
                .await
                .map_err(|error| BuildError::TsRuntime(error.to_string()))?;
            (module.installed)().map_err(|error| BuildError::TsRuntime(error.to_string()))?
        }
    };
    match module.missing {
        Some(why) if !path.is_file() => Err(BuildError::TsRuntime(format!(
            "there is no {} at {}; {why}",
            module.file,
            path.display()
        ))),
        _ => Ok(path),
    }
}

/// Spawn `program args` in the service's `root_dir` with `envs` set, streaming
/// its output to the client and honoring build cancellation. Returns an error
/// if it can't start or exits non-zero.
async fn run_command(
    cx: &BuildCtx<'_>,
    program: &str,
    args: &[String],
    envs: &[(&str, String)],
) -> Result<(), BuildError> {
    run_in(cx.root_dir, cx.env, cx.tx, cx.cancel, program, args, envs).await
}

/// Spawn `program args` in `dir`, in the build's environment `env` with
/// `envs` set, streaming its output to `tx` and killing it if `cancel` fires.
/// Returns an error if it can't start or exits non-zero.
pub(super) async fn run_in(
    dir: &Path,
    env: &super::BuildEnv,
    tx: &BuildTx,
    cancel: &CancellationToken,
    program: &str,
    args: &[String],
    envs: &[(&str, String)],
) -> Result<(), BuildError> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    run_prepared(cmd, program, dir, env, tx, cancel, envs).await
}

/// [`run_in`] for a command whose arguments are already set, as a build hook
/// sets its shell's ([`super::hooks`]): `program` names it in errors.
pub(super) async fn run_prepared(
    mut cmd: Command,
    program: &str,
    dir: &Path,
    env: &super::BuildEnv,
    tx: &BuildTx,
    cancel: &CancellationToken,
    envs: &[(&str, String)],
) -> Result<(), BuildError> {
    env.apply(&mut cmd);
    cmd.current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Kill the child if this task is dropped (build cancelled).
        .kill_on_drop(true);
    for (k, v) in envs {
        cmd.env(k, v);
    }

    let mut child = cmd.spawn().map_err(|source| BuildError::Spawn {
        program: program.to_string(),
        source,
    })?;

    // Pump stdout/stderr to the client, tagged with the service name (via `tx`).
    let out_pump = tokio::spawn(super::pump(
        child.stdout.take().expect("stdout is piped"),
        tx.clone(),
        false,
    ));
    let err_pump = tokio::spawn(super::pump(
        child.stderr.take().expect("stderr is piped"),
        tx.clone(),
        true,
    ));

    let status = tokio::select! {
        status = child.wait() => status,
        _ = cancel.cancelled() => {
            let _ = child.start_kill();
            child.wait().await
        }
    };
    let _ = out_pump.await;
    let _ = err_pump.await;

    match status {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => Err(BuildError::CommandFailed(s.code().unwrap_or(1))),
        Err(e) => Err(BuildError::Wait(e.to_string())),
    }
}

#[cfg(test)]
mod cross_platform_tests {
    use super::*;

    fn platform(s: &str) -> encore_docker_build::Platform {
        encore_docker_build::Platform::parse(s).unwrap()
    }

    #[test]
    fn linux_images_install_manylinux_wheels_for_their_arch() {
        assert_eq!(
            wheel_platform(&platform("linux/amd64")).as_deref(),
            Some("x86_64-manylinux_2_39")
        );
        assert_eq!(
            wheel_platform(&platform("linux/arm64")).as_deref(),
            Some("aarch64-manylinux_2_39")
        );
        assert_eq!(wheel_platform(&platform("linux/riscv64")), None);
        assert_eq!(wheel_platform(&platform("darwin/arm64")), None);
    }

    #[test]
    fn uv_is_told_the_platform_and_the_python_version() {
        assert_eq!(
            cross_install_args("x86_64-manylinux_2_39", "3.12"),
            [
                "--python-platform",
                "x86_64-manylinux_2_39",
                "--python-version",
                "3.12"
            ]
        );
    }

    #[test]
    fn the_host_platform_is_no_cross_build() {
        assert!(cross_platform("").is_none());
        let host = host_platform();
        assert!(cross_platform(&host).is_none());
        let other = if std::env::consts::ARCH == "aarch64" {
            "linux/amd64"
        } else {
            "linux/arm64"
        };
        assert_eq!(cross_platform(other), Some(platform(other)));
    }

    fn pinned(arch: &str, version: &str) -> Option<Vec<String>> {
        Some(cross_install_args(
            &format!("{arch}-manylinux_2_39"),
            version,
        ))
    }

    #[test]
    fn a_cross_build_pins_the_image_python() {
        assert_eq!(
            image_wheel_args("linux/amd64", Some("3.14")),
            pinned("x86_64", "3.14")
        );
        assert_eq!(
            image_wheel_args("linux/arm64", Some("3.14")),
            pinned("aarch64", "3.14")
        );
    }

    /// `--python-version` can't name a free-threaded Python: uv resolves with
    /// such an interpreter instead, and selects its ABI's wheels.
    #[test]
    fn a_free_threaded_python_is_resolved_with_its_interpreter() {
        assert_eq!(
            cross_install_args("x86_64-manylinux_2_39", "3.15t"),
            [
                "--python-platform",
                "x86_64-manylinux_2_39",
                "--python",
                "3.15t"
            ]
        );
    }

    /// Regression: a build targeting its own host installed for whatever
    /// interpreter uv found, not the image's, and shipped wheels that could
    /// not be imported there.
    #[test]
    fn a_build_for_the_host_pins_the_image_python_too() {
        let host = host_platform();
        let expected = match host.as_str() {
            "linux/amd64" => pinned("x86_64", "3.14"),
            "linux/arm64" => pinned("aarch64", "3.14"),
            // No Linux host: no wheel tag, as no image runs on it.
            _ => None,
        };
        assert_eq!(image_wheel_args(&host, Some("3.14")), expected);
        // An empty platform is the host's.
        assert_eq!(image_wheel_args("", Some("3.14")), expected);
    }

    #[test]
    fn nothing_is_pinned_without_a_version_or_a_linux_image() {
        assert_eq!(image_wheel_args("linux/amd64", None), None);
        assert_eq!(image_wheel_args("darwin/arm64", Some("3.14")), None);
        assert_eq!(image_wheel_args("linux/riscv64", Some("3.14")), None);
    }
}

#[cfg(test)]
mod ts_gateway_runtime_tests {
    use super::*;

    /// An installation's `runtimes/`, with the TypeScript runtime and, if
    /// `variant`, its gateway variant.
    fn installation(variant: bool) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("js")).unwrap();
        std::fs::write(dir.path().join("js").join(SDK_RUNTIME.file), "runtime").unwrap();
        if variant {
            std::fs::write(
                dir.path().join("js").join(SDK_GATEWAY_RUNTIME.file),
                "gateway",
            )
            .unwrap();
        }
        dir
    }

    /// Stages the runtimes from `runtimes` into a fresh `@encore.dev/sdk`, for
    /// a service hosting a gateway if `gateway`.
    async fn sdk_of(runtimes: &Path, gateway: bool) -> Result<tempfile::TempDir, BuildError> {
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        tokio::spawn(async move { while rx.recv().await.is_some() {} });
        let tx = super::super::BuildTx::root(tx);
        let env = super::super::BuildEnv::new(
            [(
                "ENCORE_RUNTIMES_PATH".to_string(),
                runtimes.to_string_lossy().into_owned(),
            )]
            .into(),
        );
        let cancel = CancellationToken::new();
        let integrations = Default::default();
        let sdk = tempfile::tempdir().unwrap();
        let cx = BuildCtx {
            name: "edge",
            app_root: runtimes,
            root_dir: runtimes,
            dest: sdk.path(),
            platform: "",
            integrations: &integrations,
            ts_entry: None,
            bun: false,
            lang: encore_parser::ir::ServiceLang::TypeScript,
            gateway,
            workers: &[],
            main: true,
            python_entry: None,
            python: None,
            shared_runtimes: false,
            cargo_built: None,
            env: &env,
            tx: &tx,
            cancel: &cancel,
        };
        stage_sdk_runtimes(&cx, sdk.path()).await?;
        Ok(sdk)
    }

    #[tokio::test]
    async fn only_a_gateway_service_s_sdk_holds_the_runtime_s_gateway_variant() {
        let runtimes = installation(true);
        let service = sdk_of(runtimes.path(), false).await.unwrap();
        let gateway = sdk_of(runtimes.path(), true).await.unwrap();
        for sdk in [&service, &gateway] {
            assert_eq!(
                std::fs::read_to_string(sdk.path().join(SDK_RUNTIME.file)).unwrap(),
                "runtime"
            );
        }
        assert!(!service.path().join(SDK_GATEWAY_RUNTIME.file).exists());
        assert_eq!(
            std::fs::read_to_string(gateway.path().join(SDK_GATEWAY_RUNTIME.file)).unwrap(),
            "gateway"
        );
    }

    #[tokio::test]
    async fn a_gateway_service_without_the_variant_fails_the_build() {
        let runtimes = installation(false);
        sdk_of(runtimes.path(), false).await.unwrap();
        let err = sdk_of(runtimes.path(), true).await.expect_err("an error");
        assert!(
            matches!(&err, BuildError::TsRuntime(msg)
                if msg.contains("gateway variant") && msg.contains("cargo xtask build-ts-runtime")),
            "{err}"
        );
    }

    /// Stages the native modules from `runtimes` into the release `dest` of a
    /// service in `lang`, as after any strategy built it, or for an image if
    /// `shared_runtimes`.
    async fn stage_release(
        runtimes: &Path,
        dest: &Path,
        lang: encore_parser::ir::ServiceLang,
        shared_runtimes: bool,
    ) -> Result<BuildOutput, BuildError> {
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        tokio::spawn(async move { while rx.recv().await.is_some() {} });
        let tx = super::super::BuildTx::root(tx);
        let env = super::super::BuildEnv::new(
            [(
                "ENCORE_RUNTIMES_PATH".to_string(),
                runtimes.to_string_lossy().into_owned(),
            )]
            .into(),
        );
        let cancel = CancellationToken::new();
        let integrations = Default::default();
        let cx = BuildCtx {
            name: "web",
            app_root: runtimes,
            root_dir: runtimes,
            dest,
            platform: "",
            integrations: &integrations,
            ts_entry: None,
            bun: false,
            lang,
            gateway: false,
            workers: &[],
            main: true,
            python_entry: None,
            python: None,
            shared_runtimes,
            cargo_built: None,
            env: &env,
            tx: &tx,
            cancel: &cancel,
        };
        let mut output = BuildOutput::default();
        stage_ts_native_modules(&cx, &mut output).await?;
        Ok(output)
    }

    /// A release a package script wrote, as a Next.js standalone build does:
    /// the SDK's loader in its `node_modules`, without the runtime.
    fn script_release() -> tempfile::TempDir {
        let dest = tempfile::tempdir().unwrap();
        for package in [
            "node_modules/@encore.dev/sdk/dist/internal/runtime/napi",
            "node_modules/@encore.dev/framework/dist",
            "node_modules/.pnpm/@encore.dev+sdk@1.0.0/node_modules/@encore.dev/sdk/dist",
        ] {
            std::fs::create_dir_all(dest.path().join(package)).unwrap();
        }
        std::fs::write(dest.path().join("server.mjs"), "").unwrap();
        dest
    }

    #[tokio::test]
    async fn a_typescript_release_holds_the_native_modules_whatever_built_it() {
        let runtimes = installation(false);
        std::fs::write(runtimes.path().join("js").join(API_RUNTIME.file), "decoder").unwrap();
        let dest = script_release();
        // A link to a copy elsewhere is not the release's own: nothing is
        // written through it.
        let elsewhere = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(elsewhere.path().join("sdk")).unwrap();
        #[cfg(unix)]
        {
            let linked = dest.path().join("app/node_modules/@encore.dev");
            std::fs::create_dir_all(&linked).unwrap();
            std::os::unix::fs::symlink(elsewhere.path().join("sdk"), linked.join("sdk")).unwrap();
        }

        stage_release(
            runtimes.path(),
            dest.path(),
            encore_parser::ir::ServiceLang::TypeScript,
            false,
        )
        .await
        .unwrap();

        for sdk in [
            "node_modules/@encore.dev/sdk",
            "node_modules/.pnpm/@encore.dev+sdk@1.0.0/node_modules/@encore.dev/sdk",
        ] {
            let runtime = dest.path().join(sdk).join("dist").join(SDK_RUNTIME.file);
            assert_eq!(
                std::fs::read_to_string(&runtime).unwrap(),
                "runtime",
                "{sdk}"
            );
        }
        let decoder = dest.path().join("node_modules/@encore.dev/framework/dist");
        assert_eq!(
            std::fs::read_to_string(decoder.join(API_RUNTIME.file)).unwrap(),
            "decoder"
        );
        assert!(!elsewhere.path().join("sdk/dist").exists());
    }

    /// Nothing outside the release is written to through a link in it: not
    /// through a package's linked `dist/`, nor through a link or a hard link
    /// already where a native module goes, which is replaced instead.
    #[cfg(unix)]
    #[tokio::test]
    async fn staging_writes_nothing_through_a_link() {
        let runtimes = installation(false);
        let dest = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_dist = outside.path().join("dist");
        std::fs::create_dir_all(&outside_dist).unwrap();
        let linked_dist = dest.path().join("a/node_modules/@encore.dev/sdk");
        std::fs::create_dir_all(&linked_dist).unwrap();
        std::os::unix::fs::symlink(&outside_dist, linked_dist.join("dist")).unwrap();

        let target = outside.path().join("original.node");
        std::fs::write(&target, "outside").unwrap();
        let symlinked = dest.path().join("b/node_modules/@encore.dev/sdk/dist");
        std::fs::create_dir_all(&symlinked).unwrap();
        std::os::unix::fs::symlink(&target, symlinked.join(SDK_RUNTIME.file)).unwrap();
        let hard_linked = dest.path().join("c/node_modules/@encore.dev/sdk/dist");
        std::fs::create_dir_all(&hard_linked).unwrap();
        std::fs::hard_link(&target, hard_linked.join(SDK_RUNTIME.file)).unwrap();

        stage_release(
            runtimes.path(),
            dest.path(),
            encore_parser::ir::ServiceLang::TypeScript,
            false,
        )
        .await
        .unwrap();

        assert!(!outside_dist.join(SDK_RUNTIME.file).exists());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "outside");
        for dist in [&symlinked, &hard_linked] {
            let staged = dist.join(SDK_RUNTIME.file);
            assert!(
                !std::fs::symlink_metadata(&staged)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(std::fs::read_to_string(&staged).unwrap(), "runtime");
        }
    }

    #[tokio::test]
    async fn an_image_s_release_names_the_native_modules_instead_of_holding_them() {
        let runtimes = installation(false);
        std::fs::write(runtimes.path().join("js").join(API_RUNTIME.file), "decoder").unwrap();
        let dest = script_release();

        let output = stage_release(
            runtimes.path(),
            dest.path(),
            encore_parser::ir::ServiceLang::TypeScript,
            true,
        )
        .await
        .unwrap();

        let sdk = dest.path().join("node_modules/@encore.dev/sdk/dist");
        assert!(!sdk.join(SDK_RUNTIME.file).exists());
        let decoder = dest.path().join("node_modules/@encore.dev/framework/dist");
        assert!(!decoder.join(API_RUNTIME.file).exists());
        let js = runtimes.path().join("js");
        assert_eq!(
            output.runtimes,
            [
                SharedRuntime {
                    path: "js/encore-runtime.node".into(),
                    source: js.join(SDK_RUNTIME.file),
                },
                SharedRuntime {
                    path: "js/encore-api.node".into(),
                    source: js.join(API_RUNTIME.file),
                },
            ]
        );
        assert_eq!(
            output.env,
            [
                (
                    "ENCORE_RUNTIME_LIB".to_string(),
                    "/encore/runtimes/js/encore-runtime.node".to_string()
                ),
                (
                    "ENCORE_API_RUNTIME_LIB".to_string(),
                    "/encore/runtimes/js/encore-api.node".to_string()
                ),
            ]
        );
    }

    #[tokio::test]
    async fn another_language_s_release_gets_no_native_module() {
        let runtimes = installation(false);
        let dest = script_release();
        stage_release(
            runtimes.path(),
            dest.path(),
            encore_parser::ir::ServiceLang::Go,
            false,
        )
        .await
        .unwrap();
        let sdk = dest.path().join("node_modules/@encore.dev/sdk/dist");
        assert!(!sdk.join(SDK_RUNTIME.file).exists());
    }
}

#[cfg(test)]
mod custom_build_tests {
    use super::*;

    /// Runs a custom build of `sh -c script` for a service in `root`, staging
    /// into `dest`, as the TypeScript service it is if `ts`.
    async fn build(
        root: &Path,
        dest: &Path,
        script: &str,
        output: Option<&str>,
        ts: bool,
    ) -> Result<BuildOutput, BuildError> {
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        tokio::spawn(async move { while rx.recv().await.is_some() {} });
        let tx = super::super::BuildTx::root(tx);
        let env = super::super::BuildEnv::default();
        let cancel = CancellationToken::new();
        let integrations = Default::default();
        let cx = BuildCtx {
            name: "web",
            app_root: root,
            root_dir: root,
            dest,
            platform: "",
            integrations: &integrations,
            ts_entry: None,
            bun: false,
            lang: match ts {
                true => encore_parser::ir::ServiceLang::TypeScript,
                false => encore_parser::ir::ServiceLang::Go,
            },
            gateway: false,
            workers: &[],
            main: true,
            python_entry: None,
            python: None,
            shared_runtimes: false,
            cargo_built: None,
            env: &env,
            tx: &tx,
            cancel: &cancel,
        };
        let custom = encore_parser::ir::CustomCmd {
            cmd: vec!["sh".into(), "-c".into(), script.into()],
            output: output.map(Into::into),
            ..Default::default()
        };
        CustomBuild(custom).build(&cx).await
    }

    #[tokio::test]
    async fn a_command_that_writes_nothing_where_it_is_told_fails_the_build() {
        let root = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        // As `tsc` writing to the service's own dist/ does.
        let err = build(
            root.path(),
            dest.path(),
            "mkdir dist && echo 1 > dist/main.js",
            None,
            false,
        )
        .await
        .expect_err("an empty release");
        assert!(matches!(err, BuildError::EmptyOutput { .. }), "{err}");
    }

    #[tokio::test]
    async fn a_command_that_writes_only_directories_fails_the_build() {
        let root = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let err = build(
            root.path(),
            dest.path(),
            "mkdir -p \"$ENCORE_OUTPUT_DIR/dist/assets\"",
            None,
            false,
        )
        .await
        .expect_err("an empty release");
        assert!(matches!(err, BuildError::EmptyOutput { .. }), "{err}");
    }

    #[tokio::test]
    async fn the_declared_output_is_the_entrypoint() {
        let root = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        let output = build(
            root.path(),
            dest.path(),
            "cp /bin/sh \"$ENCORE_OUTPUT_DIR/server\"",
            Some("server"),
            false,
        )
        .await
        .unwrap();
        assert_eq!(output.entrypoint.unwrap(), ["/app/server"]);
    }

    #[tokio::test]
    async fn typescript_output_runs_on_its_runtime_with_its_dependencies() {
        let root = tempfile::tempdir().unwrap();
        let dest = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join("package.json"),
            r#"{ "dependencies": { "zod": "^3" } }"#,
        )
        .unwrap();
        let zod = root.path().join("node_modules/zod");
        std::fs::create_dir_all(&zod).unwrap();
        std::fs::write(zod.join("package.json"), r#"{ "name": "zod" }"#).unwrap();
        let output = build(
            root.path(),
            dest.path(),
            "echo 'console.log(1)' > \"$ENCORE_OUTPUT_DIR/main.mjs\"",
            Some("main.mjs"),
            true,
        )
        .await
        .unwrap();
        assert_eq!(output.entrypoint.unwrap(), ["node", "/app/main.mjs"]);
        assert!(dest.path().join("node_modules/zod/package.json").is_file());
        assert_eq!(output.layers.len(), 1);
    }
}
