//! Workspace build tasks.
//!
//! `cargo xtask build-ts-runtime` builds the `sdk/ts` native runtime
//! (`encore-runtime.node`) for the host platform, with its gateway variant
//! (`encore-runtime-gateway.node`, built with `encore-sdk-ts`'s `gateway`
//! feature), which gateway programs load instead; `--no-gateway` skips it. It
//! regenerates the napi type-def wrappers
//! (`napi.cjs` / `napi.d.cts`) consumed by the `@encore.dev/sdk` package, from
//! the gateway variant's type defs where it was built (the plain runtime's and
//! its gateway functions), and builds that package's `dist/` folder (npm
//! install, tsc, the napi wrappers copied in, tsc-esm-fix), staging both
//! libraries in it and in `runtimes/js/`, for the host target only; `cargo
//! xtask dist` is what cross-compiles a release.
//!
//! `cargo xtask build-ts-api-runtime` does the same for `@encore.dev/framework`, the
//! TypeScript API Framework: it builds its native module (`sdk/ts-api`, napi-rs
//! v3) as `encore-api.node`, builds the package's `dist/` folder, and stages the
//! module in it and in `runtimes/js/`. The package declares its native types by
//! hand, so no wrappers are generated.
//!
//! `cargo xtask build-py-runtime` builds the Python native extension for the host
//! and stages it in the SDK and `runtimes/python/`, with its gateway variant
//! (`_encore_runtime_gateway`, built with `encore-sdk-py`'s `gateway` feature),
//! which gateway programs load instead; `--no-gateway` skips it. It regenerates
//! `_native.pyi` from the gateway variant, so not with `--no-gateway`. With `--wheel`,
//! Maturin builds a native-only wheel of the plain extension into `sdk/py/dist/`. The public Python SDK is built
//! separately with `uv build sdk/py/infra`.
//!
//! `cargo xtask build-go-runtime` is the Go analogue: it builds the SDK core's
//! gateway variant, `encore-sdk-core-gateway` (whose `ffi` feature regenerates
//! the C headers via cbindgen), as a static library for the host platform. It
//! holds the Gateway Core besides everything `encore-sdk-core` does, and every
//! Go program links it, gateway or not. It copies the archive into the `sdk/go`
//! `sdkcore` package's `lib/` and the platform's runtime module
//! (`sdk/go/runtime/<platform>`), where a build links it, and the headers into
//! `sdkcore/include/`. `cargo xtask dist` runs the same build with `--release`.
//!
//! `cargo xtask docs` regenerates the Cloud SDKs' API references in
//! `docs/<lang>/runtime/` (see `docs.rs`); `--check` fails if they are stale.
//!
//! `cargo xtask stage-components` builds the protoc plugin components from
//! their pinned upstream releases and installs them into a component store
//! (`ENCORE_COMPONENTS_DIR`, else `target/components`), where
//! `encore_clientgen`'s tests find them; `--store "$(encore component path)"`
//! stages them for a development daemon. It runs
//! `.github/scripts/components.py stage`, which a release's builds share.
//!
//! `cargo xtask build-image-bins` builds the binaries Encore adds to images — the
//! container supervisor, the gateway and the infra proxy — and the standalone trace
//! collector statically against musl for each image platform, with `cargo zigbuild`
//! (zig as the C cross compiler) when zig is installed, and lays them out as
//! `target/image-bin/<os>-<arch>/<name>`, each with a `.sha256` beside it. A
//! development `encore` looks for them there (`encore_lib::toolchain::image_bin_dir`);
//! releases publish that tree as is. `cargo xtask dist` for a Linux target adds
//! that platform's SDK runtimes to it, under `runtimes/`, for builds of images
//! for it on another host.

mod checksum;
mod components;
mod dist;
mod docs;
mod docs_rust;
mod npm;
mod protos;
mod python;
mod redis_commands;
mod release;
mod rust_release;
mod typedefs;

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus, Stdio};
use std::{env, fs};

use clap::{Args, Parser, Subcommand};
use serde::Deserialize;

use crate::dist::build_dist;

#[derive(Debug, thiserror::Error)]
enum BuildError {
    #[error("unsupported host platform {os}/{arch}; select a supported --target")]
    UnsupportedHost {
        os: &'static str,
        arch: &'static str,
    },
    #[error("npm packaging: {0}")]
    Npm(String),
    #[error("Python packaging: {0}")]
    Python(String),
    #[error(transparent)]
    Release(#[from] release::ReleaseError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("failed to parse cargo output: {0}")]
    Json(#[from] serde_json::Error),
    #[error("cargo build failed (exit status: {0})")]
    CargoFailed(ExitStatus),
    #[error("could not locate the compiled `encore-sdk-ts` cdylib in cargo's output")]
    NoArtifact,
    #[error("could not locate the compiled `{0}` cdylib in cargo's output")]
    NoCdylib(String),
    #[error("could not locate the compiled `{0}` static library in cargo's output")]
    NoCoreLibrary(&'static str),
    #[error(
        "the C header {0:?} is missing; the `ffi` feature build should regenerate it via cbindgen"
    )]
    MissingHeader(PathBuf),
    #[error("the static library {0:?} is missing; expected cargo to emit it")]
    MissingStaticLib(PathBuf),
    #[error("`{0}` failed (exit status: {1})")]
    CommandFailed(String, ExitStatus),
    #[error("refusing to operate on suspicious repo directory {0:?}")]
    RepoGuard(PathBuf),
    #[error(
        "napi wrappers missing at {0}; run `cargo clean -p encore-sdk-ts` and re-run \
         `cargo xtask build-ts-runtime` to regenerate them"
    )]
    MissingNapiWrappers(PathBuf),
    #[error(
        "cross-building image binaries needs zig and cargo-zigbuild on PATH, as the musl C \
         cross compiler (`brew install zig`, `cargo install cargo-zigbuild`); without them, \
         build in a container (DEVELOPING.md, \"Image binaries\")"
    )]
    ZigbuildMissing,
    #[error(
        "no dev dashboard build at {0:?}; pass --devdash-tarball pointing to one (`.github/scripts/devdash.sh fetch`)"
    )]
    InvalidDevdashTarball(PathBuf),
    #[error("a release component is missing {0:?}")]
    MissingComponentFile(PathBuf),
    #[error("SDK packages at {0:?}: {1}")]
    InvalidSdkPackages(PathBuf, String),
}

#[derive(Parser)]
#[command(name = "xtask", about = "Encore workspace build tasks")]
struct Cli {
    #[command(subcommand)]
    command: Task,
}

