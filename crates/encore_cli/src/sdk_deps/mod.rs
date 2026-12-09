//! Keeps each service's SDK version in step with this CLI.
//!
//! TypeScript, Python and Rust services pick their SDK version in their own
//! manifests, but the CLI provides what the SDK runs against (native runtimes,
//! generated code, runtime config), so the two must match. Before `encore run`,
//! `test` or `build` uses a service, as Encore v1 did:
//!
//! - an older SDK, a range or another path is rewritten to this CLI's SDK,
//!   pinned exactly, and the service's packages are reinstalled (a
//!   TypeScript service's as [`crate::daemon::js_install`] plans it);
//! - a newer SDK is an error: the build needs a matching Encore version;
//! - an exact older Rust registry pin also needs an explicit version choice.
//!   A released CLI leaves that manifest and its lockfile alone.
//!
//! Which SDK that is depends on the build ([`SdkTarget::current`]): a release
//! uses its own version from the registries, a build in a checkout uses the
//! checkout's sources, and any other build (such as the platform's builds of
//! `main`, whose versions are never published) uses the packages bundled with it.
//!
//! A Go service's module is kept in step the same way, in its `go.mod`
//! ([`go`]): a release's older SDK is moved to this release's, with `go mod
//! tidy`, and a newer one is an error; a checkout or a bundle replaces the SDK
//! with its own directory.

mod go;
mod js;
mod python;
mod rust;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use encore_parser::ir::{Service, ServiceLang};

use crate::daemon::js_install;

use crate::version::{RELEASE_CHANNEL, RELEASE_TAG, ReleaseChannel};

/// The SDK this CLI's services depend on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SdkTarget {
    /// The registries' packages of this release, whose version is SemVer
    /// without the `v`: `2.0.0-beta.6`.
    Released { version: String },
    /// The SDK sources of the checkout this CLI was built in.
    Checkout { root: PathBuf },
    /// The packages this distribution bundles, of its version (see
    /// [`encore_lib::toolchain::sdk_packages_path`]).
    Bundled { dir: PathBuf, version: String },
}

impl SdkTarget {
    /// `rel`, a `/`-separated path in the checkout at `root`, joined a
    /// component at a time: what is written into a manifest is then spelled
    /// with the platform's separators throughout, where joining it whole would
    /// leave Windows a `C:\src\encore\sdk/py/infra`.
    pub(crate) fn in_checkout(root: &Path, rel: &str) -> PathBuf {
        rel.split('/')
            .fold(root.to_path_buf(), |path, part| path.join(part))
    }

    /// This CLI's SDK, or `None` for a build that is no release and has
    /// neither a checkout nor bundled packages, whose services keep the SDK
    /// they depend on.
    pub(crate) fn current() -> Option<SdkTarget> {
        let version = RELEASE_TAG.trim_start_matches('v').to_owned();
        if *RELEASE_CHANNEL != ReleaseChannel::Dev {
            return Some(SdkTarget::Released { version });
        }
        if let Some(root) = encore_lib::toolchain::source_checkout() {
            return Some(SdkTarget::Checkout { root });
        }
        encore_lib::toolchain::sdk_packages_path().map(|dir| SdkTarget::Bundled { dir, version })
    }

    /// The release version a service's newer one is compared with; `None`
    /// when this CLI is no release, whose SDK no version is newer than.
    fn released(&self) -> Option<semver::Version> {
        match self {
            SdkTarget::Released { version } => semver::Version::parse(version).ok(),
            SdkTarget::Checkout { .. } | SdkTarget::Bundled { .. } => None,
        }
    }
}

/// The version of this release's Go SDK modules, `v2.0.0-beta.14`; `None` for
/// a build that is no release, whose Go SDK isn't published.
pub(crate) fn go_release() -> Option<String> {
    match SdkTarget::current()? {
        SdkTarget::Released { version } => Some(format!("v{version}")),
        SdkTarget::Checkout { .. } | SdkTarget::Bundled { .. } => None,
    }
}

