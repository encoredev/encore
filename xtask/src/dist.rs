use std::{
    fs::create_dir_all,
    path::{Path, PathBuf},
    process::Command,
};

use tempfile::tempdir;

use crate::{BuildError, DistArgs, copy_dir_all, repo_root, run, stage};

/// Python ABI variants, independent of the distribution's OS and architecture.
#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub(crate) enum PythonRuntime {
    Abi3,
    Cp314t,
    Cp315t,
}

impl PythonRuntime {
    pub(crate) const ALL: [Self; 3] = [Self::Abi3, Self::Cp314t, Self::Cp315t];

    /// The free-threaded ABIs, each in a directory of its own.
    const FREE_THREADED: [Self; 2] = [Self::Cp314t, Self::Cp315t];

    fn name(self) -> &'static str {
        match self {
            Self::Abi3 => "abi3",
            Self::Cp314t => "cp314t",
            Self::Cp315t => "cp315t",
        }
    }

    pub(crate) fn pyo3_config(self) -> String {
        let (version, abi, flags) = match self {
            Self::Abi3 => ("3.9", "abi3", ""),
            Self::Cp314t => ("3.14", "free_threaded", "Py_GIL_DISABLED"),
            Self::Cp315t => ("3.15", "free_threaded", "Py_GIL_DISABLED"),
        };
        // All distribution targets are 64-bit. Let PyO3 derive the Python
        // library name from the Rust target, rather than the host interpreter.
        format!(
            "implementation=CPython\nversion={version}\ntarget_abi=CPython-{abi}-{version}\n\
             shared=true\npointer_width=64\nbuild_flags={flags}\n"
        )
    }

    pub(crate) fn destination(self, target: Target) -> std::path::PathBuf {
        let root = Path::new("runtimes/python");
        match self {
            // Standard CPython shares one stable-ABI extension across versions.
            Self::Abi3 => root.join(target.python_runtime()),
            Self::Cp314t | Self::Cp315t => root.join(self.name()).join(match target {
                Target::WindowsX86_64 => "_encore_runtime.pyd",
                _ => "_encore_runtime.so",
            }),
        }
    }

    /// Where the runtime's gateway variant goes, which a gateway program loads
    /// (`encore/internal/_loader.py`): beside the plain runtime, named as the
    /// loader looks for it on the target.
    pub(crate) fn gateway_destination(self, target: Target) -> std::path::PathBuf {
        let root = Path::new("runtimes/python");
        let windows = matches!(target, Target::WindowsX86_64);
        match self {
            Self::Abi3 if windows => root.join("_encore_runtime_gateway.pyd"),
            Self::Abi3 => root.join("_encore_runtime_gateway.abi3.so"),
            Self::Cp314t | Self::Cp315t => root.join(self.name()).join(if windows {
                "_encore_runtime_gateway.pyd"
            } else {
                "_encore_runtime_gateway.so"
            }),
        }
    }
}

impl std::fmt::Display for PythonRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

pub(crate) struct CoreLibraries {
    /// The static library a Go program links the SDK core from. Windows's is
    /// built for `x86_64-pc-windows-gnu`, the toolchain cgo links with (see
    /// [`Target::go_static_triple`]).
    pub(crate) static_lib: &'static str,
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub(crate) enum Target {
    #[value(name = "aarch64-apple-darwin")]
    MacosArm64,
    #[value(name = "x86_64-apple-darwin")]
    MacosX86_64,
    #[value(name = "aarch64-unknown-linux-gnu")]
    LinuxArm64,
    #[value(name = "x86_64-unknown-linux-gnu")]
    LinuxX86_64,
    #[value(name = "x86_64-pc-windows-msvc")]
    WindowsX86_64,
}

impl Target {
    pub(crate) fn host() -> Result<Self, BuildError> {
        match (std::env::consts::OS, std::env::consts::ARCH) {
            ("macos", "aarch64") => Ok(Self::MacosArm64),
            ("macos", "x86_64") => Ok(Self::MacosX86_64),
            ("linux", "aarch64") => Ok(Self::LinuxArm64),
            ("linux", "x86_64") => Ok(Self::LinuxX86_64),
            ("windows", "x86_64") => Ok(Self::WindowsX86_64),
            (os, arch) => Err(BuildError::UnsupportedHost { os, arch }),
        }
    }

    fn executable_name(self, name: &str) -> String {
        match self {
            Self::WindowsX86_64 => format!("{name}.exe"),
            _ => name.to_owned(),
        }
    }

    pub(crate) fn triple(self) -> &'static str {
        match self {
            Self::MacosArm64 => "aarch64-apple-darwin",
            Self::MacosX86_64 => "x86_64-apple-darwin",
            Self::LinuxArm64 => "aarch64-unknown-linux-gnu",
            Self::LinuxX86_64 => "x86_64-unknown-linux-gnu",
            Self::WindowsX86_64 => "x86_64-pc-windows-msvc",
        }
    }