#[derive(Subcommand)]
enum Task {
    /// Validate or publish the Rust SDK and its internal crates.
    RustRelease(rust_release::RustReleaseArgs),
    /// Regenerate the Cloud SDKs' API references in docs/<lang>/runtime/; `--check` fails if they are stale.
    Docs(docs::DocsArgs),
    /// Generate committed Rust SDK protobuf types from ./proto.
    GenerateSdkProtos(protos::GenerateSdkProtosArgs),
    /// Generate the Redis command table (crates/encore_redis_commands) from a Redis checkout's command JSON.
    GenerateRedisCommands(redis_commands::GenerateRedisCommandsArgs),
    /// Build, pack, and check installation of the two TypeScript SDK packages without publishing.
    PackNpm(npm::PackNpmArgs),
    /// Pack the pure Python SDK wheel and source distribution without publishing.
    PackPython(python::PackPythonArgs),
    /// Prepare and commit release metadata locally; does not tag or push.
    PrepareRelease(release::PrepareReleaseArgs),
    /// Build the sdk/ts native runtime (`encore-runtime.node`), and its gateway variant, and the @encore.dev/sdk dist.
    BuildTsRuntime(BuildTsRuntimeArgs),
    /// Build the sdk/ts-api native module (`encore-api.node`) and the @encore.dev/framework dist.
    BuildTsApiRuntime(BuildTsApiRuntimeArgs),
    /// Build the Python native runtime locally or package it as a wheel.
    BuildPyRuntime(BuildPyRuntimeArgs),
    /// Build `encore-sdk-core`, and its gateway variant, as static libraries, and copy them + their headers into the sdk/go `sdkcore` package and the platform's runtime module.
    BuildGoRuntime(BuildGoRuntimeArgs),
    /// Build the binaries Encore adds to images for each image platform, into `target/image-bin`.
    BuildImageBins(BuildImageBinsArgs),

    /// Build the distribution: the CLI's archive, and an archive of each
    /// release component (the runtimes) with a fragment of the release's
    /// component manifest, under `<output>/components/`.
    Dist(DistArgs),
    /// Add the SDK packages to a distribution archive `dist` built without
    /// them, as `dist --sdk-packages` would have, and rewrite its checksum.
    BundleSdkPackages(BundleSdkPackagesArgs),
    /// Stage the platform-independent SDK packages for an unpacked distribution.
    StageSdkPackages {
        #[arg(long)]
        sdk_packages: PathBuf,
        #[arg(long)]
        output: PathBuf,
    },
    /// Pack a directory as one release component for a platform (the image
    /// binaries), with a fragment of the release's component manifest.
    PackComponent(components::PackComponentArgs),
    /// Build the protoc plugin components (`protoc-gen/go`, `protoc-gen/es`,
    /// `protoc-gen/py`) from their pinned upstream releases, checked against
    /// `components.toml`, and install them into a component store: what
    /// tests and a development daemon run them from, with nothing published.
    StageComponents(components::StageComponentsArgs),
}

#[derive(Args)]
struct BuildGoRuntimeArgs {
    /// Rust target triple; defaults to the host OS and architecture.
    #[arg(long, value_enum)]
    target: Option<dist::Target>,
    /// Build the library in release mode.
    #[arg(long)]
    release: bool,

    /// Cargo's target directory; defaults to the workspace's `target/`.
    #[arg(long)]
    target_dir: Option<PathBuf>,
}

#[derive(Args)]
struct BuildImageBinsArgs {
    /// Image platforms to build for, as `os/arch`. Defaults to linux on the host's architecture.
    #[arg(long = "platform", value_enum)]
    platforms: Vec<ImagePlatform>,
    /// Build in debug mode, which builds faster and runs slower.
    #[arg(long)]
    debug: bool,
}

/// A platform images are built for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum ImagePlatform {
    #[value(name = "linux/amd64")]
    LinuxAmd64,
    #[value(name = "linux/arm64")]
    LinuxArm64,
}

impl ImagePlatform {
    fn host() -> Self {
        match std::env::consts::ARCH {
            "aarch64" => Self::LinuxArm64,
            _ => Self::LinuxAmd64,
        }
    }

    /// Static, so the binary runs on any base image, glibc or not.
    fn triple(self) -> &'static str {
        match self {
            Self::LinuxAmd64 => "x86_64-unknown-linux-musl",
            Self::LinuxArm64 => "aarch64-unknown-linux-musl",
        }
    }

    fn dir(self) -> &'static str {
        match self {
            Self::LinuxAmd64 => "linux-amd64",
            Self::LinuxArm64 => "linux-arm64",
        }
    }
}

/// The binaries images get, by package and binary name, and the standalone
/// one no image holds: the gateway, which the
/// supervisor links in to serve the container's edge (build ADR 0007).
const IMAGE_BINS: &[(&str, &str)] = &[
    ("encore-supervisor", "encore-supervisor"),
    ("encore-gateway", "encore-gateway"),
    ("encore-infra-proxy", "encore-infra-proxy"),
];
const SAMPLER_BINS: &[&str] = &["encore-tail-sampler"];

#[derive(Args)]
struct BuildPyRuntimeArgs {
    /// Native ABI to build; stage variants separately for interpreter selection.
    #[arg(long, value_enum, default_value = "abi3", conflicts_with = "wheel")]
    python_runtime: dist::PythonRuntime,

    /// Wheel's Rust target triple; defaults to the host OS and architecture.
    #[arg(long, value_enum, requires = "wheel")]
    target: Option<dist::Target>,

    /// Build the extension in release mode.
    #[arg(long)]
    release: bool,

    /// Build a native-only wheel into sdk/py/dist instead of staging locally.
    #[arg(long)]
    wheel: bool,

    /// Version string stamped into the runtime (ENCORE_VERSION), as
    /// build-ts-runtime stamps it.
    #[arg(long, default_value = "v0.0.0-develop")]
    version: String,

    /// Skip the gateway variant, which only gateway programs load.
    #[arg(long)]
    no_gateway: bool,
}

#[derive(Args)]
struct BuildTsRuntimeArgs {
    /// Build the native module in release mode.
    #[arg(long)]
    release: bool,

    /// Version string stamped into the runtime (ENCORE_VERSION) and the cjs loader.
    #[arg(long, default_value = "v0.0.0-develop")]
    version: String,

    /// Skip the gateway variant (`encore-runtime-gateway.node`), which only
    /// gateway programs load.
    #[arg(long)]
    no_gateway: bool,
}

#[derive(Args)]
struct BuildTsApiRuntimeArgs {
    /// Build the native module in release mode.
    #[arg(long)]
    release: bool,

    /// Version string stamped into the module (ENCORE_VERSION).
    #[arg(long, default_value = "v0.0.0-develop")]
    version: String,
}

#[derive(Args)]
struct DistArgs {
    /// Python native runtime variants to bundle.
    #[arg(long, value_enum, value_delimiter = ',', default_values_t = dist::PythonRuntime::ALL)]
    python_runtimes: Vec<dist::PythonRuntime>,

    /// The SDK packages of this build's version to bundle into sdk/: the npm
    /// tarballs (`cargo xtask pack-npm`), the Python wheel (`cargo xtask
    /// pack-python`) and `rust-sdk.tar.gz` (`cargo xtask rust-release
    /// validate`), side by side. A CLI that is no release depends its apps'
    /// services on these. Without it, the distribution bundles none.
    #[arg(long)]
    sdk_packages: Option<PathBuf>,

    /// The dev dashboard build to embed in the CLI, as downloaded by
    /// `.github/scripts/devdash.sh fetch`.
    #[arg(long)]
    devdash_tarball: PathBuf,

    /// Target platform for every component of the distribution.
    #[arg(long, value_enum)]
    target: dist::Target,

    /// The release version the runtimes report (ENCORE_VERSION), as in
    /// v2.0.0-beta.10: the version `cargo xtask pack-npm --version` stamps
    /// into the SDK's loader, which warns when the runtime it loads reports
    /// another. Without it, the runtimes report their crate's version.
    #[arg(long)]
    version: Option<String>,