/// Why a service's dependency on the SDK could not be made this CLI's.
#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    /// It depends on a newer SDK than this CLI's.
    #[error(
        "{} depends on {package} {found}, which is newer than this version of Encore ({cli}); \
         for a local build upgrade Encore with `encore version upgrade`; for an Encore Cloud build, \
         pin the SDK to the builder version ({cli}) or wait for the builder to be upgraded",
        manifest.display()
    )]
    Newer {
        manifest: PathBuf,
        package: &'static str,
        found: String,
        cli: String,
    },
    /// A manifest could not be read, understood or written.
    #[error("{}: {message}", path.display())]
    Manifest { path: PathBuf, message: String },
    /// This CLI's SDK is not where it should be.
    #[error("{}: {message}", path.display())]
    Missing { path: PathBuf, message: String },
    /// This CLI has no SDK the service can depend on.
    #[error("{0}")]
    Other(String),
    /// Installing the service's packages again failed.
    #[error("`{command}` failed in {}:\n{output}", dir.display())]
    Install {
        command: String,
        dir: PathBuf,
        output: String,
    },
}

impl Error {
    fn manifest(path: &Path, message: impl std::fmt::Display) -> Error {
        Error::Manifest {
            path: path.to_path_buf(),
            message: message.to_string(),
        }
    }
}

/// One dependency on the SDK, changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Change {
    /// The manifest it is in.
    pub manifest: PathBuf,
    /// What it was and is, as the manifest has it: `"@encore.dev/sdk":
    /// "2.0.0-beta.6"`, `encore-dev==2.0.0b6`, `encore-dev = "=2.0.0-beta.6"`.
    pub from: String,
    pub to: String,
}

/// What making a service's dependency on the SDK this CLI's did.
#[derive(Debug, Default)]
pub(crate) struct Aligned {
    pub changes: Vec<Change>,
    /// What installs the service's packages again: what its manifests now say
    /// is not what is installed. `None` for a TypeScript service, whose
    /// install [`align_services`] plans with the others'.
    pub install: Option<Install>,
    /// What the user should do about a dependency, which fails nothing: a Go
    /// module that vendors its dependencies (see [`go`]).
    pub warnings: Vec<String>,
}

/// A command installing a service's packages, and where it runs: the
/// service's directory, or that of the manifest it shares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Install {
    pub dir: PathBuf,
    pub command: Vec<String>,
}

/// Makes the dependency on the SDK of the `lang` service in `dir` `target`,
/// rewriting the manifests it is in. `app_root` bounds where those are: the
/// app's `package.json` a TypeScript service without one of its own shares,
/// and the local packages a Python service's manifests are rewritten in with
/// it. Installs nothing: the returned [`Aligned::install`] says what would,
/// but for a TypeScript service, whose install depends on the services it
/// shares a package or workspace with (see [`align_services`]). `env` is what
/// the go command runs in for a Go service, as [`align_services`] takes it.
pub(crate) fn align(
    dir: &Path,
    app_root: &Path,
    lang: ServiceLang,
    target: &SdkTarget,
    env: Option<&BTreeMap<String, String>>,
) -> Result<Aligned, Error> {
    let mut warnings = Vec::new();
    let (changes, install) = match lang {
        ServiceLang::TypeScript => match js::align(dir, app_root, target)? {
            Some((_, changes)) => (changes, None),
            None => (Vec::new(), None),
        },
        ServiceLang::Python => {
            let changes = python::align(dir, app_root, target)?;
            // uv resolves again from the manifests; a service installed with
            // pip has nothing to resolve.
            let install = dir.join("uv.lock").is_file().then(|| Install {
                dir: dir.to_path_buf(),
                command: vec!["uv".to_string(), "lock".to_string()],
            });
            (changes, install)
        }
        // Cargo resolves the lockfile again on the next build.
        ServiceLang::Rust => (rust::align(dir, target)?, None),
        // The go command brings the rest along as it moves the module.
        ServiceLang::Go => {
            let aligned = go::align(dir, app_root, target, env)?;
            warnings = aligned.warnings;
            (aligned.changes, None)
        }
    };
    let install = install.filter(|_| !changes.is_empty());
    Ok(Aligned {
        changes,
        install,
        warnings,
    })
}

/// Makes the Go module of the service in `dir`, in the app at `app_root`,
/// complete on this CLI's SDK, `go.sum` included (see `go::complete`):
/// for a service just written from a template. Nothing for a build with no
/// SDK of its own.
///
/// Blocking: it runs the go command.
pub(crate) fn complete_go_module(dir: &Path, app_root: &Path) -> Result<Vec<Change>, Error> {
    let Some(target) = SdkTarget::current() else {
        return Ok(Vec::new());
    };
    Ok(go::complete(dir, app_root, &target, None)?.changes)
}