    /// The platform's runtime module, which holds the SDK core, under
    /// `sdk/go/runtime/`, as `sdk.encore.dev/runtime/<platform>/v2` names it:
    /// Go's `<goos>-<goarch>`.
    pub(crate) fn go_runtime_module(self) -> &'static str {
        match self {
            Self::MacosArm64 => "darwin-arm64",
            Self::MacosX86_64 => "darwin-amd64",
            Self::LinuxArm64 => "linux-arm64",
            Self::LinuxX86_64 => "linux-amd64",
            Self::WindowsX86_64 => "windows-amd64",
        }
    }

    pub(crate) fn go_static_triple(self) -> &'static str {
        match self {
            Self::WindowsX86_64 => "x86_64-pc-windows-gnu",
            _ => self.triple(),
        }
    }

    fn go_os(self) -> &'static str {
        match self {
            Self::MacosArm64 | Self::MacosX86_64 => "darwin",
            Self::LinuxArm64 | Self::LinuxX86_64 => "linux",
            Self::WindowsX86_64 => "windows",
        }
    }

    fn go_arch(self) -> &'static str {
        match self {
            Self::MacosArm64 | Self::LinuxArm64 => "arm64",
            Self::MacosX86_64 | Self::LinuxX86_64 | Self::WindowsX86_64 => "amd64",
        }
    }

    /// The image platform directory (`target/image-bin/<os>-<arch>`) of a
    /// Linux target; `None` for the others, which no image runs on.
    /// The platform as components name it (`darwin-arm64`).
    pub(crate) fn platform(self) -> String {
        format!("{}-{}", self.go_os(), self.go_arch())
    }

    fn image_platform(self) -> Option<&'static str> {
        match self {
            Self::LinuxArm64 => Some("linux-arm64"),
            Self::LinuxX86_64 => Some("linux-amd64"),
            Self::MacosArm64 | Self::MacosX86_64 | Self::WindowsX86_64 => None,
        }
    }

    fn ts_library(self) -> &'static str {
        match self {
            Self::MacosArm64 | Self::MacosX86_64 => "libencore_sdk_ts.dylib",
            Self::LinuxArm64 | Self::LinuxX86_64 => "libencore_sdk_ts.so",
            Self::WindowsX86_64 => "encore_sdk_ts.dll",
        }
    }

    /// Where the TypeScript runtime's gateway variant goes, which a gateway
    /// program loads (the generated `napi.cjs`): beside the plain runtime.
    pub(crate) fn ts_gateway_destination(self) -> &'static Path {
        Path::new("runtimes/js/encore-runtime-gateway.node")
    }

    /// The TypeScript API framework's native module (`sdk/ts-api`), which
    /// `@encore.dev/framework` loads as `encore-api.node`.
    fn ts_api_library(self) -> &'static str {
        match self {
            Self::MacosArm64 | Self::MacosX86_64 => "libencore_api_ts.dylib",
            Self::LinuxArm64 | Self::LinuxX86_64 => "libencore_api_ts.so",
            Self::WindowsX86_64 => "encore_api_ts.dll",
        }
    }

    fn python_library(self) -> &'static str {
        match self {
            Self::MacosArm64 | Self::MacosX86_64 => "lib_encore_runtime.dylib",
            Self::LinuxArm64 | Self::LinuxX86_64 => "lib_encore_runtime.so",
            Self::WindowsX86_64 => "_encore_runtime.dll",
        }
    }

    fn python_runtime(self) -> &'static str {
        match self {
            Self::MacosArm64 | Self::MacosX86_64 | Self::LinuxArm64 | Self::LinuxX86_64 => {
                "_encore_runtime.abi3.so"
            }
            Self::WindowsX86_64 => "_encore_runtime.pyd",
        }
    }

    /// The SDK core's gateway variant's libraries, which every Go program
    /// links.
    pub(crate) fn gateway_libraries(self) -> CoreLibraries {
        CoreLibraries {
            static_lib: "libencore_sdk_core_gateway.a",
        }
    }
}