    /// The archived artifact output directory
    #[arg(long, default_value = "dist")]
    output: PathBuf,
}

#[derive(Args)]
struct BundleSdkPackagesArgs {
    /// The distribution archive (`encore-<target>.tar.gz`), rewritten in place.
    #[arg(long)]
    archive: PathBuf,

    /// The SDK packages to bundle into its sdk/, as `dist --sdk-packages`
    /// takes them.
    #[arg(long)]
    sdk_packages: PathBuf,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command {
        Task::RustRelease(args) => rust_release::run(&repo_root(), &args),
        Task::Docs(args) => docs::generate(&repo_root(), &args),
        Task::GenerateSdkProtos(args) => protos::generate(&repo_root(), &args),
        Task::GenerateRedisCommands(args) => redis_commands::generate(&repo_root(), &args),
        Task::PackNpm(args) => npm::pack(&repo_root(), &args),
        Task::PackPython(args) => python::pack(&repo_root(), &args),
        Task::PrepareRelease(args) => release::prepare_release(&repo_root(), &args),
        Task::BuildTsRuntime(args) => build_ts_runtime(&args),
        Task::BuildTsApiRuntime(args) => build_ts_api_runtime(&args),
        Task::BuildPyRuntime(args) => build_py_runtime(&args),
        Task::BuildGoRuntime(args) => build_go_runtime(&args),
        Task::BuildImageBins(args) => build_image_bins(&args),
        Task::Dist(args) => build_dist(&args),
        Task::BundleSdkPackages(args) => {
            dist::bundle_sdk_packages(&args.archive, &args.sdk_packages)
        }
        Task::StageSdkPackages {
            sdk_packages,
            output,
        } => dist::stage_sdk_packages(&sdk_packages, &output),
        Task::PackComponent(args) => components::pack_component(&args),
        Task::StageComponents(args) => components::stage_components(&repo_root(), &args),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("xtask: error: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Stage the host extension for local runs, or build a distributable runtime wheel.
fn build_py_runtime(args: &BuildPyRuntimeArgs) -> Result<(), BuildError> {
    let repo = repo_root();
    if args.wheel {
        return build_py_wheel(&repo, args);
    }
    let host = dist::Target::host()?;
    let mut variants = vec![(false, args.python_runtime.destination(host))];
    if !args.no_gateway {
        variants.push((true, args.python_runtime.gateway_destination(host)));
    }
    // One cargo invocation each, staged before the next replaces it. The
    // stub is the gateway variant's, which is the plain runtime's and its
    // gateway functions. The plain runtime's alone would drop the gateway
    // functions from it, so without the gateway variant it is left as it is.
    let mut stub_from = None;
    for (gateway, destination) in variants {
        let cdylib = compile_py_module(&repo, args, gateway)?;
        let relative = destination
            .strip_prefix("runtimes/python")
            .map_err(|e| BuildError::Python(e.to_string()))?;
        for dest in [
            repo.join("sdk/py/infra/encore").join(relative),
            repo.join(&destination),
        ] {
            fs::create_dir_all(
                dest.parent()
                    .ok_or_else(|| BuildError::Python("runtime has no parent directory".into()))?,
            )?;
            log(&format!(
                "copying {} -> {}",
                cdylib.display(),
                dest.display()
            ));
            stage(&cdylib, &dest)?;
        }
        if gateway {
            stub_from = Some(destination);
        }
    }
    match stub_from {
        Some(stub_from) => {
            python::generate_native_stub(&repo.join(&stub_from), &repo.join("sdk/py/infra"))?
        }
        None => log("--no-gateway: not regenerating _native.pyi, the gateway variant's stub"),
    }
    log("done");
    Ok(())
}

/// Package only the native extension; the public SDK is built with uv separately.
fn build_py_wheel(repo: &Path, args: &BuildPyRuntimeArgs) -> Result<(), BuildError> {
    let dist = repo.join("sdk/py/dist");
    let mut cmd = Command::new("maturin");
    cmd.current_dir(repo)
        .env("ENCORE_VERSION", &args.version)
        .args(["build", "-m", "sdk/py/Cargo.toml", "-o"])
        .arg(&dist);
    if args.release {
        cmd.arg("--release");
    }
    if let Some(target) = args.target {
        cmd.args(["--target", target.triple()]);
    }
    run(&mut cmd)
}

/// Build the `encore-sdk-py` cdylib for the host target via `cargo rustc` and return
/// the produced library path, located by parsing cargo's JSON artifact messages.
/// With `gateway`, its gateway variant.
fn compile_py_module(
    repo: &Path,
    args: &BuildPyRuntimeArgs,
    gateway: bool,
) -> Result<PathBuf, BuildError> {
    log(&format!(
        "building encore-sdk-py{} ({})",
        if gateway { " with the gateway" } else { "" },
        if args.release { "release" } else { "debug" }
    ));

    let config_dir = tempfile::tempdir()?;
    let config_path = config_dir.path().join("pyo3-config.txt");
    fs::write(&config_path, args.python_runtime.pyo3_config())?;
    let mut cmd = Command::new("cargo");
    cmd.env("PYO3_CONFIG_FILE", &config_path)
        .env("ENCORE_VERSION", &args.version);
    cmd.current_dir(repo)
        .args(["rustc", "-p", "encore-sdk-py", "--lib"])
        .args([
            "--features",
            if gateway {
                "pyo3/experimental-inspect,gateway"
            } else {
                "pyo3/experimental-inspect"
            },
        ])
        .arg("--message-format=json-render-diagnostics")
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());

    if args.release {
        cmd.arg("--release");
    }

    let mut child = cmd.spawn()?;
    let stdout = child.stdout.take().expect("piped stdout");

    let mut cdylib: Option<PathBuf> = None;
    for line in BufReader::new(stdout).lines() {
        let line = line?;
        if line.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<CargoMessage>(&line) else {
            continue;
        };
        if msg.reason != "compiler-artifact" {
            continue;
        }
        let Some(target) = msg.target else { continue };
        let is_target =
            msg.package_id.contains("encore-sdk-py") || target.name == "_encore_runtime";
        if is_target
            && target.kind.iter().any(|k| k == "cdylib")
            && let Some(found) = msg
                .filenames
                .into_iter()
                .flatten()
                .find(|f| has_dylib_extension(f))
        {
            cdylib = Some(PathBuf::from(found));
        }
    }

    let status = child.wait()?;
    if !status.success() {
        return Err(BuildError::CargoFailed(status));
    }

    cdylib.ok_or(BuildError::NoArtifact)
}

/// Build [`IMAGE_BINS`] for each requested image platform and copy them, with
/// their checksums, into `target/image-bin/<os>-<arch>/`.
fn build_image_bins(args: &BuildImageBinsArgs) -> Result<(), BuildError> {
    let repo = repo_root();
    let platforms = if args.platforms.is_empty() {
        vec![ImagePlatform::host()]
    } else {
        args.platforms.clone()
    };
    let profile = if args.debug { "debug" } else { "release" };

    // Their C dependencies (ring, aws-lc-sys, jemalloc) need a C
    // compiler for the musl target. zig is one for every target; without it,
    // only a Linux host's own musl toolchain can.
    let zig = on_path("zig") && on_path("cargo-zigbuild");
    if !zig && env::consts::OS != "linux" {
        return Err(BuildError::ZigbuildMissing);
    }

    for platform in platforms {
        let mut cmd = Command::new("cargo");
        cmd.current_dir(&repo);
        if zig {
            // jemalloc's configure archives with `$AR`/`$RANLIB`, which otherwise
            // resolve to the host's; macOS's yield an archive without its ELF objects.
            cmd.arg("zigbuild")
                .env("AR", "zig ar")
                .env("RANLIB", "zig ranlib");
        } else {
            cmd.arg("build");
        }
        cmd.args(["--target", platform.triple()]);
        if !args.debug {
            cmd.arg("--release");
        }
        // One build for all: cargo unifies their dependencies' features, so
        // rustls gets both providers, and each binary installs `ring` first.
        for (package, _) in IMAGE_BINS {
            cmd.args(["-p", package]);
        }
        cmd.args([
            "-p",
            "encore-tail-sampler",
            "--features",
            "encore-tail-sampler/binary",
        ]);
        run(&mut cmd)?;

        let built = repo.join("target").join(platform.triple()).join(profile);
        let dest = repo.join("target").join("image-bin").join(platform.dir());
        // Releases upload this directory whole, so it holds exactly this build:
        // everything but the runtimes `cargo xtask dist` stages in runtimes/.
        if dest.exists() {
            for entry in fs::read_dir(&dest)? {
                let entry = entry?;
                if entry.file_name() == "runtimes" {
                    continue;
                }
                if entry.file_type()?.is_dir() {
                    fs::remove_dir_all(entry.path())?;
                } else {
                    fs::remove_file(entry.path())?;
                }
            }
        }
        fs::create_dir_all(&dest)?;
        for bin in IMAGE_BINS
            .iter()
            .map(|&(_, bin)| bin)
            .chain(SAMPLER_BINS.iter().copied())
        {
            fs::copy(built.join(bin), dest.join(bin))?;
            checksum::write(&dest.join(bin))?;
            eprintln!("{}", dest.join(bin).display());
        }
    }
    Ok(())
}

/// Whether an executable named `name` is on `PATH`.
fn on_path(name: &str) -> bool {
    let file = format!("{name}{}", env::consts::EXE_SUFFIX);
    env::var_os("PATH")
        .is_some_and(|path| env::split_paths(&path).any(|dir| dir.join(&file).is_file()))
}

/// A variant of the SDK core's native library the Go SDK links.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CoreVariant {
    /// `encore-sdk-core`, which services link.
    Plain,
    /// `encore-sdk-core-gateway`: the plain library with the Gateway Core,
    /// which gateway programs link instead.
    Gateway,
}

impl CoreVariant {
    fn package(self) -> &'static str {
        match self {
            Self::Plain => "encore-sdk-core",
            Self::Gateway => "encore-sdk-core-gateway",
        }
    }