/// What making services' dependencies on the SDK this CLI's did, for the
/// command that asked to print.
#[derive(Debug, Default)]
pub(crate) struct Report {
    /// Why a service's dependency could not be made this CLI's, a line each
    /// for the first [`MAX_ERRORS`]: the run, test or build fails.
    pub errors: Vec<String>,
    /// The JavaScript packages that could not be installed. Only
    /// [`align_and_install`] tells them apart from the errors, so that its
    /// caller fails only the services they are for.
    pub not_installed: Vec<NotInstalled>,
    /// The TypeScript services whose `package.json` it rewrote, so that their
    /// lockfiles no longer match: only [`align_for_build`]'s, which leaves
    /// installing their packages again to the build.
    pub stale: Vec<String>,
}

/// JavaScript packages that could not be installed: the services they are
/// for, and why.
#[derive(Debug)]
pub(crate) struct NotInstalled {
    pub services: Vec<String>,
    pub why: String,
}

impl std::fmt::Display for NotInstalled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", services_label(&self.services), self.why)
    }
}

/// Serializes alignments in the daemon, installs included: services can share
/// a local package, and a run and a build can align the same app at once.
static ALIGNING: Mutex<()> = Mutex::new(());

/// How many installs run at once.
const INSTALLS_AT_ONCE: usize = 4;

/// How many services' errors are shown in full; the rest are counted, and
/// logged.
const MAX_ERRORS: usize = 3;

/// One service to align.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ServiceDir<'a> {
    pub name: &'a str,
    pub dir: &'a Path,
    pub lang: ServiceLang,
    /// How its JavaScript packages are installed: its `build.install` (see
    /// [`js_install::configured`]).
    pub install: &'a encore_parser::ir::JsInstall,
}

impl<'a> ServiceDir<'a> {
    /// The parsed service `svc`.
    pub(crate) fn of(svc: &'a Service) -> Self {
        ServiceDir {
            name: &svc.name,
            dir: Path::new(&svc.root_dir),
            lang: svc.lang,
            install: js_install::configured(&svc.build),
        }
    }

    /// The system test suite `suite`: its tests use the SDK as a service's
    /// do. It has no build to say how its packages are installed.
    pub(crate) fn of_suite(suite: &'a encore_parser::ir::Suite) -> Self {
        static CHOSEN: encore_parser::ir::JsInstall = None;
        ServiceDir {
            name: &suite.name,
            dir: Path::new(&suite.root_dir),
            lang: suite.lang,
            install: &CHOSEN,
        }
    }
}

/// The parsed services, as [`align_services`] takes them.
pub(crate) fn services(services: &[Service]) -> impl Iterator<Item = ServiceDir<'_>> {
    services.iter().map(ServiceDir::of)
}

/// Makes each of `services`' dependency on the SDK this CLI's (see the module
/// docs), installing their packages again where that changed it. `app_root`
/// is their app's root. `env` is what the installs run in: the requesting
/// CLI's (see `daemon::app_environment`), as a build's commands are, since the
/// daemon's may find other tools and settings than the user's shell would;
/// `None` inherits the daemon's. Nothing for a build with no SDK of its own
/// (see [`SdkTarget::current`]).
///
/// Blocking: it writes files and runs the package managers.
pub(crate) fn align_services<'a>(
    app_root: &Path,
    services: impl IntoIterator<Item = ServiceDir<'a>>,
    env: Option<&BTreeMap<String, String>>,
) -> Report {
    let Some(target) = SdkTarget::current() else {
        return Report::default();
    };
    let report = align_services_to(app_root, services, Some(Vec::new()), Some(&target), env);
    let not_installed = report.not_installed.iter().map(NotInstalled::to_string);
    Report {
        errors: summarized(report.errors.into_iter().chain(not_installed).collect()),
        ..Report::default()
    }
}

/// Makes each of `services`' dependency on the SDK this CLI's as
/// [`align_services`] does, but installs no TypeScript service's packages
/// again: the build installs them itself, those of [`Report::stale`] without
/// their lockfiles.
///
/// Blocking: it writes files and runs the package managers.
pub(crate) fn align_for_build<'a>(
    app_root: &Path,
    services: impl IntoIterator<Item = ServiceDir<'a>>,
    env: Option<&BTreeMap<String, String>>,
) -> Report {
    let Some(target) = SdkTarget::current() else {
        return Report::default();
    };
    let report = align_services_to(app_root, services, None, Some(&target), env);
    Report {
        errors: summarized(report.errors),
        stale: report.stale,
        ..Report::default()
    }
}