pub(crate) fn build_dist(args: &DistArgs) -> Result<(), BuildError> {
    let devdash = devdash_tarball(&args.devdash_tarball)?;

    // Setup root
    let repo = repo_root();
    let staging = tempdir()?;
    create_dir_all(staging.path().join("bin"))?;
    // The runtimes, laid out as an installation used to hold them
    // (`runtimes/js`, `runtimes/python`): each becomes a component.
    let runtimes = tempdir()?;

    // The main build, the CLI and the runtimes, is the distribution's longest:
    // its last minutes compile the CLI alone, on few cores. The variants, each
    // in a Cargo invocation of its own for features the main build must not
    // take, run beside it in target directories of their own, as one shared
    // with it would wait for its lock. The main build holds the first Python
    // ABI's runtime; each other ABI's builds in its own, with its gateway
    // variant: in one shared, each ABI's build would rebuild PyO3, and all
    // that depends on it, for the other.
    let target_dir = repo.join("target");
    let variants = target_dir.join("variants");
    let main_python = args.python_runtimes.first().copied();
    let logs = tempdir()?;
    let pythons = SideBuild::new("Python runtimes", logs.path());
    let ts_gateway_and_go = SideBuild::new("TypeScript gateway and Go runtimes", logs.path());
    let (main, side) = std::thread::scope(|scope| {
        let python = scope.spawn(|| {
            for (i, &python) in args.python_runtimes.iter().enumerate() {
                let dir = variants.join(format!("python-{python}"));
                let build = |gateway, destination: &Path| {
                    build_python(&repo, args, python, gateway, &dir, &pythons)?;
                    // Before the next build replaces Cargo's native library output.
                    stage_native_runtime(
                        &dir,
                        runtimes.path(),
                        args.target,
                        args.target.python_library(),
                        destination,
                    )
                };
                // The main build builds the first ABI's plain runtime.
                if i > 0 {
                    build(false, &python.destination(args.target))?;
                }
                build(true, &python.gateway_destination(args.target))?;
            }
            Ok(())
        });
        let ts_and_go = scope.spawn(|| {
            let dir = variants.join("ts-gateway");
            build_ts_gateway(&repo, args, &dir, &ts_gateway_and_go)?;
            stage_native_runtime(
                &dir,
                runtimes.path(),
                args.target,
                args.target.ts_library(),
                args.target.ts_gateway_destination(),
            )?;
            build_cueeval(&repo, staging.path(), args.target, &ts_gateway_and_go)?;
            // The Go runtime is built on its own, as `cargo xtask
            // build-go-runtime --release` builds it, so that the
            // components above don't turn on features inside it. Their
            // miniredis Lua support, for one, would leave the static archive
            // needing a Lua library that the Go SDK doesn't link. It stages
            // its libraries in sdk/go, which the main build doesn't read.
            let mut go = ts_gateway_and_go.command(std::env::current_exe()?);
            stamp_version(&mut go, args);
            ts_gateway_and_go.run(
                go.arg("build-go-runtime")
                    .args(["--target", args.target.triple()])
                    .args(["--release", "--target-dir"])
                    .arg(variants.join("go-runtime")),
            )
        });

        let main = (|| {
            build_rust_components(&repo, args, main_python, &devdash)?;
            if let Some(python) = main_python {
                stage_native_runtime(
                    &target_dir,
                    runtimes.path(),
                    args.target,
                    args.target.python_library(),
                    &python.destination(args.target),
                )?;
            }
            stage_native_runtime(
                &target_dir,
                runtimes.path(),
                args.target,
                args.target.ts_library(),
                Path::new("runtimes/js/encore-runtime.node"),
            )?;
            stage_native_runtime(
                &target_dir,
                runtimes.path(),
                args.target,
                args.target.ts_api_library(),
                Path::new("runtimes/js/encore-api.node"),
            )
        })();
        let side = [
            (&pythons, python.join()),
            (&ts_gateway_and_go, ts_and_go.join()),
        ]
        .map(|(build, result)| {
            let result = result.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
            build.report(result.is_ok());
            result
        });
        (main, side)
    });
    main?;
    for result in side {
        result?;
    }

    // Stage all artifacts
    let release = repo
        .join("target")
        .join(args.target.triple())
        .join("release");
    stage_distribution(&repo, &release, staging.path(), args.target)?;
    if let Some(packages) = &args.sdk_packages {
        stage_sdk_packages(packages, &staging.path().join("sdk"))?;
    }

    // The release components: archives beside the CLI's, which a release
    // publishes for the CLI to download, and a build with nothing published
    // (a development one) bundles in its own components/.
    let platform = args.target.platform();
    let bundle = bundles_components()?;
    let mut packer = crate::components::Packer::new(&args.output, &platform);
    for (name, dir) in release_components(runtimes.path(), staging.path(), args.target)? {
        if name == "runtime/go" {
            write_go_module_inputs(dir.path(), args.target, &args.output)?;
            // A release's Go services get the SDK from their `go.mod`, the
            // core's static archive in its platform's published runtime
            // module, so its component needs none: it keeps the SDK's
            // sources, as it has nothing to download them for. A
            // development build's runtime modules aren't published: its Go
            // services replace them with the component's, which holds the
            // archive for its platform.
            if !bundle {
                strip_go_static_archives(dir.path(), args.target)?;
            }
        }
        let artifact = packer.pack(name, dir.path())?;
        if bundle {
            crate::components::bundle(
                &staging.path().join("components"),
                name,
                DEV_VERSION,
                &platform,
                dir.path(),
                &artifact,
            )?;
        }
    }
    packer.finish(&platform)?;
    // The Go SDK the CLI holds is its sources, for parsing: the native core
    // it links is in the runtime/go component.
    std::fs::remove_dir_all(staging.path().join(GO_CORE_LIB))?;

    // Archive artifects
    let archive_path = args
        .output
        .join(format!("encore-{}.tar.gz", args.target.triple()));
    create_dir_all(&args.output)?;
    archive(staging.path(), &archive_path)?;
    crate::checksum::write(&archive_path)?;

    if let Some(platform) = args.target.image_platform() {
        stage_image_runtimes(&repo, runtimes.path(), platform)?;
    }

    Ok(())
}

/// Where the Go SDK's native core is, in the SDK: `cargo xtask
/// build-go-runtime` stages it there.
const GO_CORE_LIB: &str = "sdk/go/appruntime/infrasdk/sdkcore/lib";

/// The version a build's release components have when it is no release
/// (`encore_lib::components::DEV_VERSION`).
const DEV_VERSION: &str = "dev";

/// Whether the distribution bundles its release components: a development
/// build's, whose version names no release to download them from.
fn bundles_components() -> Result<bool, BuildError> {
    let channel = std::fs::read_to_string(repo_root().join("crates/encore_cli/RELEASE_CHANNEL"))?;
    Ok(channel.trim() == "dev")
}

/// The release components a distribution build makes, each in a directory
/// laid out as the CLI installs it: from `runtimes`, where the runtimes were
/// staged, and `staging`, the distribution with the Go SDK.
fn release_components(
    runtimes: &Path,
    staging: &Path,
    target: Target,
) -> Result<Vec<(&'static str, tempfile::TempDir)>, BuildError> {
    let js = runtimes.join("runtimes/js");
    let python = runtimes.join("runtimes/python");
    let gateway = |name: &std::ffi::OsStr| name.to_string_lossy().contains("_gateway");
    let mut components = Vec::new();

    let ts = tempdir()?;
    for file in ["encore-runtime.node", "encore-api.node"] {
        stage(&js.join(file), &ts.path().join(file))?;
    }
    components.push(("runtime/ts", ts));

    let ts_gateway = tempdir()?;
    stage(
        &js.join("encore-runtime-gateway.node"),
        &ts_gateway.path().join("encore-runtime-gateway.node"),
    )?;
    components.push(("runtime/ts-gateway", ts_gateway));

    // Each ABI's runtime, and its gateway variant apart: `_encore_runtime*`
    // at the root (abi3) and in each free-threaded ABI's directory
    // (`cp314t/`, `cp315t/`).
    let (plain, gateways) = (tempdir()?, tempdir()?);
    let subs = PythonRuntime::FREE_THREADED.map(|abi| Some(abi.name()));
    for sub in std::iter::once(None).chain(subs) {
        let dir = match sub {
            Some(sub) => python.join(sub),
            None => python.clone(),
        };
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let into = if gateway(&entry.file_name()) {
                gateways.path()
            } else {
                plain.path()
            };
            let into = match sub {
                Some(sub) => into.join(sub),
                None => into.to_path_buf(),
            };
            create_dir_all(&into)?;
            stage(&entry.path(), &into.join(entry.file_name()))?;
        }
    }
    components.push(("runtime/python", plain));
    components.push(("runtime/python-gateway", gateways));

    // The whole Go SDK module, with the native core in its platform's
    // runtime module, where its cgo directives link it from: the gateway
    // variant, which every Go program links.
    let go = tempdir()?;
    copy_dir_all(&staging.join("sdk/go"), go.path())?;
    let lib = go.path().join(GO_COMPONENT_LIB);
    let archive = lib.join(target.gateway_libraries().static_lib);
    if !archive.is_file() {
        return Err(BuildError::MissingComponentFile(archive));
    }
    let module = go_component_archive(go.path(), target);
    create_dir_all(module.parent().expect("a module directory"))?;
    std::fs::rename(&archive, &module)?;
    std::fs::remove_dir_all(&lib)?;
    components.push(("runtime/go", go));
    Ok(components)
}