    /// The crate's directory under `crates/`, whose `include/` holds its
    /// generated header.
    fn crate_dir(self) -> &'static str {
        match self {
            Self::Plain => "encore_sdk_core",
            Self::Gateway => "encore_sdk_core_gateway",
        }
    }

    fn header(self) -> &'static str {
        match self {
            Self::Plain => "encore_sdk_core.h",
            Self::Gateway => "encore_sdk_core_gateway.h",
        }
    }
}

/// Builds the SDK core's gateway variant for the selected target as a static
/// library, and copies it into the sdk/go `sdkcore` package's `lib/` and the
/// platform's runtime module, and its C headers into `sdkcore/include/`, so the
/// Go SDK's cgo directives link against artifacts co-located with the module
/// rather than the workspace `target/` directory. Every Go program links the
/// gateway variant: it holds everything the plain library does.
fn build_go_runtime(args: &BuildGoRuntimeArgs) -> Result<(), BuildError> {
    let repo = repo_root();
    let target = match args.target {
        Some(target) => target,
        None => dist::Target::host()?,
    };
    let libraries = target.gateway_libraries();
    let archive = compile_go_core(
        &repo,
        args.release,
        target.go_static_triple(),
        args.target_dir.as_deref(),
        CoreVariant::Gateway,
        libraries.static_lib,
    )?;
    stage_go_runtime(&repo, &archive, CoreVariant::Gateway, &libraries)?;
    // The plain library's header, which the gateway variant's build
    // regenerates too: sdkcore's declarations, besides the gateway's own.
    stage_go_header(&repo, CoreVariant::Plain)?;
    let staged = repo
        .join("sdk/go/appruntime/infrasdk/sdkcore/lib")
        .join(libraries.static_lib);
    prepare_go_archive(&staged, target)?;
    stage_go_runtime_module(&repo, target, &libraries, &staged)?;
    log("done");
    Ok(())
}

/// Stages the gateway variant's static archive `staged` (in `sdkcore/lib`) in
/// the target's runtime module, `sdk/go/runtime/<platform>`, which a Go build
/// links, gateway or not (sdk/go/runtime/README.md). Hard-linked where the
/// filesystem allows, as the archive is tens of megabytes. A platform with no
/// module gets none.
fn stage_go_runtime_module(
    repo: &Path,
    target: dist::Target,
    libraries: &dist::CoreLibraries,
    staged: &Path,
) -> Result<(), BuildError> {
    let module = target.go_runtime_module();
    let module_dir = repo.join("sdk/go/runtime").join(module);
    if !module_dir.join("go.mod").is_file() {
        log(&format!(
            "not staging {}: sdk/go/runtime has no {module} module",
            staged.display()
        ));
        return Ok(());
    }
    let dest = module_dir.join(libraries.static_lib);
    log(&format!(
        "staging {} -> {}",
        staged.display(),
        dest.display()
    ));
    let _ = fs::remove_file(&dest);
    if fs::hard_link(staged, &dest).is_err() {
        stage(staged, &dest)?;
    }
    Ok(())
}

