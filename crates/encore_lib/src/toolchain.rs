//! Finding the parts of an Encore installation that live outside the binary.
//!
//! Two of them matter to a build:
//!
//! - **`runtimes`** — the native runtime libraries the SDKs load, and the Infra
//!   SDK's Go module a parse points an application's `go.mod` at with a
//!   `replace`.
//! - **`image-bin`** — the binaries an image runs besides the app's own, built
//!   for the image's platform rather than the host's (see [`image_bin_dir`]).
//!
//! And one to the daemon:
//!
//! - **`postgres`** — the page store Postgres it runs local databases with (see
//!   [`postgres_path`]).
//!
//! And one to what an app's services depend on:
//!
//! - **`sdk`** — beside the Go SDK's sources, the TypeScript, Python and Rust
//!   SDK packages a distribution bundles (see [`sdk_packages_path`]).
//!
//! # Where the overrides come from
//!
//! Each path has an environment variable that overrides the discovery below.
//! They are read through [`crate::devenv`], so a development checkout can put
//! them in a `.env.local` at its root instead of exporting them in every shell
//! that runs `encore`.
//!
//! # Why they are found relative to the executable
//!
//! An Encore installation is relocatable: Homebrew, a tarball and a development
//! checkout all put it somewhere different, and none of them can bake an absolute
//! path into the binary. So the layout is discovered by walking up from the
//! executable and checking that what should be there is — which is also why the
//! check looks for *both* directories. One of them alone could be a coincidence.

use std::path::{Path, PathBuf};

/// Why part of the installation could not be found.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(
        "could not determine the Encore installation root, so {what} could not be found. \
         Set {env} to point at it."
    )]
    NotFound {
        what: &'static str,
        env: &'static str,
    },

    #[error("{env} is set to {path}, which does not exist")]
    Missing { env: &'static str, path: PathBuf },
}

/// The directory holding the runtime modules.
///
/// Overridden by `ENCORE_RUNTIMES_PATH`.
pub fn encore_runtimes_path() -> Result<PathBuf, Error> {
    resolve("ENCORE_RUNTIMES_PATH", "the Encore runtimes", "runtimes")
}

/// The page store Postgres the daemon's native Postgres driver runs, as
/// encoredev/postgres's `encore/dist.sh` builds it: `bin/`, `lib/` and `share/`,
/// and a `VERSION` file naming the build and the catalog version of the data
/// directories it starts.
///
/// Overridden by `ENCORE_POSTGRES_ROOT`. Does not check whether it exists: a
/// distribution has it only when its release bundled one.
pub fn postgres_path() -> Result<PathBuf, Error> {
    resolve("ENCORE_POSTGRES_ROOT", "the bundled Postgres", "postgres")
}

/// The native TypeScript runtime library loaded by the SDK through N-API.
///
/// Overridden by a non-empty `ENCORE_RUNTIME_LIB`. Otherwise,
/// `js/encore-runtime.node` under [`encore_runtimes_path`] when it is there
/// (`ENCORE_RUNTIMES_PATH`, a checkout's, an older release's), else the
/// `runtime/ts` component's when it is installed. Does not install it, and
/// returns the installation's path when neither has it; the SDK validates it
/// when loading.
pub fn ts_runtime_path() -> Result<PathBuf, Error> {
    crate::devenv::var("ENCORE_RUNTIME_LIB")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .map_or_else(
            || {
                runtime_file(
                    "js/encore-runtime.node",
                    "runtime/ts",
                    "encore-runtime.node",
                )
            },
            Ok,
        )
}

/// The TypeScript runtime's gateway variant, `encore-runtime-gateway.node`
/// (`encore-sdk-ts` built with its `gateway` feature), which a gateway
/// program — one `ENCORE_GATEWAY_LISTEN` tells where to serve its gateway —
/// loads instead of [`ts_runtime_path`]'s.
///
/// Overridden by a non-empty `ENCORE_GATEWAY_RUNTIME_LIB`. Otherwise found as
/// [`ts_runtime_path`] finds the runtime, in the `runtime/ts-gateway`
/// component. Does not check whether the library exists.
pub fn ts_gateway_runtime_path() -> Result<PathBuf, Error> {
    crate::devenv::var("ENCORE_GATEWAY_RUNTIME_LIB")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .map_or_else(
            || {
                runtime_file(
                    "js/encore-runtime-gateway.node",
                    "runtime/ts-gateway",
                    "encore-runtime-gateway.node",
                )
            },
            Ok,
        )
}