/// Writes what a release lays its Go modules out from (`tools/gomodproxy
/// -components`), out of `go`, the `runtime/go` component's directory: the
/// static archive the platform's runtime module holds — the core's gateway
/// variant — and the C headers the SDK module holds, in
/// `output/go-module/runtime/go/<platform>.tar.gz`, the archive at
/// `sdkcore/lib` and the headers at their paths in the SDK module, as
/// `tools/gomodproxy` reads them. A release's component itself carries no
/// archive.
fn write_go_module_inputs(go: &Path, target: Target, output: &Path) -> Result<(), BuildError> {
    let inputs = tempdir()?;
    let include = "appruntime/infrasdk/sdkcore/include";
    let archive_name = target.gateway_libraries().static_lib;
    create_dir_all(inputs.path().join(GO_COMPONENT_LIB))?;
    stage(
        &go_component_archive(go, target),
        &inputs.path().join(GO_COMPONENT_LIB).join(archive_name),
    )?;
    copy_dir_all(&go.join(include), &inputs.path().join(include))?;
    let dir = output.join("go-module/runtime/go");
    create_dir_all(&dir)?;
    archive(
        inputs.path(),
        &dir.join(format!("{}.tar.gz", target.platform())),
    )
}

/// Removes the SDK core's static archive from `go`, the `runtime/go`
/// component's directory, leaving the SDK's sources.
fn strip_go_static_archives(go: &Path, target: Target) -> Result<(), BuildError> {
    std::fs::remove_file(go_component_archive(go, target))?;
    Ok(())
}

/// Where `build-go-runtime` stages the SDK core's archive in the Go SDK
/// module, besides its platform's runtime module.
const GO_COMPONENT_LIB: &str = "appruntime/infrasdk/sdkcore/lib";

/// The SDK core's archive in `go`, the `runtime/go` component's directory: in
/// the target's runtime module, which a build replaces the published one with.
fn go_component_archive(go: &Path, target: Target) -> PathBuf {
    go.join("runtime")
        .join(target.go_runtime_module())
        .join(target.gateway_libraries().static_lib)
}

/// The SDK runtimes a Linux distribution holds, which are also what an image
/// for its platform needs when another host builds it.
const IMAGE_RUNTIMES: &[&str] = &[
    "runtimes/js/encore-runtime.node",
    "runtimes/js/encore-api.node",
    "runtimes/js/encore-runtime-gateway.node",
    "runtimes/python/_encore_runtime.abi3.so",
    "runtimes/python/cp314t/_encore_runtime.so",
    "runtimes/python/cp315t/_encore_runtime.so",
    "runtimes/python/_encore_runtime_gateway.abi3.so",
    "runtimes/python/cp314t/_encore_runtime_gateway.so",
    "runtimes/python/cp315t/_encore_runtime_gateway.so",
];

/// Copies the distribution's [`IMAGE_RUNTIMES`], with their checksums, into
/// `target/image-bin/<platform>/`, beside the image binaries: a cross-build
/// takes them from there (`encore_cli`'s `daemon::build::image_bins`), and
/// releases publish them with the binaries. A Python ABI this build left out
/// has none.
fn stage_image_runtimes(repo: &Path, staging: &Path, platform: &str) -> Result<(), BuildError> {
    let dest = repo.join("target").join("image-bin").join(platform);
    // What an earlier build put here may be of other ABIs.
    match std::fs::remove_dir_all(dest.join("runtimes")) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    for name in IMAGE_RUNTIMES {
        let src = staging.join(name);
        if !src.is_file() {
            continue;
        }
        let path = dest.join(name);
        create_dir_all(path.parent().expect("IMAGE_RUNTIMES are in directories"))?;
        stage(&src, &path)?;
        crate::checksum::write(&path)?;
        eprintln!("{}", path.display());
    }
    Ok(())
}

/// Stamps the release version into the runtimes `cmd` builds, as
/// `encore_sdk_core::version` reads it: the SDKs compare it with their own.
fn stamp_version(cmd: &mut Command, args: &DistArgs) {
    if let Some(version) = &args.version {
        cmd.env("ENCORE_VERSION", version);
    }
}

/// The dev dashboard build at `path`, as an absolute path: `encore_devdash`'s
/// build script reads it from its own directory, not the repo's.
fn devdash_tarball(path: &Path) -> Result<PathBuf, BuildError> {
    if !path
        .metadata()
        .is_ok_and(|meta| meta.is_file() && meta.len() > 0)
    {
        return Err(BuildError::InvalidDevdashTarball(path.to_path_buf()));
    }
    Ok(std::path::absolute(path)?)
}