/// Rewrites the static archive at `path` so that the go command links it from
/// anywhere: without LLVM bitcode. What cargo compiles has none, as
/// [`compile_go_core`] builds it, but the archive holds the objects of
/// `compiler_builtins` as the toolchain ships it, precompiled with bitcode
/// embedded, which only a build of the standard library could leave out.
///
/// The go command refuses an archive a `#cgo LDFLAGS` directive names, or that
/// is in a directory one names with -L, when an object in it has an LTO
/// section and it is in the module cache, the working directory or the temp
/// directory (cmd/go/internal/work/security.go). An installed SDK is in none
/// of them, but a published module is in the module cache, and this checkout
/// is the working directory of a build in it.
///
/// On Windows it also drops every object's `.drectve`, which the go command
/// refuses over 1 MiB ("suspicious .drectve section size"). rustc fills it,
/// for windows-gnu, with an `-exclude-symbols:` directive per symbol, which
/// keeps them out of a DLL that exports everything; a debug build's largest
/// object has more than a MiB of them. A Go program is no such DLL, and the
/// archive holds no other directive it needs.
fn prepare_go_archive(path: &Path, target: dist::Target) -> Result<(), BuildError> {
    let sysroot = Command::new("rustc")
        .args(["--print", "sysroot"])
        .output()?;
    let sysroot = PathBuf::from(String::from_utf8_lossy(&sysroot.stdout).trim());
    // llvm-objcopy, as the toolchain ships it: it reads every platform's
    // objects, and links the toolchain's libLLVM from the sysroot's lib.
    let objcopy = sysroot
        .join("lib/rustlib")
        .join(dist::Target::host()?.triple())
        .join("bin")
        .join(format!("rust-objcopy{}", std::env::consts::EXE_SUFFIX));
    let sections: &[&str] = match target {
        dist::Target::MacosArm64 | dist::Target::MacosX86_64 => {
            &["__LLVM,__bitcode", "__LLVM,__cmdline", "__LLVM,__asm"]
        }
        dist::Target::WindowsX86_64 => &[".llvmbc", ".llvmcmd", ".drectve"],
        _ => &[".llvmbc", ".llvmcmd"],
    };
    let out = path.with_extension("a.tmp");
    let mut cmd = Command::new(&objcopy);
    for section in sections {
        cmd.arg(format!("--remove-section={section}"));
    }
    let lib = sysroot.join("lib");
    match std::env::consts::OS {
        "macos" => cmd.env("DYLD_LIBRARY_PATH", &lib),
        "windows" => cmd.env(
            "PATH",
            std::env::join_paths(std::iter::once(sysroot.join("bin")).chain(
                std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
            ))
            .expect("PATH entries join"),
        ),
        _ => cmd.env("LD_LIBRARY_PATH", &lib),
    };
    let before = fs::metadata(path)?.len();
    run(cmd.arg(path).arg(&out))?;
    fs::rename(&out, path)?;
    log(&format!(
        "prepared {} for Go: {} MiB -> {} MiB",
        path.display(),
        before >> 20,
        fs::metadata(path)?.len() >> 20
    ));
    Ok(())
}

/// Copies the static library `archive` the cargo build of `variant` made,
/// and the C header it generated, into the `sdkcore` package's `lib/` and
/// `include/`.
fn stage_go_runtime(
    repo: &Path,
    archive: &Path,
    variant: CoreVariant,
    libraries: &dist::CoreLibraries,
) -> Result<(), BuildError> {
    if !archive.exists() {
        return Err(BuildError::MissingStaticLib(archive.to_path_buf()));
    }
    let lib_dir = sdkcore_dir(repo).join("lib");
    fs::create_dir_all(&lib_dir)?;
    let lib_dest = lib_dir.join(libraries.static_lib);
    log(&format!(
        "copying {} -> {}",
        archive.display(),
        lib_dest.display()
    ));
    stage(archive, &lib_dest)?;
    stage_go_header(repo, variant)
}

/// Copies the cbindgen-generated header of `variant`, which the cgo preamble
/// `#include`s, into the `sdkcore` package's `include/`.
fn stage_go_header(repo: &Path, variant: CoreVariant) -> Result<(), BuildError> {
    let include_dir = sdkcore_dir(repo).join("include");
    fs::create_dir_all(&include_dir)?;
    let header_src = repo
        .join("crates")
        .join(variant.crate_dir())
        .join("include")
        .join(variant.header());
    if !header_src.exists() {
        return Err(BuildError::MissingHeader(header_src));
    }
    let header_dest = include_dir.join(variant.header());
    log(&format!(
        "copying {} -> {}",
        header_src.display(),
        header_dest.display()
    ));
    stage(&header_src, &header_dest)?;
    Ok(())
}

/// The sdk/go `sdkcore` package's directory in the checkout at `repo`.
fn sdkcore_dir(repo: &Path) -> PathBuf {
    repo.join("sdk/go/appruntime/infrasdk/sdkcore")
}

/// Copy `src` to `dest`, replacing whatever is there.
///
/// The unlink is what makes this safe rather than redundant. A plain `fs::copy`
/// writes *through* a symlink at `dest`, so if someone has pointed the staged
/// artifact back at `target/`, the copy has the same file as source and
/// destination and truncates it to zero bytes — leaving a dylib that still looks
/// staged but links nothing. Removing `dest` first replaces the link instead of
/// following it. It also gives `dest` a new inode: macOS caches a loaded
/// library's code signature per inode, and kills any process that later maps
/// one rewritten in place, as a runtime rebuilt under a running daemon is.
fn stage(src: &Path, dest: &Path) -> Result<(), BuildError> {
    match fs::remove_file(dest) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    fs::copy(src, dest)?;
    Ok(())
}

/// Build the variant's static library for the target `target` and return its
/// path (named `library_name`), located by parsing Cargo's JSON artifact
/// messages. Each crate's build script regenerates its C header via cbindgen
/// (the SDK core's through its default `ffi` feature).
///
/// `cargo rustc --crate-type staticlib`, not `cargo build`: the crate's
/// manifest declares only its rlib, and an invocation that builds the rlib too
/// embeds LLVM bitcode in the objects the static library is made of (see
/// encore_sdk_core's Cargo.toml).
fn compile_go_core(
    repo: &Path,
    release: bool,
    target: &str,
    target_dir: Option<&Path>,
    variant: CoreVariant,
    library_name: &str,
) -> Result<PathBuf, BuildError> {
    log(&format!(
        "building {} ({})",
        variant.package(),
        if release { "release" } else { "debug" }
    ));

    let mut cmd = Command::new("cargo");
    cmd.current_dir(repo)
        .args(["rustc", "-p", variant.package(), "--lib"])
        .args(["--crate-type", "staticlib"])
        .arg("--message-format=json-render-diagnostics")
        // Pin the macOS deployment target so the vendored C compiled by the `cc`
        // crate (ring, zstd, …) doesn't inherit clang's default of the installed
        // SDK version. Without this, those C objects are stamped with a `minos`
        // equal to the build host's SDK (e.g. 15.2), while rustc's own objects and
        // the Go cgo link target a lower floor — so `encore build` links emit
        // "was built for newer 'macOS' version" warnings. 11.0 matches rustc's
        // default deployment target for aarch64-apple-darwin. No-op off macOS.
        .env("MACOSX_DEPLOYMENT_TARGET", "11.0")
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());

    if release {
        cmd.arg("--release");
    } else if std::env::var_os("CARGO_PROFILE_DEV_DEBUG").is_none() {
        // Without debug info, unless asked for: every Go build links the
        // whole archive, and the dev profile's debug info makes it over a
        // gigabyte, a rebuild of a Go program in a checkout half a minute
        // (430 MiB without, 3 s).
        cmd.env("CARGO_PROFILE_DEV_DEBUG", "0");
    }

    cmd.args(["--target", target]);
    if let Some(dir) = target_dir {
        cmd.arg("--target-dir").arg(dir);
    }

    // OpenSSL's MinGW configuration needs MSYS Perl and Make, whereas MSVC
    // needs Windows-native Perl. CI supplies the MSYS tools directory; local
    // builds can set it too, or provide their own correctly configured PATH.
    if cfg!(windows)
        && target == dist::Target::WindowsX86_64.go_static_triple()
        && let Some(tools) = std::env::var_os("ENCORE_WINDOWS_GNU_TOOLS")
    {
        let tools = PathBuf::from(tools);
        // GCC's subprocesses must find their own runtime DLLs before those
        // supplied by MSYS, Strawberry Perl, or another MinGW installation.
        let mut paths = Vec::new();
        if let Some(compiler) = std::env::var_os("CC_x86_64_pc_windows_gnu")
            && let Some(dir) = Path::new(&compiler)
                .parent()
                .filter(|dir| !dir.as_os_str().is_empty())
        {
            paths.push(dir.to_path_buf());
        }
        paths.push(tools.clone());
        paths.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        let path = std::env::join_paths(paths)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))?;
        cmd.env("OPENSSL_SRC_PERL", tools.join("perl.exe"))
            .env("PATH", path);
    }

    let mut child = cmd.spawn()?;
    let stdout = child.stdout.take().expect("piped stdout");

    let mut library = None;
    for line in BufReader::new(stdout).lines() {
        let line = line?;
        if line.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<CargoMessage>(&line) else {
            continue;
        };
        if msg.reason != "compiler-artifact" {
            continue;
        }
        // The library's file name tells the variants apart, and the
        // dependencies' rlibs from them: the gateway variant's package id
        // contains the plain one's.
        let filenames = msg.filenames.unwrap_or_default();
        if let Some(found) = find_core_library(filenames, library_name) {
            library = Some(found);
        }
    }

    let status = child.wait()?;
    if !status.success() {
        return Err(BuildError::CargoFailed(status));
    }

    library.ok_or(BuildError::NoCoreLibrary(variant.package()))
}