/// The TypeScript API framework's native module, `encore-api.node`, which
/// `@encore.dev/framework` decodes requests with (parser ADR 0010).
///
/// Overridden by a non-empty `ENCORE_API_RUNTIME_LIB`. Otherwise found as
/// [`ts_runtime_path`] finds the runtime, in the `runtime/ts` component. Does
/// not check whether the library exists.
pub fn ts_api_runtime_path() -> Result<PathBuf, Error> {
    crate::devenv::var("ENCORE_API_RUNTIME_LIB")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .map_or_else(
            || runtime_file("js/encore-api.node", "runtime/ts", "encore-api.node"),
            Ok,
        )
}

/// Directory containing Python native extensions, selected by the running SDK's ABI.
/// Overridden by a non-empty `ENCORE_PYTHON_RUNTIME_DIR`.
///
/// The installation's `runtimes/python` when it has the runtime (a checkout's,
/// an older release's), else the `runtime/python` component when it is
/// installed. Such a directory holds the plain runtime, and the installation's
/// the gateway variant too: see [`python_gateway_runtime_dir`].
pub fn python_runtime_dir() -> Result<PathBuf, Error> {
    python_dir("_encore_runtime", "runtime/python")
}

/// The directory holding the Python runtime's gateway variant
/// (`_encore_runtime_gateway`), which a gateway program loads: the
/// installation's `runtimes/python` when it has it, else the
/// `runtime/python-gateway` component. Overridden by
/// `ENCORE_PYTHON_RUNTIME_DIR`, which then holds both.
pub fn python_gateway_runtime_dir() -> Result<PathBuf, Error> {
    python_dir("_encore_runtime_gateway", "runtime/python-gateway")
}

fn python_dir(stem: &str, component: &str) -> Result<PathBuf, Error> {
    if let Some(dir) = crate::devenv::var("ENCORE_PYTHON_RUNTIME_DIR").filter(|p| !p.is_empty()) {
        return Ok(PathBuf::from(dir));
    }
    let legacy = encore_runtimes_path().map(|p| p.join("python"));
    if let Ok(dir) = &legacy
        && has_python_runtime(dir, stem)
    {
        return Ok(dir.clone());
    }
    if let Some(dir) = crate::components::find(component).filter(|d| has_python_runtime(d, stem)) {
        return Ok(dir);
    }
    legacy
}

/// Whether `dir` holds the Python runtime `stem` (`_encore_runtime`, or its
/// gateway variant) for either ABI.
pub fn has_python_runtime(dir: &Path, stem: &str) -> bool {
    [
        format!("{stem}.abi3.so"),
        format!("{stem}.pyd"),
        format!("cp314t/{stem}.so"),
        format!("cp314t/{stem}.pyd"),
        format!("cp315t/{stem}.so"),
        format!("cp315t/{stem}.pyd"),
    ]
    .iter()
    .any(|name| dir.join(name).is_file())
}

/// The runtime file at `legacy` under the installation's `runtimes/` when it
/// is there (a checkout's, an older release's), else `file` in the installed
/// component `component`, else the installation's path, for its caller to
/// report missing.
fn runtime_file(legacy: &str, component: &str, file: &str) -> Result<PathBuf, Error> {
    let installation = encore_runtimes_path().map(|p| p.join(legacy));
    if installation.as_ref().is_ok_and(|p| p.is_file()) {
        return installation;
    }
    if let Some(path) = crate::components::find(component)
        .map(|dir| dir.join(file))
        .filter(|p| p.is_file())
    {
        return Ok(path);
    }
    installation
}