/// Makes each of `services`' dependency on the SDK this CLI's as
/// [`align_services`] does, also for a build with no SDK of its own, which
/// changes none, and puts the packages of `packages` in place with theirs:
/// those that have none installed yet (see [`js_install::Install::installed`]),
/// planned with the ones installed again, so that each install runs once.
/// Installing a service's JavaScript packages failing is no error, but
/// [`Report::not_installed`].
///
/// Blocking: it writes files and runs the package managers.
pub(crate) fn align_and_install<'a>(
    app_root: &Path,
    services: impl IntoIterator<Item = ServiceDir<'a>>,
    packages: Vec<js_install::Service<'a>>,
    env: Option<&BTreeMap<String, String>>,
) -> Report {
    let target = SdkTarget::current();
    let report = align_services_to(app_root, services, Some(packages), target.as_ref(), env);
    for n in &report.not_installed {
        tracing::warn!("{n}");
    }
    Report {
        errors: summarized(report.errors),
        not_installed: report.not_installed,
        ..Report::default()
    }
}

/// What [`align_and_install`] does, aligning to `target` when there is one,
/// with every error kept and none logged. With no `packages`, it installs no
/// JavaScript packages, those of the TypeScript services it makes stale
/// included, as [`align_for_build`] does.
fn align_services_to<'a>(
    app_root: &Path,
    services: impl IntoIterator<Item = ServiceDir<'a>>,
    packages: Option<Vec<js_install::Service<'a>>>,
    target: Option<&SdkTarget>,
    env: Option<&BTreeMap<String, String>>,
) -> Report {
    let _aligning = ALIGNING.lock().unwrap_or_else(|e| e.into_inner());
    let mut errors = Vec::new();
    let mut not_installed = Vec::new();
    // Each install with the services it is for, as a message names them, and
    // those services again when they are JavaScript ones.
    let mut installs: Vec<(String, Option<Vec<String>>, Install)> = Vec::new();
    // The TypeScript services whose packages to install again, planned
    // together with `packages`: they may share a package or a workspace.
    let mut js = Vec::new();
    // The manifests one at a time, as services may share them; then the
    // installs, side by side.
    for service in services {
        // Without one, nothing is aligned.
        let Some(target) = target else {
            break;
        };
        let ServiceDir {
            name,
            dir,
            lang,
            install,
        } = service;
        let aligned = match align(dir, app_root, lang, target, env) {
            Ok(aligned) => aligned,
            Err(err) => {
                errors.push(format!("service {name}: {err}"));
                continue;
            }
        };
        // To the daemon log, as the changes are.
        for warning in &aligned.warnings {
            tracing::warn!(service = name, "{warning}");
        }
        if aligned.changes.is_empty() {
            continue;
        }
        for change in &aligned.changes {
            let manifest = change
                .manifest
                .strip_prefix(app_root)
                .unwrap_or(&change.manifest);
            tracing::info!(
                service = name,
                manifest = %manifest.display(),
                "SDK dependency changed: {} → {}",
                change.from,
                change.to
            );
        }
        if lang == ServiceLang::TypeScript {
            js.push(js_install::Service {
                name,
                root_dir: dir,
                install,
                stale: true,
            });
        }
        if let Some(install) = aligned.install {
            installs.push((format!("service {name}"), None, install));
        }
    }
    // An install of a stale package runs whatever is in place; any other
    // only to put packages where there are none.
    let stale: Vec<&str> = js.iter().map(|svc| svc.name).collect();
    let planned = match packages {
        Some(packages) => {
            js.extend(
                packages
                    .into_iter()
                    .filter(|svc| !stale.contains(&svc.name)),
            );
            js_install::plan(app_root, &js)
        }
        None => Ok(Vec::new()),
    };
    match planned {
        Ok(planned) => installs.extend(
            planned
                .into_iter()
                .filter(|install| {
                    install.services.iter().any(|s| stale.contains(&s.as_str()))
                        || !install.installed(app_root)
                })
                .map(|install| {
                    // To the daemon log: an install that runs on every start
                    // shows there.
                    tracing::info!(
                        services = %install.services.join(", "),
                        dir = %install.dir.display(),
                        "installing JavaScript packages: {}",
                        install.cmd.join(" ")
                    );
                    (
                        services_label(&install.services),
                        Some(install.services),
                        Install {
                            dir: install.dir,
                            command: install.cmd,
                        },
                    )
                }),
        ),
        Err(refused) => not_installed.push(NotInstalled {
            services: refused.services,
            why: refused.why,
        }),
    }
    let results = install_all(installs.iter().map(|(_, _, install)| install), env);
    for ((label, js, _), result) in installs.into_iter().zip(results) {
        let Err(err) = result else {
            continue;
        };
        match js {
            Some(services) => not_installed.push(NotInstalled {
                services,
                why: err.to_string(),
            }),
            None => errors.push(format!("{label}: {err}")),
        }
    }
    Report {
        errors,
        not_installed,
        stale: stale.into_iter().map(str::to_string).collect(),
    }
}