// Match the requested target's exact filename, independent of the build host.
fn find_core_library(filenames: Vec<String>, library_name: &str) -> Option<PathBuf> {
    filenames
        .into_iter()
        .map(PathBuf::from)
        .find(|path| path.file_name().is_some_and(|name| name == library_name))
}

fn build_ts_runtime(args: &BuildTsRuntimeArgs) -> Result<(), BuildError> {
    let repo = repo_root();
    let workdir = repo.join("target").join("sdk-ts-build");
    fs::create_dir_all(&workdir)?;

    let mut variants = vec![(false, Path::new(TS_RUNTIME))];
    if !args.no_gateway {
        variants.push((true, dist::Target::host()?.ts_gateway_destination()));
    }
    // One cargo invocation each, the library copied out before the next
    // replaces it in target/, and staged after the dist build, which starts
    // from a clean dist. The wrappers are the last one's: the gateway
    // variant's, which are the plain runtime's and its gateway functions.
    let mut built = Vec::new();
    let mut wrappers_from = None;
    for (gateway, destination) in variants {
        let name = destination
            .file_name()
            .expect("a runtime destination names a file");
        let typedef_path = workdir.join(Path::new(name).with_extension("ndjson"));
        // napi-derive *appends* to the type-def file during compilation, so
        // remove any stale copy first. If the crate is up-to-date and doesn't
        // recompile, the file simply won't reappear.
        if typedef_path.exists() {
            fs::remove_file(&typedef_path)?;
        }
        let cdylib = compile_native_module(&repo, &workdir, &typedef_path, args, gateway)?;
        let copy = workdir.join(name);
        stage(&cdylib, &copy)?;
        built.push((copy, destination));
        wrappers_from = Some(typedef_path);
    }

    // Regenerate the napi wrappers only if this run actually recompiled the
    // crate and produced a fresh type-def file.
    match wrappers_from.filter(|path| path.exists()) {
        Some(typedef_path) => generate_napi_wrappers(&repo, &typedef_path, &args.version)?,
        None => log("crate was up-to-date; leaving napi wrappers unchanged"),
    }

    make_dist_folder(&repo, &["sdk", "ts", "infra"], true)?;

    for (cdylib, destination) in built {
        stage_ts_runtime(&repo, &cdylib, destination)?;
    }

    log("done");
    Ok(())
}

/// Where `runtimes/` holds the TypeScript runtime, as an installation's does
/// (`encore_lib::toolchain::ts_runtime_path`).
const TS_RUNTIME: &str = "runtimes/js/encore-runtime.node";

/// Places the compiled library at `destination` under `runtimes/js/` — the
/// runtime, [`TS_RUNTIME`], or its gateway variant — and under the same name
/// in the infra package's `dist/` folder. The generated napi.cjs
/// finds the second by walking up from its own location and checking each
/// level's `dist/`, so the package works relocated (bundled apps, symlinked
/// node_modules) without ENCORE_RUNTIME_LIB being set. A binary built in the
/// checkout points apps at the first, as an installed one points them at
/// its distribution's.
fn stage_ts_runtime(repo: &Path, cdylib: &Path, destination: &Path) -> Result<(), BuildError> {
    let name = destination
        .file_name()
        .expect("a runtime destination names a file");
    for dest in [
        repo.join("sdk/ts/infra/dist").join(name),
        repo.join(destination),
    ] {
        fs::create_dir_all(dest.parent().expect("a file in a directory"))?;
        log(&format!(
            "copying {} -> {}",
            cdylib.display(),
            dest.display()
        ));
        stage(cdylib, &dest)?;
    }
    Ok(())
}

/// Builds `@encore.dev/framework`'s native module and the package's `dist/`, and
/// stages the module where the package loads it.
fn build_ts_api_runtime(args: &BuildTsApiRuntimeArgs) -> Result<(), BuildError> {
    let repo = repo_root();
    log(&format!(
        "building encore-api-ts ({})",
        if args.release { "release" } else { "debug" }
    ));
    let mut cmd = Command::new("cargo");
    cmd.current_dir(&repo)
        .arg("build")
        .args(["-p", "encore-api-ts"])
        .arg("--message-format=json-render-diagnostics")
        .env("ENCORE_VERSION", &args.version)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    if args.release {
        cmd.arg("--release");
    }
    let cdylib = run_for_cdylib(cmd, "encore-api-ts", "encore_api_ts")?;

    make_dist_folder(&repo, &["sdk", "ts-api", "api"], false)?;
    // After the dist build, which starts from a clean dist.
    stage_ts_api_runtime(&repo, &cdylib)?;
    log("done");
    Ok(())
}

/// Places the compiled module as `encore-api.node` in the package's `dist/`
/// folder, where its loader finds it by walking up from its own location, and
/// in `runtimes/js/`, beside the SDK's runtime, for a binary built in the
/// checkout to point apps at (`ENCORE_API_RUNTIME_LIB`).
fn stage_ts_api_runtime(repo: &Path, cdylib: &Path) -> Result<(), BuildError> {
    for dest in [
        repo.join("sdk/ts-api/api/dist/encore-api.node"),
        repo.join("runtimes/js/encore-api.node"),
    ] {
        fs::create_dir_all(dest.parent().expect("a file in a directory"))?;
        log(&format!(
            "copying {} -> {}",
            cdylib.display(),
            dest.display()
        ));
        stage(cdylib, &dest)?;
    }
    Ok(())
}