fn build_rust_components(
    repo: &Path,
    args: &DistArgs,
    python: Option<PythonRuntime>,
    devdash: &Path,
) -> Result<(), BuildError> {
    let target = args.target;
    // Resolve shared dependency features once and schedule the CLI and the
    // TypeScript and Python runtimes together. They all share features: each
    // dependency is compiled once, with every feature any of them enables, so
    // the runtimes also get features only the CLI needs (and the other way
    // round). The Go runtime and the other Python ABIs' runtimes are built
    // separately, without them (see `build_dist`). Explicit target configs
    // also support cross-compilation without host Python.
    let mut cmd = Command::new("cargo");
    cmd.current_dir(repo)
        .env("MACOSX_DEPLOYMENT_TARGET", "11.0")
        .env("ENCORE_DEVDASH_TARBALL", devdash);
    stamp_version(&mut cmd, args);
    cmd.args([
        "build",
        "--locked",
        "--release",
        "--timings",
        "--package",
        "encore-cli",
        // `git-remote-encore`, which `git push` to an `encore://` remote
        // runs: git finds it on PATH, beside the CLI.
        "--package",
        "encore-git-remote",
        "--package",
        "encore-sdk-ts",
        "--package",
        "encore-api-ts",
    ]);
    if let Some(python) = python {
        cmd.env(
            "PYO3_CONFIG_FILE",
            pyo3_config_file(&repo.join("target"), python)?,
        )
        .args(["--package", "encore-sdk-py"]);
    }
    run(cmd.args(["--target", target.triple(), "--target-dir", "target"]))
}

/// Builds the Python runtime, `encore-sdk-py`, for `python` in a Cargo
/// invocation of its own, as the Go runtime's is: plain, for an ABI the main
/// build doesn't build, or its gateway variant, with the `gateway` feature,
/// which the plain runtime takes none of. Each ABI's have a target directory
/// of their own: in one, each ABI's would rebuild PyO3 for the other.
fn build_python(
    repo: &Path,
    args: &DistArgs,
    python: PythonRuntime,
    gateway: bool,
    target_dir: &Path,
    side: &SideBuild,
) -> Result<(), BuildError> {
    let target = args.target;
    let mut cmd = side.command("cargo");
    stamp_version(&mut cmd, args);
    cmd.current_dir(repo)
        .env("PYO3_CONFIG_FILE", pyo3_config_file(target_dir, python)?)
        .env("MACOSX_DEPLOYMENT_TARGET", "11.0")
        .args([
            "build",
            "--locked",
            "--release",
            "--package",
            "encore-sdk-py",
        ]);
    if gateway {
        cmd.args(["--features", "gateway"]);
    }
    side.run(
        cmd.args(["--target", target.triple(), "--target-dir"])
            .arg(target_dir),
    )
}

/// The PyO3 config file for `python` in `target_dir`, where it stays from
/// one build to the next: PyO3's build script reruns when the file's path
/// changes, as a temporary directory's does each build, and so would all
/// that depends on PyO3. Rewritten only when its contents change, for builds
/// that compare modification times.
fn pyo3_config_file(target_dir: &Path, python: PythonRuntime) -> Result<PathBuf, BuildError> {
    let path = target_dir.join(format!("pyo3-config-{python}.txt"));
    let config = python.pyo3_config();
    if std::fs::read_to_string(&path).ok().as_deref() != Some(config.as_str()) {
        create_dir_all(target_dir)?;
        std::fs::write(&path, config)?;
    }
    Ok(path)
}

/// Builds the TypeScript runtime's gateway variant, `encore-sdk-ts` with its
/// `gateway` feature, in a cargo invocation of its own, as the Python
/// runtime's is.
fn build_ts_gateway(
    repo: &Path,
    args: &DistArgs,
    target_dir: &Path,
    side: &SideBuild,
) -> Result<(), BuildError> {
    let target = args.target;
    let mut cmd = side.command("cargo");
    stamp_version(&mut cmd, args);
    side.run(
        cmd.current_dir(repo)
            .env("MACOSX_DEPLOYMENT_TARGET", "11.0")
            .args([
                "build",
                "--locked",
                "--release",
                "--package",
                "encore-sdk-ts",
                "--features",
                "gateway",
                "--target",
                target.triple(),
                "--target-dir",
            ])
            .arg(target_dir),
    )
}

fn build_cueeval(
    repo: &Path,
    staging: &Path,
    target: Target,
    side: &SideBuild,
) -> Result<(), BuildError> {
    let output = staging
        .join("bin")
        .join(target.executable_name("cueeval-encore"));

    side.run(
        side.command("go")
            .current_dir(repo)
            .env("GOOS", target.go_os())
            .env("GOARCH", target.go_arch())
            .env("CGO_ENABLED", "0")
            .arg("build")
            .arg("-o")
            .arg(output)
            .arg("./cmd/cueeval-encore"),
    )
}

/// Builds that run beside the distribution's main build, one after another:
/// at a lower priority, so that the main build, which the distribution waits
/// for longest, keeps the cores it can use, and with their output in a log,
/// printed when they are done, as it would interleave with the main build's.
struct SideBuild {
    name: &'static str,
    log: PathBuf,
    started: std::time::Instant,
}

impl SideBuild {
    fn new(name: &'static str, logs: &Path) -> Self {
        let log = logs.join(format!("{}.log", name.replace(' ', "-")));
        Self {
            name,
            log,
            started: std::time::Instant::now(),
        }
    }