/// The CUE evaluator, `cueeval-encore`.
///
/// Overridden by `ENCORE_CUEEVAL`, and otherwise found beside the running
/// executable — it ships in the same `bin/` directory the CLI does.
///
/// # Why a separate program
///
/// A service's configuration is written in CUE, a constraint language whose only
/// mature implementation is Go's. Evaluating it in the Rust daemon would mean
/// porting a unifier; shelling out to a small program that already links the real
/// evaluator is the honest trade. See `cmd/cueeval-encore`.
pub fn cueeval_path() -> Result<PathBuf, Error> {
    if let Some(path) = crate::devenv::var("ENCORE_CUEEVAL") {
        let path = PathBuf::from(path);
        if !path.exists() {
            return Err(Error::Missing {
                env: "ENCORE_CUEEVAL",
                path,
            });
        }
        return Ok(path);
    }

    // Beside this executable rather than under the installation root: in a
    // development checkout the two are the same `target/debug`, and in an
    // installation they are the same `bin/`.
    let beside = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join(cueeval_exe())))
        .filter(|path| path.is_file());

    beside.ok_or(Error::NotFound {
        what: "the CUE evaluator (cueeval-encore)",
        env: "ENCORE_CUEEVAL",
    })
}

fn cueeval_exe() -> &'static str {
    if cfg!(windows) {
        "cueeval-encore.exe"
    } else {
        "cueeval-encore"
    }
}

/// Where the binaries that run *inside* images are kept — the supervisor, the
/// gateway and the infra proxy — one directory per image platform: `<dir>/<os>-<arch>/<name>`, as in `linux-amd64`.
///
/// Overridden by `ENCORE_IMAGE_BIN_DIR`. Otherwise it is `image-bin` beside the
/// directory holding this executable: `<root>/image-bin` in an installation,
/// whose executable is `<root>/bin/encore`, and `target/image-bin` in a
/// development checkout, whose executable is `target/debug/encore` — which is
/// where `cargo xtask build-image-bins` puts them.
///
/// # Why not beside the executable
///
/// They are built for the image, not the host: a macOS `encore` builds Linux
/// images, for either architecture. So they cannot be the host binaries, and
/// there is one set per platform rather than one.
///
/// Whether a binary is actually there is the caller's to check: a release
/// build installs the `image-bins` component for what is missing (see
/// `encore_cli`'s `daemon::build::image_bins`).
pub fn image_bin_dir() -> Result<PathBuf, Error> {
    image_bin_dir_with(
        crate::devenv::var(IMAGE_BIN_DIR_ENV),
        std::env::current_exe().ok(),
    )
}

/// Overrides [`image_bin_dir`].
pub const IMAGE_BIN_DIR_ENV: &str = "ENCORE_IMAGE_BIN_DIR";

fn image_bin_dir_with(
    override_path: Option<std::ffi::OsString>,
    exe: Option<PathBuf>,
) -> Result<PathBuf, Error> {
    if let Some(path) = override_path.filter(|v| !v.is_empty()) {
        let path = PathBuf::from(path);
        if !path.is_dir() {
            return Err(Error::Missing {
                env: IMAGE_BIN_DIR_ENV,
                path,
            });
        }
        return Ok(path);
    }
    // Through Homebrew's symlinks to the real installation, as for the root.
    let exe = exe.map(|exe| crate::paths::canonicalize(&exe).unwrap_or(exe));
    exe.as_deref()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .map(|dir| dir.join("image-bin"))
        .ok_or(Error::NotFound {
            what: "the binaries Encore adds to images",
            env: IMAGE_BIN_DIR_ENV,
        })
}