/// Runs `cmd`, a `cargo build --message-format=json…` of `package`, and
/// returns the cdylib it built of the library `lib_name`.
fn run_for_cdylib(mut cmd: Command, package: &str, lib_name: &str) -> Result<PathBuf, BuildError> {
    let mut child = cmd.spawn()?;
    let stdout = child.stdout.take().expect("piped stdout");
    let mut cdylib: Option<PathBuf> = None;
    for line in BufReader::new(stdout).lines() {
        let line = line?;
        let Ok(msg) = serde_json::from_str::<CargoMessage>(&line) else {
            continue;
        };
        if msg.reason != "compiler-artifact" {
            continue;
        }
        let Some(target) = msg.target else { continue };
        let is_target = msg.package_id.contains(package) || target.name == lib_name;
        if is_target
            && target.kind.iter().any(|k| k == "cdylib")
            && let Some(found) = msg
                .filenames
                .into_iter()
                .flatten()
                .find(|f| has_dylib_extension(f))
        {
            cdylib = Some(PathBuf::from(found));
        }
    }
    let status = child.wait()?;
    if !status.success() {
        return Err(BuildError::CargoFailed(status));
    }
    cdylib.ok_or_else(|| BuildError::NoCdylib(package.to_string()))
}

/// Run `cargo build -p encore-sdk-ts` for the host target and return the path to
/// the produced cdylib, located by parsing cargo's JSON artifact messages.
/// With `gateway`, its gateway variant.
fn compile_native_module(
    repo: &Path,
    workdir: &Path,
    typedef_path: &Path,
    args: &BuildTsRuntimeArgs,
    gateway: bool,
) -> Result<PathBuf, BuildError> {
    log(&format!(
        "building encore-sdk-ts{} ({})",
        if gateway { " with the gateway" } else { "" },
        if args.release { "release" } else { "debug" }
    ));

    let mut cmd = Command::new("cargo");
    cmd.current_dir(repo)
        .arg("build")
        .args(["-p", "encore-sdk-ts"])
        .arg("--message-format=json-render-diagnostics")
        .env("TYPE_DEF_TMP_PATH", typedef_path)
        .env("ENCORE_WORKDIR", workdir)
        .env("ENCORE_VERSION", &args.version)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());

    let mut features = Vec::new();
    if gateway {
        features.push("gateway");
    }
    if args.release {
        cmd.arg("--release");
    } else {
        // Enable runtime tracing in debug builds, mirroring the Go builder.
        features.push("encore-sdk-core/rttrace");
    }
    if !features.is_empty() {
        cmd.args(["--features", &features.join(",")]);
    }

    let mut child = cmd.spawn()?;
    let stdout = child.stdout.take().expect("piped stdout");

    let mut cdylib: Option<PathBuf> = None;
    for line in BufReader::new(stdout).lines() {
        let line = line?;
        if line.is_empty() {
            continue;
        }
        // Cargo also emits non-artifact messages (build-finished, etc.); ignore
        // anything that doesn't deserialize into the subset we care about.
        let Ok(msg) = serde_json::from_str::<CargoMessage>(&line) else {
            continue;
        };
        if msg.reason != "compiler-artifact" {
            continue;
        }
        let Some(target) = msg.target else { continue };
        let is_target = msg.package_id.contains("encore-sdk-ts") || target.name == "encore_sdk_ts";
        if is_target
            && target.kind.iter().any(|k| k == "cdylib")
            && let Some(found) = msg
                .filenames
                .into_iter()
                .flatten()
                .find(|f| has_dylib_extension(f))
        {
            cdylib = Some(PathBuf::from(found));
        }
    }

    let status = child.wait()?;
    if !status.success() {
        return Err(BuildError::CargoFailed(status));
    }

    cdylib.ok_or(BuildError::NoArtifact)
}

fn generate_napi_wrappers(
    repo: &Path,
    typedef_path: &Path,
    version: &str,
) -> Result<(), BuildError> {
    log("generating napi type definitions");
    let napi_dir = repo
        .join("sdk")
        .join("ts")
        .join("infra")
        .join("internal")
        .join("runtime")
        .join("napi");
    fs::create_dir_all(&napi_dir)?;

    let ndjson = fs::read_to_string(typedef_path)?;
    let (dts, cjs) = typedefs::render(version, &ndjson)?;
    fs::write(napi_dir.join("napi.d.cts"), dts)?;
    fs::write(napi_dir.join("napi.cjs"), cjs)?;
    Ok(())
}

/// Mirror of `JSRuntimeBuilder.makeDistFolder`: build a TS package's `dist/`
/// folder and fix up ESM imports. `with_napi` copies the generated napi
/// wrappers into dist (the infra package, which hosts the native runtime).
fn make_dist_folder(repo: &Path, rel_pkg: &[&str], with_napi: bool) -> Result<(), BuildError> {
    // Guard against a misconfigured repo dir before removing anything.
    let base = repo
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let parent_base = repo
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    // A git worktree of the repo is a legitimate place to build from, and its
    // directory is named after the branch rather than the repo. Recognize both
    // worktree roots in use: `encore.worktrees/<name>` and Claude Code's
    // `<repo>/.claude/worktrees/<name>`.
    let grandparent_base = repo
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    // A jj workspace of the repo is one too: a sibling of the checkout, named
    // `encore-<name>` (or `v2-encore-<name>`, from before v2 moved into
    // encoredev/encore), holding its `.jj`.
    let in_jj_workspace = (base.starts_with("encore-") || base.starts_with("v2-encore-"))
        && repo.join(".jj").is_dir();
    let in_worktree = parent_base == "encore.worktrees"
        || (parent_base == "worktrees" && grandparent_base == ".claude")
        || in_jj_workspace;
    if !(base == "v2-encore" || base == "encore" || base == "encr.dev" || in_worktree) {
        return Err(BuildError::RepoGuard(repo.to_path_buf()));
    }

    let mut pkg = repo.to_path_buf();
    for part in rel_pkg {
        pkg = pkg.join(part);
    }
    let dist = pkg.join("dist");
    let napi_rel = Path::new("internal").join("runtime").join("napi");

    // The napi wrappers are generated (untracked) files; without them the dist
    // would be missing `internal/runtime/napi/napi.cjs` and every consumer of
    // the package would fail to resolve it. Fail up front with a pointer to the
    // task that generates them.
    if with_napi {
        let napi_src = pkg.join(&napi_rel);
        if !napi_src.join("napi.cjs").exists() {
            return Err(BuildError::MissingNapiWrappers(napi_src));
        }
    }

    log("creating dist folder");
    if dist.exists() {
        fs::remove_dir_all(&dist)?;
    }
    // `tsc -b` is incremental and its build-info file lives outside dist;
    // remove it along with dist or tsc would consider itself up-to-date and
    // emit nothing into the fresh directory.
    let buildinfo = pkg.join("tsconfig.tsbuildinfo");
    if buildinfo.exists() {
        fs::remove_file(&buildinfo)?;
    }

    run(npm::command().arg("install").current_dir(&pkg))?;
    run(npm::command().args(["run", "build"]).current_dir(&pkg))?;

    // Copy the generated napi directory into dist.
    if with_napi {
        copy_dir_all(&pkg.join(&napi_rel), &dist.join(&napi_rel))?;
    }

    run(Command::new("node")
        .args([
            "node_modules/tsc-esm-fix/target/es6/cli.mjs",
            "--target=dist",
        ])
        .current_dir(&pkg))?;

    Ok(())
}