    /// A command running `program` at the lower priority (with `nice`, which
    /// Windows has none of).
    fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        if cfg!(unix) {
            let mut cmd = Command::new("nice");
            cmd.args(["-n", "10"]).arg(program);
            cmd
        } else {
            Command::new(program)
        }
    }

    /// Runs `cmd`, adding its output to the log. A failure is named for these
    /// builds, not for `nice`.
    fn run(&self, cmd: &mut Command) -> Result<(), BuildError> {
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log)?;
        run(cmd.stdout(log.try_clone()?).stderr(log)).map_err(|err| match err {
            BuildError::CommandFailed(_, status) => {
                BuildError::CommandFailed(self.name.to_owned(), status)
            }
            err => err,
        })
    }

    /// Prints the log, folded into a group in a GitHub Actions log.
    fn report(&self, succeeded: bool) {
        let output = std::fs::read_to_string(&self.log).unwrap_or_default();
        let outcome = if succeeded { "done" } else { "failed" };
        let elapsed = self.started.elapsed().as_secs();
        let title = format!("xtask: {} {outcome} in {elapsed}s", self.name);
        // Shown open when it failed, for the error.
        if std::env::var_os("GITHUB_ACTIONS").is_some() && succeeded {
            eprintln!("::group::{title}\n{output}::endgroup::");
        } else {
            eprintln!("{title}\n{output}");
        }
    }
}

fn stage_distribution(
    repo: &Path,
    release: &Path,
    staging: &Path,
    target: Target,
) -> Result<(), BuildError> {
    for name in ["encore", "git-remote-encore"] {
        let executable = target.executable_name(name);
        stage(
            &release.join(&executable),
            &staging.join("bin").join(&executable),
        )?;
    }

    copy_dir_all(&repo.join("sdk/go"), &staging.join("sdk/go"))?;
    // The archives `build-go-runtime` stages in the platform modules under
    // sdk/go/runtime are not for the CLI's own Go SDK, its sources for
    // parsing: the runtime/go component holds the archive a build links.
    for module in std::fs::read_dir(staging.join("sdk/go/runtime"))? {
        let module = module?;
        // Beside the modules is their README.
        if !module.file_type()?.is_dir() {
            continue;
        }
        for file in std::fs::read_dir(module.path())? {
            let path = file?.path();
            if path.extension().is_some_and(|ext| ext == "a") {
                std::fs::remove_file(path)?;
            }
        }
    }
    // The Go API framework (framework.encore.dev/v2), its own module beside the SDK.
    copy_dir_all(&repo.join("sdk/go-api"), &staging.join("sdk/go-api"))?;

    Ok(())
}

/// Adds the SDK packages in `packages` to the distribution archive at
/// `archive_path`, built without them, as [`build_dist`] bundles them, and
/// rewrites its checksum. CI builds each distribution without waiting for the
/// packages, which only this step needs.
pub(crate) fn bundle_sdk_packages(archive_path: &Path, packages: &Path) -> Result<(), BuildError> {
    let staging = tempdir()?;
    run(Command::new("tar")
        .arg("-xzf")
        .arg(archive_path)
        .arg("-C")
        .arg(staging.path()))?;
    let sdk = staging.path().join("sdk");
    if ["npm", "pypi", "crates"]
        .iter()
        .any(|sub| sdk.join(sub).exists())
    {
        return Err(BuildError::InvalidSdkPackages(
            archive_path.to_path_buf(),
            "the archive already bundles SDK packages".into(),
        ));
    }
    stage_sdk_packages(packages, &sdk)?;
    archive(staging.path(), archive_path)?;
    crate::checksum::write(archive_path)?;
    Ok(())
}

/// Bundles the SDK packages in `packages` into `sdk`: npm tarballs into
/// `npm/`, the wheel into `pypi/`, and the crates of `rust-sdk.tar.gz` into
/// `crates/`.
pub(crate) fn stage_sdk_packages(packages: &Path, sdk: &Path) -> Result<(), BuildError> {
    let invalid = |why: &str| BuildError::InvalidSdkPackages(packages.to_path_buf(), why.into());
    let (mut npm, mut wheels, mut rust) = (0, 0, None);
    for entry in std::fs::read_dir(packages)? {
        let path = entry?.path();
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        let dest = if name.starts_with("encore.dev-") && name.ends_with(".tgz") {
            npm += 1;
            sdk.join("npm")
        } else if name.starts_with("encore_dev-") && name.ends_with(".whl") {
            wheels += 1;
            sdk.join("pypi")
        } else {
            if name == "rust-sdk.tar.gz" {
                rust = Some(path);
            }
            continue;
        };
        create_dir_all(&dest)?;
        stage(&path, &dest.join(&name))?;
    }
    if npm == 0 {
        return Err(invalid("no npm tarballs (encore.dev-*.tgz)"));
    }
    if wheels != 1 {
        return Err(invalid("expected one Python wheel (encore_dev-*.whl)"));
    }
    let rust = rust.ok_or_else(|| invalid("no rust-sdk.tar.gz"))?;

    let archives = tempdir()?;
    run(Command::new("tar")
        .arg("-xzf")
        .arg(&rust)
        .arg("-C")
        .arg(archives.path()))?;
    let crates = sdk.join("crates");
    create_dir_all(&crates)?;
    let mut unpacked = 0;
    for entry in std::fs::read_dir(archives.path())? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "crate") {
            // A crate archive holds <name>-<version>/.
            run(Command::new("tar")
                .arg("-xzf")
                .arg(&path)
                .arg("-C")
                .arg(&crates))?;
            unpacked += 1;
        }
    }
    if unpacked == 0 {
        return Err(invalid("rust-sdk.tar.gz holds no crates"));
    }
    Ok(())
}

/// Stages `library_name` from the Cargo target directory `target_dir`.
fn stage_native_runtime(
    target_dir: &Path,
    staging: &Path,
    target: Target,
    library_name: &str,
    destination: &Path,
) -> Result<(), BuildError> {
    let library = target_dir
        .join(target.triple())
        .join("release")
        .join(library_name);
    let destination_path = staging.join(destination);
    let parent = destination_path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("destination has no parent: {}", destination_path.display()),
        )
    })?;
    create_dir_all(parent)?;
    stage(&library, &destination_path)
}