/// The Infra SDK module — what `sdk.encore.dev/v2` is replaced with.
///
/// # Two layouts
///
/// `runtimes/` holds the native runtimes; the Infra SDK is at `sdk/go`, a *sibling*
/// rather than a member, both in the repository and in a distribution `cargo
/// xtask dist` builds. An installation may yet put it inside, so both layouts
/// are accepted, whichever is there, and `ENCORE_SDK_PATH` settles it
/// explicitly — pointing either at the module itself or at the SDK root holding
/// it.
pub fn infra_sdk_path() -> Result<PathBuf, Error> {
    if let Some(path) = crate::devenv::var("ENCORE_SDK_PATH") {
        let path = PathBuf::from(path);
        if !path.exists() {
            return Err(Error::Missing {
                env: "ENCORE_SDK_PATH",
                path,
            });
        }
        // What a `replace` needs is the Go *module*, so the module directory is
        // what this returns. The variable is named for the SDK, though, and the
        // SDK holds a module per language — so either the module or the SDK root
        // above it is accepted, rather than a build failing deep in `go mod
        // tidy` over a directory that has no `go.mod`.
        return go_module_at(&path).ok_or(Error::Missing {
            env: "ENCORE_SDK_PATH",
            path,
        });
    }

    // The installation's, when it has the SDK core's libraries (a checkout's
    // once built, an older release's); else the `runtime/go` component, the
    // whole module with them; else the installation's sources alone, which
    // parse but don't link: what builds the SDK installs the component first.
    let runtimes = encore_runtimes_path()?;
    let installed = infra_sdk_under(&runtimes);
    if let Some(sdk) = installed.as_ref().filter(|sdk| go_sdk_complete(sdk)) {
        return Ok(sdk.clone());
    }
    if let Some(sdk) = crate::components::find("runtime/go").filter(|d| d.join("go.mod").is_file())
    {
        return Ok(sdk);
    }
    installed.ok_or(Error::NotFound {
        what: "the Encore Infra SDK",
        env: "ENCORE_SDK_PATH",
    })
}

/// Whether the Go SDK module at `module` has the SDK core's static archive, in
/// one of its runtime modules (`runtime/<platform>`), which a build that is
/// no release replaces the published ones with: a checkout's once `cargo
/// xtask build-go-runtime` has staged it, or the `runtime/go` component. A
/// release's installation holds the SDK's sources alone, as its builds link
/// the archive in a published runtime module.
pub fn go_sdk_complete(module: &Path) -> bool {
    std::fs::read_dir(module.join("runtime")).is_ok_and(|modules| {
        modules.flatten().any(|m| {
            std::fs::read_dir(m.path()).is_ok_and(|files| {
                files.flatten().any(|f| {
                    let name = f.file_name();
                    let name = name.to_string_lossy();
                    name.starts_with("libencore_sdk_core") && name.ends_with(".a")
                })
            })
        })
    })
}

/// The Go API framework's module — what `framework.encore.dev/v2` is replaced with —
/// or `None` for an installation that does not ship it.
///
/// It is `go-api` beside the Infra SDK's module (`sdk/go-api` beside
/// `sdk/go`), in the repository and in a distribution alike, so it follows
/// wherever [`infra_sdk_path`] finds the SDK, `ENCORE_SDK_PATH` included.
pub fn api_framework_path() -> Result<Option<PathBuf>, Error> {
    let sdk = infra_sdk_path()?;
    // The `runtime/go` component holds the Infra SDK alone: the framework stays
    // in the installation, beside the SDK's sources.
    Ok(api_framework_beside(&sdk).or_else(|| {
        let sources = infra_sdk_under(&encore_runtimes_path().ok()?)?;
        api_framework_beside(&sources)
    }))
}

/// The API framework's module beside the Infra SDK module at `sdk`.
fn api_framework_beside(sdk: &Path) -> Option<PathBuf> {
    let dir = sdk.parent()?.join("go-api");
    dir.join("go.mod").is_file().then_some(dir)
}

/// The Go module at `path`, or in its `go` subdirectory.
fn go_module_at(path: &Path) -> Option<PathBuf> {
    if path.join("go.mod").is_file() {
        return Some(path.to_path_buf());
    }
    let go = path.join("go");
    go.join("go.mod").is_file().then_some(go)
}

/// The Infra SDK relative to the runtimes directory, in either layout.
fn infra_sdk_under(runtimes: &Path) -> Option<PathBuf> {
    let inside = runtimes.join("sdk").join("go");
    if inside.join("go.mod").is_file() {
        return Some(inside);
    }
    // The repository layout: `runtimes/` and `sdk/` side by side.
    let sibling = runtimes.parent()?.join("sdk").join("go");
    sibling.join("go.mod").is_file().then_some(sibling)
}

fn resolve(env: &'static str, what: &'static str, dir: &str) -> Result<PathBuf, Error> {
    resolve_with(env, what, dir, crate::devenv::var(env), installation_root())
}