#[derive(Deserialize)]
struct CargoMessage {
    reason: String,
    #[serde(default)]
    package_id: String,
    #[serde(default)]
    target: Option<CargoTarget>,
    #[serde(default)]
    filenames: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct CargoTarget {
    #[serde(default)]
    name: String,
    #[serde(default)]
    kind: Vec<String>,
}

fn has_dylib_extension(file: &str) -> bool {
    Path::new(file)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e == env::consts::DLL_EXTENSION)
}

fn repo_root() -> PathBuf {
    // CARGO_MANIFEST_DIR is `<repo>/xtask`.
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask crate has a parent directory")
        .to_path_buf()
}

/// Run a command, inheriting stdio, and error if it exits non-zero.
fn run(cmd: &mut Command) -> Result<(), BuildError> {
    let program = cmd.get_program().to_string_lossy().into_owned();
    let status = cmd.status()?;
    if !status.success() {
        return Err(BuildError::CommandFailed(program, status));
    }
    Ok(())
}

fn copy_dir_all(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let dst_child = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_all(&entry.path(), &dst_child)?;
        } else {
            fs::copy(entry.path(), &dst_child)?;
        }
    }
    Ok(())
}

fn log(msg: &str) {
    eprintln!("xtask: {msg}");
}

#[cfg(test)]
mod core_staging_tests {
    use super::*;

    #[test]
    fn selects_the_core_library_among_cargos_artifacts() {
        let filenames = [
            "libencore_sdk_core.rlib",
            "libencore_sdk_core.a",
            "encore_sdk_core.lib",
            "libencore_sdk_core_gateway.a",
        ]
        .map(|name| format!("artifacts/{name}"))
        .to_vec();
        for target in [dist::Target::MacosArm64, dist::Target::WindowsX86_64] {
            assert_eq!(
                find_core_library(filenames.clone(), target.gateway_libraries().static_lib),
                Some(PathBuf::from("artifacts/libencore_sdk_core_gateway.a")),
            );
        }
        assert!(
            find_core_library(
                vec!["artifacts/encore_sdk_core.lib".into()],
                dist::Target::WindowsX86_64.gateway_libraries().static_lib,
            )
            .is_none()
        );
    }

    #[test]
    fn stages_the_gateway_archive_in_the_runtime_module() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path();
        let module = repo.join("sdk/go/runtime/windows-amd64");
        fs::create_dir_all(&module).unwrap();
        fs::write(
            module.join("go.mod"),
            "module sdk.encore.dev/runtime/windows-amd64/v2\n",
        )
        .unwrap();
        let target = dist::Target::WindowsX86_64;
        let libraries = target.gateway_libraries();
        let staged = repo.join(libraries.static_lib);
        fs::write(&staged, "archive").unwrap();
        stage_go_runtime_module(repo, target, &libraries, &staged).unwrap();
        assert_eq!(
            fs::read_to_string(module.join("libencore_sdk_core_gateway.a")).unwrap(),
            "archive"
        );
    }

    #[test]
    fn stages_no_go_archive_without_a_runtime_module() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path();
        let target = dist::Target::WindowsX86_64;
        let libraries = target.gateway_libraries();
        let staged = repo.join(libraries.static_lib);
        fs::write(&staged, "archive").unwrap();
        stage_go_runtime_module(repo, target, &libraries, &staged).unwrap();
        // Nothing made up for a module this repository doesn't have.
        assert!(!repo.join("sdk/go/runtime/windows-amd64").exists());
    }

    #[test]
    fn stages_the_ts_runtime_where_a_checkout_binary_looks() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path();
        fs::create_dir_all(repo.join("sdk/ts/infra/dist")).unwrap();
        let cdylib = repo.join("libencore_sdk_ts.dylib");
        fs::write(&cdylib, "runtime").unwrap();
        stage_ts_runtime(repo, &cdylib, Path::new(TS_RUNTIME)).unwrap();
        // The infra package's loader and `encore_lib::toolchain::ts_runtime_path`.
        for dest in [
            "sdk/ts/infra/dist/encore-runtime.node",
            "runtimes/js/encore-runtime.node",
        ] {
            assert_eq!(
                fs::read_to_string(repo.join(dest)).unwrap(),
                "runtime",
                "{dest}"
            );
        }
    }

    #[test]
    fn stages_the_ts_gateway_variant_beside_the_runtime() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path();
        fs::create_dir_all(repo.join("sdk/ts/infra/dist")).unwrap();
        let cdylib = repo.join("libencore_sdk_ts.dylib");
        fs::write(&cdylib, "gateway").unwrap();
        let destination = dist::Target::LinuxX86_64.ts_gateway_destination();
        stage_ts_runtime(repo, &cdylib, destination).unwrap();
        // The loader's for a gateway program, and
        // `encore_lib::toolchain::ts_gateway_runtime_path`.
        for dest in [
            "sdk/ts/infra/dist/encore-runtime-gateway.node",
            "runtimes/js/encore-runtime-gateway.node",
        ] {
            assert_eq!(
                fs::read_to_string(repo.join(dest)).unwrap(),
                "gateway",
                "{dest}"
            );
        }
        assert!(!repo.join("runtimes/js/encore-runtime.node").exists());
    }

    #[test]
    fn stages_the_ts_api_runtime_where_the_package_looks() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path();
        fs::create_dir_all(repo.join("sdk/ts-api/api/dist")).unwrap();
        let cdylib = repo.join("libencore_api_ts.dylib");
        fs::write(&cdylib, "module").unwrap();
        stage_ts_api_runtime(repo, &cdylib).unwrap();
        for dest in [
            "sdk/ts-api/api/dist/encore-api.node",
            "runtimes/js/encore-api.node",
        ] {
            assert_eq!(
                fs::read_to_string(repo.join(dest)).unwrap(),
                "module",
                "{dest}"
            );
        }
    }

    #[test]
    fn stages_the_archive_and_both_headers() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path();
        let artifacts = repo.join("artifacts");
        fs::create_dir_all(&artifacts).unwrap();
        let target = dist::Target::LinuxX86_64;
        let libraries = target.gateway_libraries();
        let archive = artifacts.join(libraries.static_lib);
        fs::write(&archive, libraries.static_lib).unwrap();
        for variant in [CoreVariant::Plain, CoreVariant::Gateway] {
            let header_dir = repo
                .join("crates")
                .join(variant.crate_dir())
                .join("include");
            fs::create_dir_all(&header_dir).unwrap();
            fs::write(header_dir.join(variant.header()), variant.header()).unwrap();
        }
        stage_go_runtime(repo, &archive, CoreVariant::Gateway, &libraries).unwrap();
        stage_go_header(repo, CoreVariant::Plain).unwrap();
        let staged = repo.join("sdk/go/appruntime/infrasdk/sdkcore");
        assert_eq!(
            fs::read_to_string(staged.join("lib").join(libraries.static_lib)).unwrap(),
            libraries.static_lib
        );
        for header in ["encore_sdk_core.h", "encore_sdk_core_gateway.h"] {
            assert_eq!(
                fs::read_to_string(staged.join("include").join(header)).unwrap(),
                header
            );
        }
        // An archive cargo didn't make is an error.
        let missing = artifacts.join("missing.a");
        assert!(stage_go_runtime(repo, &missing, CoreVariant::Gateway, &libraries).is_err());
    }
}