/// `errors` logged, and the first [`MAX_ERRORS`] of them with a count of the
/// rest, as [`Report::errors`] has them.
fn summarized(mut errors: Vec<String>) -> Vec<String> {
    for err in &errors {
        tracing::warn!("{err}");
    }
    if errors.len() > MAX_ERRORS {
        let more = errors.len() - MAX_ERRORS;
        errors.truncate(MAX_ERRORS);
        errors.push(format!(
            "{more} more service{} failed (see the daemon log)",
            if more == 1 { "" } else { "s" }
        ));
    }
    errors
}

/// `service a` or `services a, b`, as an error names those it is about.
fn services_label(services: &[String]) -> String {
    match services {
        [name] => format!("service {name}"),
        names => format!("services {}", names.join(", ")),
    }
}

/// Runs each of `installs` in `env` (see [`align_services`]),
/// [`INSTALLS_AT_ONCE`] at a time, returning their results in order.
fn install_all<'a>(
    installs: impl IntoIterator<Item = &'a Install>,
    env: Option<&BTreeMap<String, String>>,
) -> Vec<Result<(), Error>> {
    let installs: Vec<&Install> = installs.into_iter().collect();
    let next = AtomicUsize::new(0);
    let results: Vec<Mutex<Option<Result<(), Error>>>> =
        installs.iter().map(|_| Mutex::new(None)).collect();
    std::thread::scope(|scope| {
        for _ in 0..INSTALLS_AT_ONCE.min(installs.len()) {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(job) = installs.get(i) else {
                        break;
                    };
                    let result = install(&job.dir, &job.command, env);
                    *results[i].lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
                }
            });
        }
    });
    results
        .into_iter()
        .map(|r| {
            r.into_inner()
                .unwrap_or_else(|e| e.into_inner())
                .expect("each install ran")
        })
        .collect()
}

/// Runs `command` in `dir` and `env`, with its output kept for the error
/// should it fail.
fn install(
    dir: &Path,
    command: &[String],
    env: Option<&BTreeMap<String, String>>,
) -> Result<(), Error> {
    let failed = |output: String| Error::Install {
        command: command.join(" "),
        dir: dir.to_path_buf(),
        output,
    };
    let (program, args) = command.split_first().expect("an install command");
    let mut cmd = Command::new(program);
    cmd.args(args).current_dir(dir);
    // Replacing the daemon's, not layered over it, as `BuildEnv::apply` does;
    // the program is found on this `PATH`.
    if let Some(env) = env {
        cmd.env_clear().envs(env);
    }
    let output = cmd.output().map_err(|err| failed(err.to_string()))?;
    if output.status.success() {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&output.stderr);
    let text = if text.trim().is_empty() {
        String::from_utf8_lossy(&output.stdout)
    } else {
        text
    };
    // The end says what went wrong.
    let lines: Vec<&str> = text.lines().collect();
    let tail = lines[lines.len().saturating_sub(20)..].join("\n");
    Err(failed(tail))
}

/// Whether `a` and `b` name the same file or directory, as far as can be
/// told: their canonical paths when both exist, else the paths themselves.
fn same_path(a: &Path, b: &Path) -> bool {
    match (
        encore_lib::paths::canonicalize(a),
        encore_lib::paths::canonicalize(b),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// The version a requirement such as `^2.0.0`, `=2.0.0`, `>=2.0.0` or
/// `2.0.0` asks for at least, when it is one version with an operator that
/// asks for it or later; `None` for anything else (a path, a range with an
/// upper bound, several requirements), which says nothing comparable.
fn least_version(requirement: &str) -> Option<semver::Version> {
    let requirement = requirement.trim();
    let version = ["^", "~", "=", ">="]
        .iter()
        .find_map(|op| requirement.strip_prefix(op))
        .unwrap_or(requirement)
        .trim()
        .trim_start_matches('v');
    semver::Version::parse(version).ok()
}

#[cfg(test)]
mod tests;