fn archive(staging: &Path, output: &Path) -> Result<(), BuildError> {
    run(Command::new("tar")
        .arg("-czf")
        .arg(output)
        .arg("-C")
        .arg(staging)
        .arg("."))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SDK packages as CI downloads them, in `dir/packages`.
    fn sdk_packages(dir: &Path) -> PathBuf {
        let packages = dir.join("packages");
        create_dir_all(&packages).expect("packages");
        for name in [
            "encore.dev-sdk-0.1.0-dev.42.tgz",
            "encore.dev-sdk-0.1.0-dev.42.tgz.sha256",
            "encore.dev-framework-0.1.0-dev.42.tgz",
            "encore_dev-0.1.0.dev42-py3-none-any.whl",
            "encore_dev-0.1.0.dev42.tar.gz",
        ] {
            std::fs::write(packages.join(name), name).expect("write");
        }
        // rust-sdk.tar.gz, as rust-release bundles it: crate archives and a
        // manifest, side by side.
        let release = dir.join("release");
        let src = release.join("src/encore-dev-0.1.0-dev.42");
        create_dir_all(&src).expect("crate source");
        std::fs::write(src.join("Cargo.toml"), "[package]\n").expect("write");
        run(Command::new("tar")
            .arg("-czf")
            .arg(release.join("encore-dev-0.1.0-dev.42.crate"))
            .arg("-C")
            .arg(release.join("src"))
            .arg("encore-dev-0.1.0-dev.42"))
        .expect("crate");
        std::fs::write(release.join("manifest.json"), "{}").expect("write");
        run(Command::new("tar")
            .arg("-czf")
            .arg(packages.join("rust-sdk.tar.gz"))
            .arg("-C")
            .arg(&release)
            .args(["manifest.json", "encore-dev-0.1.0-dev.42.crate"]))
        .expect("bundle");
        packages
    }

    #[test]
    fn sdk_packages_are_bundled_by_registry() {
        let dir = tempdir().expect("tempdir");
        let packages = sdk_packages(dir.path());
        let sdk = dir.path().join("sdk");
        stage_sdk_packages(&packages, &sdk).expect("staged");
        let mut found: Vec<String> = Vec::new();
        for sub in ["npm", "pypi", "crates"] {
            for entry in std::fs::read_dir(sdk.join(sub)).expect(sub) {
                found.push(format!(
                    "{sub}/{}",
                    entry.unwrap().file_name().to_string_lossy()
                ));
            }
        }
        found.sort();
        assert_eq!(
            found,
            [
                "crates/encore-dev-0.1.0-dev.42",
                "npm/encore.dev-framework-0.1.0-dev.42.tgz",
                "npm/encore.dev-sdk-0.1.0-dev.42.tgz",
                "pypi/encore_dev-0.1.0.dev42-py3-none-any.whl",
            ]
        );
        assert!(
            sdk.join("crates/encore-dev-0.1.0-dev.42/Cargo.toml")
                .is_file()
        );

        std::fs::remove_file(packages.join("rust-sdk.tar.gz")).expect("remove");
        assert!(stage_sdk_packages(&packages, &dir.path().join("again")).is_err());
    }

    #[test]
    fn side_builds_log_their_output_and_name_their_failures() {
        let logs = tempdir().expect("tempdir");
        let side = SideBuild::new("Some runtimes", logs.path());
        side.run(side.command("cargo").arg("--version"))
            .expect("ran");
        side.run(side.command("cargo").arg("--version"))
            .expect("ran again");
        let log = std::fs::read_to_string(&side.log).expect("log");
        assert_eq!(log.matches("cargo ").count(), 2, "{log}");

        let err = side
            .run(side.command("cargo").arg("no-such-subcommand"))
            .expect_err("failed");
        assert!(
            matches!(&err, BuildError::CommandFailed(name, _) if name == "Some runtimes"),
            "{err}"
        );
    }

    #[test]
    fn sdk_packages_are_added_to_a_built_archive() {
        let dir = tempdir().expect("tempdir");
        let packages = sdk_packages(dir.path());
        let staging = dir.path().join("staging");
        create_dir_all(staging.join("bin")).expect("bin");
        create_dir_all(staging.join("sdk/go")).expect("sdk/go");
        std::fs::write(staging.join("bin/encore"), "cli").expect("write");
        std::fs::write(staging.join("sdk/go/go.mod"), "module x").expect("write");
        let archive_path = dir.path().join("encore.tar.gz");
        let checksum = dir.path().join("encore.tar.gz.sha256");
        archive(&staging, &archive_path).expect("archive");
        crate::checksum::write(&archive_path).expect("checksum");
        let before = std::fs::read_to_string(&checksum).expect("checksum");

        bundle_sdk_packages(&archive_path, &packages).expect("bundled");

        let unpacked = dir.path().join("unpacked");
        create_dir_all(&unpacked).expect("unpacked");
        run(Command::new("tar")
            .arg("-xzf")
            .arg(&archive_path)
            .arg("-C")
            .arg(&unpacked))
        .expect("unpack");
        for file in [
            "bin/encore",
            "sdk/go/go.mod",
            "sdk/npm/encore.dev-sdk-0.1.0-dev.42.tgz",
            "sdk/pypi/encore_dev-0.1.0.dev42-py3-none-any.whl",
            "sdk/crates/encore-dev-0.1.0-dev.42/Cargo.toml",
        ] {
            assert!(unpacked.join(file).is_file(), "{file} is in the archive");
        }
        let after = std::fs::read_to_string(&checksum).expect("checksum");
        assert_ne!(before, after, "the checksum is of the new archive");

        // Bundling twice would hide which packages the archive holds.
        assert!(bundle_sdk_packages(&archive_path, &packages).is_err());
    }

    #[test]
    fn runtimes_split_into_components_by_variant() {
        let runtimes = tempdir().unwrap();
        let staging = tempdir().unwrap();
        let root = runtimes.path();
        for file in [
            "runtimes/js/encore-runtime.node",
            "runtimes/js/encore-api.node",
            "runtimes/js/encore-runtime-gateway.node",
            "runtimes/python/_encore_runtime.abi3.so",
            "runtimes/python/_encore_runtime_gateway.abi3.so",
            "runtimes/python/cp314t/_encore_runtime.so",
            "runtimes/python/cp314t/_encore_runtime_gateway.so",
            "runtimes/python/cp315t/_encore_runtime.so",
            "runtimes/python/cp315t/_encore_runtime_gateway.so",
        ] {
            let path = root.join(file);
            create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, file).unwrap();
        }
        let lib = staging.path().join(GO_CORE_LIB);
        create_dir_all(&lib).unwrap();
        std::fs::write(staging.path().join("sdk/go/go.mod"), "module x").unwrap();
        let target = Target::LinuxX86_64;
        // Besides the gateway archive, a stale plain one from an older build,
        // which no Go program links.
        for archive in [
            target.gateway_libraries().static_lib,
            "libencore_sdk_core.a",
        ] {
            std::fs::write(lib.join(archive), archive).unwrap();
        }

        let components = release_components(root, staging.path(), target).unwrap();
        let files = |dir: &Path| {
            let mut found = Vec::new();
            let mut stack = vec![dir.to_path_buf()];
            while let Some(d) = stack.pop() {
                for e in std::fs::read_dir(d).unwrap() {
                    let p = e.unwrap().path();
                    if p.is_dir() {
                        stack.push(p);
                    } else {
                        found.push(p.strip_prefix(dir).unwrap().to_string_lossy().into_owned());
                    }
                }
            }
            found.sort();
            found
        };
        let by_name: std::collections::BTreeMap<_, _> = components
            .iter()
            .map(|(name, dir)| (*name, files(dir.path())))
            .collect();
        assert_eq!(
            by_name["runtime/ts"],
            ["encore-api.node", "encore-runtime.node"]
        );
        assert_eq!(
            by_name["runtime/ts-gateway"],
            ["encore-runtime-gateway.node"]
        );
        assert_eq!(
            by_name["runtime/python"],
            [
                "_encore_runtime.abi3.so",
                "cp314t/_encore_runtime.so",
                "cp315t/_encore_runtime.so"
            ]
        );
        assert_eq!(
            by_name["runtime/python-gateway"],
            [
                "_encore_runtime_gateway.abi3.so",
                "cp314t/_encore_runtime_gateway.so",
                "cp315t/_encore_runtime_gateway.so"
            ]
        );
        assert!(by_name["runtime/go"].contains(&"go.mod".to_string()));
        // The gateway archive, in the platform's runtime module, which a
        // development build's services replace the published one with;
        // nothing in sdkcore/lib.
        let archives: Vec<_> = by_name["runtime/go"]
            .iter()
            .filter(|f| f.ends_with(".a"))
            .collect();
        assert_eq!(
            archives,
            ["runtime/linux-amd64/libencore_sdk_core_gateway.a"]
        );

        // What a release lays its modules out from: the gateway archive and
        // the headers, at their paths in the SDK module.
        let go = &components
            .iter()
            .find(|(name, _)| *name == "runtime/go")
            .unwrap()
            .1;
        std::fs::create_dir_all(go.path().join("appruntime/infrasdk/sdkcore/include")).unwrap();
        std::fs::write(
            go.path()
                .join("appruntime/infrasdk/sdkcore/include/encore_sdk_core.h"),
            "// header\n",
        )
        .unwrap();
        let output = tempdir().unwrap();
        write_go_module_inputs(go.path(), target, output.path()).unwrap();
        let tarball = output
            .path()
            .join(format!("go-module/runtime/go/{}.tar.gz", target.platform()));
        let listed = Command::new("tar")
            .arg("-tzf")
            .arg(&tarball)
            .output()
            .unwrap();
        let mut listed: Vec<String> = String::from_utf8_lossy(&listed.stdout)
            .lines()
            .filter(|l| !l.ends_with('/'))
            .map(|l| l.trim_start_matches("./").to_string())
            .collect();
        listed.sort();
        assert_eq!(
            listed,
            [
                "appruntime/infrasdk/sdkcore/include/encore_sdk_core.h",
                "appruntime/infrasdk/sdkcore/lib/libencore_sdk_core_gateway.a",
            ]
        );

        // A release's component keeps the SDK's sources alone.
        strip_go_static_archives(go.path(), target).unwrap();
        let kept = files(go.path());
        assert!(!kept.iter().any(|f| f.ends_with(".a")), "{kept:?}");
        assert!(kept.contains(&"go.mod".to_string()), "{kept:?}");
        drop(components);

        // A Go core missing a library is no component.
        std::fs::remove_file(lib.join("libencore_sdk_core_gateway.a")).unwrap();
        assert!(release_components(root, staging.path(), target).is_err());
    }

    #[test]
    fn windows_runtimes_are_named_as_its_loaders_look_for_them() {
        let w = Target::WindowsX86_64;
        assert_eq!(
            PythonRuntime::Abi3.gateway_destination(w),
            Path::new("runtimes/python/_encore_runtime_gateway.pyd")
        );
        assert_eq!(
            PythonRuntime::Cp314t.gateway_destination(w),
            Path::new("runtimes/python/cp314t/_encore_runtime_gateway.pyd")
        );
        assert_eq!(
            PythonRuntime::Cp315t.destination(w),
            Path::new("runtimes/python/cp315t/_encore_runtime.pyd")
        );
        assert_eq!(w.platform(), "windows-amd64");
        assert_eq!(Target::MacosArm64.platform(), "darwin-arm64");
    }
}