/// The resolution itself, with the environment and the discovered root passed in.
///
/// Split out so it can be tested: the alternative is a test that sets a process
/// environment variable, and two of those racing is a flake rather than a
/// failure. Found the hard way.
fn resolve_with(
    env: &'static str,
    what: &'static str,
    dir: &str,
    override_path: Option<std::ffi::OsString>,
    root: Option<PathBuf>,
) -> Result<PathBuf, Error> {
    if let Some(path) = override_path.filter(|v| !v.is_empty()) {
        let path = PathBuf::from(path);
        // Checked rather than trusted: an override pointing at nothing produces a
        // build failure deep in the Go toolchain, which is a much worse way to
        // find out.
        if !path.exists() {
            return Err(Error::Missing { env, path });
        }
        return Ok(path);
    }

    root.map(|root| root.join(dir))
        .ok_or(Error::NotFound { what, env })
}

/// The installation this executable belongs to: the directory above its
/// `bin/`, or the checkout it was built in.
pub fn installation_dir() -> Option<PathBuf> {
    installation_root()
}

/// The installation root, found by walking up from the executable.
///
/// Installed binaries use the distribution layout. Binaries built inside a
/// checkout use its SDK and runtimes.
fn installation_root() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    installation_root_from(&exe)
}

fn installation_root_from(exe: &Path) -> Option<PathBuf> {
    // Homebrew installs through a chain of symlinks, and the layout is relative
    // to the real location rather than the link.
    let exe = crate::paths::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
    let root = exe.parent()?.parent()?;
    if is_installation(root) {
        return Some(root.to_path_buf());
    }
    checkout_root_from(&exe)
}

/// The Encore source checkout this executable was built in, when it was:
/// `target/debug/encore` and the like. `None` for an installed binary.
///
/// A build from a checkout has no published SDK of its own version, so what
/// it writes into an app (a new service's dependencies) points at the
/// checkout's SDK instead.
pub fn source_checkout() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let exe = crate::paths::canonicalize(&exe).unwrap_or(exe);
    let root = exe.parent()?.parent()?;
    if is_installation(root) {
        return None;
    }
    checkout_root_from(&exe)
}

/// The SDK packages a distribution bundles, built from the same commit as its
/// CLI: `npm/` (the TypeScript SDK's tarballs), `pypi/` (the Python SDK's
/// wheel) and `crates/` (the Rust SDK's crates, unpacked). A build that is no
/// release has no version of its own on the registries, so an app it runs or
/// builds depends on these instead (`encore_cli`'s `sdk_deps`).
///
/// `sdk` in the installation, and `None` for a binary outside one, as a
/// checkout's, which has the SDKs' sources instead. Does not check what the
/// directory holds: a distribution has only what its build bundled.
pub fn sdk_packages_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    sdk_packages_from(&exe)
}

fn sdk_packages_from(exe: &Path) -> Option<PathBuf> {
    let exe = crate::paths::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
    let root = exe.parent()?.parent()?;
    is_installation(root).then(|| root.join("sdk"))
}

/// The checkout holding `exe`, which is canonical.
fn checkout_root_from(exe: &Path) -> Option<PathBuf> {
    // Support target/debug, target/release, and target/<triple>/<profile>.
    // Do not use the working directory: an app may live in another checkout.
    // Require Encore-specific source markers, not just a generic SDK directory.
    exe.ancestors()
        .skip(1)
        .find(|root| {
            root.join("Cargo.toml").is_file()
                && root.join("crates/encore_cli/Cargo.toml").is_file()
                && root.join("sdk/py/pyproject.toml").is_file()
                && root.join("sdk/go/go.mod").is_file()
        })
        .map(Path::to_path_buf)
}

/// Reports whether a directory looks like an Encore installation: the
/// directory above an installed `bin/encore`.
///
/// The Go SDK's sources and one more directory, not either alone: `sdk` is a
/// plausible name for something else, and a wrong guess here sends the build
/// looking for runtimes that are not there. An installation that bundles its
/// runtimes has `runtimes/`; one whose runtimes are components (see
/// [`crate::components`]) has only `bin/` beside its SDK.
pub fn is_installation(root: &Path) -> bool {
    root.join("sdk").join("go").is_dir()
        && (root.join("bin").is_dir() || root.join("runtimes").is_dir())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkout_binaries_find_runtimes_without_a_go_toolchain() {
        let checkout = tempfile::tempdir().unwrap();
        let root = checkout.path();
        for marker in [
            "Cargo.toml",
            "crates/encore_cli/Cargo.toml",
            "sdk/py/pyproject.toml",
            "sdk/go/go.mod",
        ] {
            let path = root.join(marker);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        }
        for binary in [
            "target/debug/encore",
            "target/release/encore",
            "target/aarch64-apple-darwin/debug/encore",
        ] {
            let discovered = installation_root_from(&root.join(binary));
            assert_eq!(discovered.as_deref(), Some(root));
            assert_eq!(
                resolve_for_test(None, discovered.as_deref()).unwrap(),
                root.join("runtimes")
            );
            // A checkout has the SDKs' sources, not packages.
            assert_eq!(sdk_packages_from(&root.join(binary)), None);
        }
        std::fs::remove_file(root.join("crates/encore_cli/Cargo.toml")).unwrap();
        assert_eq!(
            installation_root_from(&root.join("target/debug/encore")),
            None
        );
    }

    #[test]
    fn installed_binary_and_symlink_find_the_distribution() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("installation");
        std::fs::create_dir_all(root.join("runtimes")).unwrap();
        std::fs::create_dir_all(root.join("sdk/go")).unwrap();
        std::fs::create_dir_all(root.join("bin")).unwrap();
        let binary = root.join("bin/encore");
        std::fs::write(&binary, "").unwrap();
        let expected = crate::paths::canonicalize(&root).unwrap();
        assert_eq!(installation_root_from(&binary), Some(expected.clone()));
        assert_eq!(sdk_packages_from(&binary), Some(expected.join("sdk")));
        #[cfg(unix)]
        {
            let link = dir.path().join("encore-alpha");
            std::os::unix::fs::symlink(&binary, &link).unwrap();
            assert_eq!(installation_root_from(&link), Some(expected));
        }
    }

    fn resolve_for_test(
        override_path: Option<&Path>,
        root: Option<&Path>,
    ) -> Result<PathBuf, Error> {
        resolve_with(
            "ENCORE_RUNTIMES_PATH",
            "the Encore runtimes",
            "runtimes",
            override_path.map(|p| p.as_os_str().to_owned()),
            root.map(Path::to_path_buf),
        )
    }

    #[test]
    fn an_override_wins_over_the_discovered_root() {
        // Which is how a development checkout points at runtimes it built
        // itself, in a tree that has no installation layout at all.
        let existing = std::env::temp_dir();
        let got = resolve_for_test(Some(&existing), Some(Path::new("/somewhere/else")))
            .expect("expected the override");
        assert_eq!(got, existing);
    }

    #[test]
    fn an_override_pointing_at_nothing_is_an_error() {
        // Trusting it would surface as a missing standard library, deep inside the
        // Go toolchain, which is a much worse way to find out.
        let missing = std::env::temp_dir().join("encore-does-not-exist-xyz");
        let err = resolve_for_test(Some(&missing), None).expect_err("expected an error");
        assert!(matches!(err, Error::Missing { .. }), "{err}");
        // And it says which variable to fix.
        assert!(err.to_string().contains("ENCORE_RUNTIMES_PATH"), "{err}");
    }

    #[test]
    fn without_an_override_the_directory_hangs_off_the_root() {
        let got = resolve_for_test(None, Some(Path::new("/opt/encore"))).expect("expected a path");
        assert_eq!(got, Path::new("/opt/encore/runtimes"));
    }

    #[test]
    fn with_neither_the_error_names_the_variable_to_set() {
        let err = resolve_for_test(None, None).expect_err("expected an error");
        assert!(matches!(err, Error::NotFound { .. }), "{err}");
        assert!(err.to_string().contains("ENCORE_RUNTIMES_PATH"), "{err}");
    }

    #[test]
    fn an_empty_override_is_no_override() {
        // An unset variable and one set to the empty string mean the same thing,
        // and shells produce the second more often than anyone intends.
        let got = resolve_for_test(Some(Path::new("")), Some(Path::new("/opt/encore")));
        assert_eq!(
            got.expect("expected the root"),
            Path::new("/opt/encore/runtimes")
        );
    }

    #[test]
    fn an_installation_needs_the_go_sdk_and_one_more_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("sdk").join("go")).expect("create");
        // The SDK alone, which could be a coincidence.
        assert!(!is_installation(root));
        // An installation from before the runtimes were components.
        std::fs::create_dir_all(root.join("runtimes")).expect("create");
        assert!(is_installation(root));
        std::fs::remove_dir(root.join("runtimes")).expect("remove");
        // One that holds them apart: its CLI and the SDK's sources.
        std::fs::create_dir_all(root.join("bin")).expect("create");
        assert!(is_installation(root));
    }

    #[test]
    fn the_infra_sdk_is_found_in_either_layout() {
        // `runtimes/` holds the native runtimes, and the Infra SDK is a sibling of it in
        // the repository — but an installation may well put it inside. Both are
        // accepted because packaging has not settled it yet.
        let root = std::env::temp_dir().join("encore-sdk-layout-test");
        let _ = std::fs::remove_dir_all(&root);
        let runtimes = root.join("runtimes");
        std::fs::create_dir_all(&runtimes).expect("create");

        // Neither layout present.
        assert_eq!(infra_sdk_under(&runtimes), None);

        // The sibling layout, as the repository has it.
        let sibling = root.join("sdk").join("go");
        std::fs::create_dir_all(&sibling).expect("create");
        std::fs::write(sibling.join("go.mod"), "module sdk.encore.dev/v2\n").expect("write");
        assert_eq!(infra_sdk_under(&runtimes), Some(sibling));

        // Inside `runtimes/`, which wins when it is there.
        let inside = runtimes.join("sdk").join("go");
        std::fs::create_dir_all(&inside).expect("create");
        std::fs::write(inside.join("go.mod"), "module sdk.encore.dev/v2\n").expect("write");
        assert_eq!(infra_sdk_under(&runtimes), Some(inside));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn image_binaries_sit_beside_the_executables_directory() {
        // An installation, and a development checkout.
        for (exe, dir) in [
            ("/opt/encore/bin/encore", "/opt/encore/image-bin"),
            (
                "/src/encore/target/debug/encore",
                "/src/encore/target/image-bin",
            ),
        ] {
            assert_eq!(
                image_bin_dir_with(None, Some(PathBuf::from(exe))).unwrap(),
                Path::new(dir)
            );
        }
    }

    #[test]
    fn the_image_binary_override_must_exist() {
        let existing = std::env::temp_dir();
        assert_eq!(
            image_bin_dir_with(Some(existing.clone().into_os_string()), None).unwrap(),
            existing
        );

        let missing = std::env::temp_dir().join("encore-does-not-exist-xyz");
        let err = image_bin_dir_with(Some(missing.into_os_string()), None).unwrap_err();
        assert!(err.to_string().contains(IMAGE_BIN_DIR_ENV), "{err}");
    }

    #[test]
    fn a_directory_without_a_go_mod_is_not_the_infra_sdk() {
        // An empty `sdk/go` would otherwise be accepted and fail inside `go mod
        // tidy`, with an error about a missing go.mod rather than about the layout.
        let root = std::env::temp_dir().join("encore-sdk-empty-test");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sdk").join("go")).expect("create");
        std::fs::create_dir_all(root.join("runtimes")).expect("create");
        assert_eq!(infra_sdk_under(&root.join("runtimes")), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_api_framework_sits_beside_the_infra_sdk() {
        let root = tempfile::tempdir().unwrap();
        let sdk = root.path().join("sdk").join("go");
        std::fs::create_dir_all(&sdk).unwrap();
        std::fs::write(sdk.join("go.mod"), "module sdk.encore.dev/v2\n").unwrap();
        // An installation from before the API framework has none.
        assert_eq!(api_framework_beside(&sdk), None);

        let api = root.path().join("sdk").join("go-api");
        std::fs::create_dir_all(&api).unwrap();
        std::fs::write(api.join("go.mod"), "module framework.encore.dev/v2\n").unwrap();
        assert_eq!(api_framework_beside(&sdk), Some(api));
    }

    #[test]
    fn the_repositorys_api_framework_is_found() {
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        assert!(
            api_framework_beside(&repo.join("sdk/go")).is_some(),
            "sdk/go-api is the framework.encore.dev/v2 module"
        );
    }
}
