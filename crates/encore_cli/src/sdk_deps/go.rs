//! A Go service's dependency on the SDK: the `sdk.encore.dev/v2` its module's
//! `go.mod` requires, and `framework.encore.dev/v2`, the API framework, where
//! the module requires that too.
//!
//! Encore builds, runs and tests a Go service with the go command as its
//! module is, in the app's own `go.work` if it has one: the SDK is what the
//! module requires, and the SDK core is linked statically, from the module
//! itself (see `daemon::build::go_link_args`). So the module is kept on this
//! Encore's SDK, as the other languages' manifests are:
//!
//! - **A release's** SDK is published ([`SdkTarget::Released`]). A module
//!   requiring an older version, such as the `v2.0.0` the service templates
//!   require as a placeholder for this release's, or a newer one never
//!   published, is moved to this release's: `go mod edit -require`, then
//!   `go mod tidy -e` to bring its
//!   other requirements and `go.sum` along. One requiring a newer,
//!   published version is an error: upgrade Encore. A `replace` of the SDK
//!   with a local directory, which a checkout or a bundle wrote, is dropped
//!   first. The module's `go` line is raised to the SDK's, and with it the
//!   `go.work`'s the module is in, which Go requires to be no lower.
//! - **A checkout's or a bundle's** SDK is published nowhere: the module
//!   replaces the SDK (and the framework) with its directory, and the SDK's
//!   runtime modules with theirs in it, `runtime/<platform>`, which hold the
//!   core's static archive its builds link. Where that SDK requires more than
//!   the module lists, the module needs `go mod tidy`, as after any change of
//!   what it requires; Encore Cloud's builder, where nobody can run it, adds
//!   it as it builds (see `daemon::build::go_mod_flag`).
//!
//! `go mod tidy` reads the imports of every platform, so it would download the
//! SDK's runtime module of each, which holds the SDK core's static archive for
//! that platform: about 140 MiB a version, where a build only needs its own
//! platform's. So tidy runs with the runtime modules replaced by empty
//! stand-ins, and their `go.sum` lines come from the checksum database,
//! sum.golang.org, which the go command checks downloads against too. Where
//! the checksum database is off for them (`GOSUMDB`, `GONOSUMDB`,
//! `GOPRIVATE`) or can't be reached, tidy runs without stand-ins and
//! downloads them.
//!
//! `-e` has tidy go on past an import it can't resolve, such as one of another
//! module of the app's `go.work`. It also has it go on when it can't load the
//! SDK, whose requirement it then removes as one nothing needs, and succeed.
//! So tidy runs with a Go new enough for the SDK, and a module tidy removed the
//! SDK from over an error is left as it was ([`Go::move_to`]).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use encore_lib::gomod::{
    API_FRAMEWORK_MODULE, INFRA_SDK_MODULE, compare_go_versions, go_directive, local_replacements,
    required_versions, requirements, work_uses,
};

use super::{Change, Error, SdkTarget, same_path};

/// The module path prefix of the SDK's runtime modules,
/// `sdk.encore.dev/runtime/<platform>/v2`.
const RUNTIME_PREFIX: &str = "sdk.encore.dev/runtime/";

/// The checksum database the go command uses unless told otherwise.
const SUMDB: &str = "sum.golang.org";

/// What aligning a Go service did.
#[derive(Debug, Default)]
pub(super) struct Aligned {
    pub changes: Vec<Change>,
    /// What the user should do about the module, which fails nothing.
    pub warnings: Vec<String>,
}

/// Makes the module of the Go service in `dir` depend on `target`'s SDK (see
/// the module docs). `app_root` bounds the search for its `go.mod`; `env` is
/// what the go command runs in (see [`super::align_services`]).
pub(super) fn align(
    dir: &Path,
    app_root: &Path,
    target: &SdkTarget,
    env: Option<&BTreeMap<String, String>>,
) -> Result<Aligned, Error> {
    let Some(go_mod) = enclosing_go_mod(dir, app_root) else {
        return Ok(Aligned::default());
    };
    let contents = std::fs::read_to_string(&go_mod).map_err(|e| Error::manifest(&go_mod, e))?;
    if required_versions(&contents, INFRA_SDK_MODULE).is_empty() {
        // It doesn't require the SDK.
        return Ok(Aligned::default());
    }
    let go = Go { env };
    match target {
        SdkTarget::Released { version } => match semver::Version::parse(version) {
            Ok(cli) => align_to_release(&go, &go_mod, contents, &cli),
            Err(_) => Ok(Aligned::default()),
        },
        SdkTarget::Checkout { .. } | SdkTarget::Bundled { .. } => {
            align_to_local(&go, &go_mod, &contents)
        }
    }
}

/// Makes the module of the Go service in `dir` complete on `target`'s SDK:
/// requiring it, with every requirement and `go.sum` line its imports need.
/// For a module just written from a template, which has no `go.sum`; unlike
/// [`align`], it tidies a module already on the SDK too, and moves one on a
/// newer SDK back to `target`'s.
pub(super) fn complete(
    dir: &Path,
    app_root: &Path,
    target: &SdkTarget,
    env: Option<&BTreeMap<String, String>>,
) -> Result<Aligned, Error> {
    let Some(go_mod) = enclosing_go_mod(dir, app_root) else {
        return Ok(Aligned::default());
    };
    let contents = std::fs::read_to_string(&go_mod).map_err(|e| Error::manifest(&go_mod, e))?;
    if required_versions(&contents, INFRA_SDK_MODULE).is_empty() {
        return Ok(Aligned::default());
    }
    let go = Go { env };
    let module_dir = go_mod.parent().expect("a go.mod's directory");
    match target {
        SdkTarget::Released { version } => {
            let want = format!("v{version}");
            let mut modules = vec![INFRA_SDK_MODULE];
            if !required_versions(&contents, API_FRAMEWORK_MODULE).is_empty() {
                modules.push(API_FRAMEWORK_MODULE);
            }
            let raised = go.move_to(module_dir, &modules, &want).map_err(|why| {
                Error::manifest(
                    &go_mod,
                    format!("updating {INFRA_SDK_MODULE} to {want}: {why}"),
                )
            })?;
            Ok(Aligned {
                changes: raised.into_iter().collect(),
                warnings: Vec::new(),
            })
        }
        SdkTarget::Checkout { .. } | SdkTarget::Bundled { .. } => {
            let aligned = align_to_local(&go, &go_mod, &contents)?;
            // The runtime modules are local directories too, so this downloads
            // only the SDK's own requirements. Without `-e`, which would drop
            // the SDK's requirement over an error rather than report it (and
            // does when the module's Go is older than the SDK's).
            go.run(module_dir, &["mod", "tidy"])
                .map_err(|why| Error::manifest(&go_mod, why))?;
            Ok(aligned)
        }
    }
}

/// Whether `module` is one of the SDK's: the SDK, the API framework, or a
/// runtime module.
fn is_sdk_module(module: &str) -> bool {
    module == INFRA_SDK_MODULE
        || module == API_FRAMEWORK_MODULE
        || module.starts_with(RUNTIME_PREFIX)
}

/// Moves the module whose `go.mod` is at `go_mod` (holding `contents`) to the
/// release `cli`'s SDK.
fn align_to_release(
    go: &Go<'_>,
    go_mod: &Path,
    mut contents: String,
    cli: &semver::Version,
) -> Result<Aligned, Error> {
    let module_dir = go_mod.parent().expect("a go.mod's directory");
    let want = format!("v{cli}");
    let mut changes = Vec::new();

    // A local SDK a build of Encore that is no release put there.
    let local: Vec<(String, String)> = local_replacements(&contents)
        .into_iter()
        .filter(|(module, _)| is_sdk_module(module))
        .collect();
    if !local.is_empty() {
        let mut edit = vec!["mod".to_string(), "edit".to_string()];
        edit.extend(
            local
                .iter()
                .map(|(module, _)| format!("-dropreplace={module}")),
        );
        go.run(module_dir, &edit)
            .map_err(|why| Error::manifest(go_mod, why))?;
        changes.extend(local.into_iter().map(|(module, dir)| Change {
            manifest: go_mod.to_path_buf(),
            from: format!("replace {module} => {dir}"),
            to: format!("{module} from the module proxy"),
        }));
        contents = std::fs::read_to_string(go_mod).map_err(|e| Error::manifest(go_mod, e))?;
    }

    let found = required_versions(&contents, INFRA_SDK_MODULE);
    let first = found.first().cloned().unwrap_or_default();
    match plan(&found, cli, || go.published(INFRA_SDK_MODULE)) {
        Plan::Current => {
            return Ok(Aligned {
                changes,
                warnings: Vec::new(),
            });
        }
        Plan::Newer(found) => {
            return Err(Error::Newer {
                manifest: go_mod.to_path_buf(),
                package: INFRA_SDK_MODULE,
                found,
                cli: cli.to_string(),
            });
        }
        Plan::Unknown(why) => {
            return Err(Error::manifest(
                go_mod,
                format!(
                    "requires {INFRA_SDK_MODULE} {first}, which is newer than this Encore \
                     ({want}), and could not check whether that version is published: {why}"
                ),
            ));
        }
        Plan::Move => {}
    }

    let mut modules = vec![(INFRA_SDK_MODULE, first)];
    if let Some(framework) = required_versions(&contents, API_FRAMEWORK_MODULE).first() {
        modules.push((API_FRAMEWORK_MODULE, framework.clone()));
    }
    let paths: Vec<&str> = modules.iter().map(|(path, _)| *path).collect();
    let raised = go.move_to(module_dir, &paths, &want).map_err(|why| {
        Error::manifest(
            go_mod,
            format!("updating {INFRA_SDK_MODULE} to {want}: {why}"),
        )
    })?;
    changes.extend(
        modules
            .into_iter()
            .filter(|(_, from)| *from != want)
            .map(|(path, from)| Change {
                manifest: go_mod.to_path_buf(),
                from: format!("{path} {from}"),
                to: format!("{path} {want}"),
            }),
    );
    changes.extend(raised);
    let mut warnings = Vec::new();
    if module_dir.join("vendor").is_dir() {
        warnings.push(format!(
            "{} uses vendored dependencies; run `go mod vendor` there to update the SDK",
            module_dir.display()
        ));
    }
    Ok(Aligned { changes, warnings })
}

/// Makes the module whose `go.mod` is at `go_mod` (holding `contents`)
/// replace the SDK, and the API framework where it requires that, with this
/// build's own: a checkout's or a bundle's, which no module proxy has.
fn align_to_local(go: &Go<'_>, go_mod: &Path, contents: &str) -> Result<Aligned, Error> {
    let module_dir = go_mod.parent().expect("a go.mod's directory");
    let sdk =
        encore_lib::toolchain::infra_sdk_path().map_err(|err| Error::Other(err.to_string()))?;
    // The SDK's runtime modules, which hold the core's static archive, are
    // published with a release only: a local SDK's replace them too.
    let mut wanted = runtime_modules(&sdk);
    wanted.insert(0, (INFRA_SDK_MODULE.to_string(), sdk));
    if !required_versions(contents, API_FRAMEWORK_MODULE).is_empty() {
        match encore_lib::toolchain::api_framework_path() {
            Ok(Some(dir)) => wanted.push((API_FRAMEWORK_MODULE.to_string(), dir)),
            Ok(None) => {
                return Err(Error::Other(
                    "this Encore build does not include the Go API framework".to_string(),
                ));
            }
            Err(err) => return Err(Error::Other(err.to_string())),
        }
    }
    let replaced = local_replacements(contents);
    let stale: Vec<&(String, PathBuf)> = wanted
        .iter()
        .filter(|(module, dir)| {
            !replaced
                .iter()
                .any(|(m, target)| m == module && same_path(&module_dir.join(target), dir))
        })
        .collect();
    if stale.is_empty() {
        return Ok(Aligned::default());
    }
    let mut edit = vec!["mod".to_string(), "edit".to_string()];
    edit.extend(
        stale
            .iter()
            .map(|(module, dir)| format!("-replace={module}={}", dir.display())),
    );
    go.run(module_dir, &edit)
        .map_err(|why| Error::manifest(go_mod, why))?;
    let changes = stale
        .into_iter()
        .map(|(module, dir)| Change {
            manifest: go_mod.to_path_buf(),
            from: match replaced.iter().find(|(m, _)| m == module) {
                Some((_, target)) => format!("replace {module} => {target}"),
                None => format!("{module} from the module proxy"),
            },
            to: format!("replace {module} => {}", dir.display()),
        })
        .collect();
    Ok(Aligned {
        changes,
        warnings: Vec::new(),
    })
}

/// The runtime modules of the local SDK module at `sdk`, by module path: each
/// directory under its `runtime/` with a `go.mod`, as `sdk/go/go.mod`
/// replaces them. Only the host's holds an archive, which is all a native
/// build imports; the others' `go.mod`s answer for the rest of the module
/// graph.
fn runtime_modules(sdk: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(sdk.join("runtime")) else {
        return Vec::new();
    };
    let mut modules: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let dir = entry.path();
            let contents = std::fs::read_to_string(dir.join("go.mod")).ok()?;
            let module = module_path(&contents)?;
            module
                .starts_with(RUNTIME_PREFIX)
                .then(|| (module.to_string(), dir))
        })
        .collect();
    modules.sort();
    modules
}

/// The path the `module` directive of a `go.mod` holding `contents` names.
fn module_path(contents: &str) -> Option<&str> {
    contents.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("module")?;
        rest.starts_with(char::is_whitespace)
            .then(|| rest.trim().trim_matches('"'))
            .filter(|path| !path.is_empty())
    })
}

/// The `go.mod` of the module `dir` is in: its own, or the nearest one above
/// it up to `app_root`.
fn enclosing_go_mod(dir: &Path, app_root: &Path) -> Option<PathBuf> {
    let mut at = Some(dir);
    while let Some(dir) = at {
        let go_mod = dir.join("go.mod");
        if go_mod.is_file() {
            return Some(go_mod);
        }
        if dir == app_root {
            break;
        }
        at = dir.parent().filter(|parent| parent.starts_with(app_root));
    }
    None
}

/// What to do with a module that requires the SDK at `found`.
#[derive(Debug, PartialEq, Eq)]
enum Plan {
    /// It requires this release's.
    Current,
    /// Move it to this release's.
    Move,
    /// It requires this published version, newer than this release's.
    Newer(String),
    /// It requires a newer version, which may or may not be published.
    Unknown(String),
}

/// What to do with a module requiring the SDK at `found` when this release is
/// `cli`. `published` lists the versions of the SDK published, which only a
/// newer version needs: one never published is a placeholder, not the SDK of
/// a newer Encore.
fn plan(
    found: &[String],
    cli: &semver::Version,
    published: impl FnOnce() -> Result<Vec<String>, String>,
) -> Plan {
    let want = format!("v{cli}");
    if found.iter().all(|version| *version == want) {
        return Plan::Current;
    }
    let newer: Vec<&String> = found
        .iter()
        .filter(|version| semver_of(version).is_some_and(|version| version > *cli))
        .collect();
    if newer.is_empty() {
        return Plan::Move;
    }
    match published() {
        Ok(versions) => match newer.into_iter().find(|version| versions.contains(version)) {
            Some(version) => Plan::Newer(version.clone()),
            None => Plan::Move,
        },
        Err(why) => Plan::Unknown(why),
    }
}

/// A Go module version as SemVer: `v2.0.0-beta.6` is `2.0.0-beta.6`.
fn semver_of(version: &str) -> Option<semver::Version> {
    semver::Version::parse(version.strip_prefix('v')?).ok()
}

/// Whether a module or workspace whose `go` line is `found` is of an older Go
/// than `go`, as one without a `go` line is.
fn older(found: Option<&str>, go: &str) -> bool {
    found.is_none_or(|found| compare_go_versions(found, go).is_lt())
}

/// The errors about `module` in `said`, what `go mod tidy -e` printed: not its
/// progress, which names modules too.
fn errors_about<'a>(module: &str, said: &'a str) -> Vec<&'a str> {
    const PROGRESS: [&str; 3] = ["go: downloading ", "go: finding ", "go: found "];
    said.lines()
        .filter(|line| !PROGRESS.iter().any(|p| line.starts_with(p)) && line.contains(module))
        .collect()
}

/// The end of what the go command said.
fn last_lines(lines: Vec<&str>) -> String {
    lines[lines.len().saturating_sub(10)..].join("\n")
}

/// Runs the go command, in the environment of the requesting CLI.
struct Go<'a> {
    env: Option<&'a BTreeMap<String, String>>,
}

impl Go<'_> {
    /// `go args...` in `dir`, outside any workspace; its standard output, or
    /// the end of what it said on failure.
    fn run<S: AsRef<std::ffi::OsStr>>(&self, dir: &Path, args: &[S]) -> Result<String, String> {
        self.run_with(dir, args, None).map(|(stdout, _)| stdout)
    }

    /// [`run`](Self::run), with the Go `toolchain` rather than the one the
    /// environment chooses, if given: its standard output and error.
    fn run_with<S: AsRef<std::ffi::OsStr>>(
        &self,
        dir: &Path,
        args: &[S],
        toolchain: Option<&str>,
    ) -> Result<(String, String), String> {
        let mut cmd = self.command(dir);
        // The app's own `go.work`, or one in a directory above, would make
        // this edit the workspace's modules rather than this one.
        cmd.args(args).env("GOWORK", "off");
        if let Some(toolchain) = toolchain {
            cmd.env("GOTOOLCHAIN", toolchain);
        }
        let output = cmd.output().map_err(|err| format!("go: {err}"))?;
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            return Ok((stdout, stderr));
        }
        if stderr.trim().is_empty() {
            // Where `-json` has it say why.
            return Err(String::from_utf8_lossy(&output.stdout).into_owned());
        }
        Err(last_lines(stderr.lines().collect()))
    }

    /// The go command in `dir`, in the environment of the requesting CLI.
    fn command(&self, dir: &Path) -> Command {
        let mut cmd = Command::new("go");
        cmd.current_dir(dir);
        // Replacing the daemon's, not layered over it, as installs do; the go
        // command is found on this `PATH`.
        if let Some(env) = self.env {
            cmd.env_clear().envs(env);
        }
        cmd
    }

    /// The `go.work` the module in `dir` is a module of, if any, and what it
    /// holds.
    fn workspace(&self, dir: &Path) -> Option<(PathBuf, String)> {
        let output = self.command(dir).args(["env", "GOWORK"]).output().ok()?;
        let path = String::from_utf8(output.stdout).ok()?;
        let path = path.trim();
        if path.is_empty() || path == "off" {
            return None;
        }
        let path = PathBuf::from(path);
        let contents = std::fs::read_to_string(&path).ok()?;
        let base = path.parent()?;
        let uses = work_uses(&contents);
        uses.iter()
            .any(|used| same_path(&base.join(used), dir))
            .then_some((path, contents))
    }

    /// The published versions of `module`, as the module proxy lists them.
    fn published(&self, module: &str) -> Result<Vec<String>, String> {
        let tmp = tempfile::tempdir().map_err(|err| err.to_string())?;
        let out = self.run(tmp.path(), &["list", "-m", "-json", "-versions", module])?;
        #[derive(serde::Deserialize)]
        struct Listed {
            #[serde(rename = "Versions", default)]
            versions: Vec<String>,
        }
        let listed: Listed = serde_json::from_str(&out).map_err(|err| err.to_string())?;
        Ok(listed.versions)
    }

    /// The values of the go environment variables `names`, as `go env` has
    /// them in `dir`.
    fn vars(&self, dir: &Path, names: &[&str]) -> Result<BTreeMap<String, String>, String> {
        let mut args = vec!["env", "-json"];
        args.extend_from_slice(names);
        let out = self.run(dir, &args)?;
        serde_json::from_str(&out).map_err(|err| err.to_string())
    }

    /// Makes the module in `module_dir` require `modules` at `version`, with
    /// the `go` line, the requirements and the `go.sum` lines that brings (see
    /// the module docs). Returns what it changed of the `go.work` the module is
    /// in, if that had to follow.
    fn move_to(
        &self,
        module_dir: &Path,
        modules: &[&str],
        version: &str,
    ) -> Result<Option<Change>, String> {
        let tmp = tempfile::tempdir().map_err(|err| err.to_string())?;
        let tmp = tmp.path();
        // The go command edits a copy, `-modfile`, with its `go.sum` beside
        // it; the module's own files are written once it succeeds.
        // The copy is in a directory of its own, as a module is, which says
        // what Go it selects.
        let copy = tmp.join("module");
        std::fs::create_dir(&copy).map_err(|err| err.to_string())?;
        let modfile = copy.join("go.mod");
        let sumfile = copy.join("go.sum");
        let go_mod = module_dir.join("go.mod");
        let go_sum = module_dir.join("go.sum");
        let before = std::fs::read_to_string(&go_mod).map_err(|err| err.to_string())?;
        std::fs::write(&modfile, &before).map_err(|err| err.to_string())?;
        if go_sum.is_file() {
            std::fs::copy(&go_sum, &sumfile).map_err(|err| err.to_string())?;
        }
        let modfile_flag = format!("-modfile={}", modfile.display());

        // The SDK's runtime modules at `version`, as its `go.mod` requires
        // them, and their `go.sum` lines, unless the checksum database is
        // off for them or can't be reached.
        let sdk = self.sdk_go_mod(tmp, version)?;
        let runtimes: Vec<String> = requirements(&sdk)
            .into_iter()
            .map(|(path, _)| path)
            .filter(|path| path.starts_with(RUNTIME_PREFIX))
            .collect();
        let sums = match self.sumdb_lines(module_dir, &runtimes, version) {
            Ok(sums) => Some(sums),
            Err(why) => {
                tracing::info!(
                    "downloading the Go SDK's runtime modules of every platform, \
                     as their checksums are not at hand: {why}"
                );
                None
            }
        };

        let mut edit = vec!["mod".to_string(), "edit".to_string(), modfile_flag.clone()];
        edit.extend(modules.iter().map(|m| format!("-require={m}@{version}")));
        // A module can't require one of a newer Go than its own.
        let raised = go_directive(&sdk).filter(|go| older(go_directive(&before), go));
        edit.extend(raised.map(|go| format!("-go={go}")));
        if sums.is_some() {
            for (i, runtime) in runtimes.iter().enumerate() {
                let stand_in = tmp.join("stand-in").join(i.to_string());
                std::fs::create_dir_all(&stand_in).map_err(|err| err.to_string())?;
                std::fs::write(stand_in.join("go.mod"), format!("module {runtime}\n"))
                    .map_err(|err| err.to_string())?;
                std::fs::write(stand_in.join("runtime.go"), "package runtime\n")
                    .map_err(|err| err.to_string())?;
                edit.push(format!("-replace={runtime}={}", stand_in.display()));
            }
        }
        self.run(module_dir, &edit)?;
        // The go command selects the Go its module needs, as `GOTOOLCHAIN`
        // lets it, but by the module's own go.mod, not the copy `-modfile`
        // names, which needs a newer one if its `go` line was raised: that is
        // the Go it selects in the copy's directory. One `GOTOOLCHAIN` keeps
        // too old fails below, saying so.
        let toolchain = match raised {
            Some(_) => {
                let version = |dir: &Path| self.run(dir, &["env", "GOVERSION"]);
                let selected = version(&copy)?.trim().to_string();
                (selected != version(module_dir)?.trim()).then_some(selected)
            }
            None => None,
        };
        let (_, said) = self.run_with(
            module_dir,
            &["mod", "tidy", "-e", &modfile_flag],
            toolchain.as_deref(),
        )?;
        if sums.is_some() {
            let mut drop = vec!["mod".to_string(), "edit".to_string(), modfile_flag.clone()];
            drop.extend(runtimes.iter().map(|r| format!("-dropreplace={r}")));
            self.run(module_dir, &drop)?;
        }

        let after = std::fs::read_to_string(&modfile).map_err(|err| err.to_string())?;
        // tidy removes what nothing imports, and, going on past errors, what it
        // couldn't load.
        for module in modules {
            let errors = errors_about(module, &said);
            if required_versions(&after, module).is_empty() && !errors.is_empty() {
                return Err(last_lines(errors));
            }
        }
        // The go.work first: failing, it leaves the module as it was. It may
        // not be older than its modules, and is at most as old as this one was.
        let mut work_change = None;
        if let (Some(go), Some((path, work))) = (go_directive(&after), self.workspace(module_dir)) {
            let found = go_directive(&work);
            if older(found, go) {
                let edit = [
                    "work",
                    "edit",
                    &format!("-go={go}"),
                    &path.to_string_lossy(),
                ];
                self.run(module_dir, &edit)?;
                work_change = Some(Change {
                    manifest: path,
                    from: found.map_or("no go line".to_string(), |found| format!("go {found}")),
                    to: format!("go {go}"),
                });
            }
        }
        let mut sum = std::fs::read_to_string(&sumfile).unwrap_or_default();
        if let Some(lines) = &sums {
            sum = merge_go_sum(&sum, lines);
        }
        if after != before {
            std::fs::write(&go_mod, after).map_err(|err| err.to_string())?;
        }
        if std::fs::read_to_string(&go_sum).ok().as_deref() != Some(sum.as_str()) {
            std::fs::write(&go_sum, sum).map_err(|err| err.to_string())?;
        }
        Ok(work_change)
    }

    /// The `go.mod` of the SDK at `version`, which the go command downloads (a
    /// few kilobytes).
    fn sdk_go_mod(&self, tmp: &Path, version: &str) -> Result<String, String> {
        #[derive(serde::Deserialize)]
        struct Downloaded {
            #[serde(rename = "GoMod", default)]
            go_mod: String,
            #[serde(rename = "Error", default)]
            error: String,
        }
        let query = format!("{INFRA_SDK_MODULE}@{version}");
        let out = self
            .run(tmp, &["mod", "download", "-json", &query])
            .map_err(|why| match serde_json::from_str::<Downloaded>(&why) {
                Ok(failed) => failed.error,
                Err(_) => why,
            })?;
        let downloaded: Downloaded = serde_json::from_str(&out).map_err(|err| err.to_string())?;
        std::fs::read_to_string(&downloaded.go_mod)
            .map_err(|err| format!("{}: {err}", downloaded.go_mod))
    }

    /// The `go.sum` lines of `modules` at `version`, from sum.golang.org, if
    /// the go command in `dir` checks them against it.
    fn sumdb_lines(
        &self,
        dir: &Path,
        modules: &[String],
        version: &str,
    ) -> Result<Vec<String>, String> {
        let vars = self.vars(dir, &["GOSUMDB", "GONOSUMDB", "GOPRIVATE"])?;
        let var = |name: &str| vars.get(name).map(String::as_str).unwrap_or_default();
        if !uses_default_sumdb(var("GOSUMDB")) {
            return Err(format!("GOSUMDB is {:?}", var("GOSUMDB")));
        }
        // GONOSUMDB defaults to GOPRIVATE.
        let exempt = match var("GONOSUMDB") {
            "" => var("GOPRIVATE"),
            exempt => exempt,
        };
        if let Some(module) = modules.iter().find(|m| matches_prefix_patterns(exempt, m)) {
            return Err(format!("checksum database is disabled for {module}"));
        }
        lookup_all(modules, version)
    }
}

/// Whether `gosumdb`, the value of `GOSUMDB`, is sum.golang.org at its own
/// address (the default), the only checksum database looked up here.
fn uses_default_sumdb(gosumdb: &str) -> bool {
    let gosumdb = gosumdb.trim();
    if gosumdb.contains(' ') {
        // A database at another address.
        return false;
    }
    gosumdb.split('+').next() == Some(SUMDB)
}

/// Whether `path` matches one of `patterns`, a comma-separated list of glob
/// patterns, each matching a path whose leading elements it matches, as the
/// go command reads `GONOSUMDB` and `GOPRIVATE`.
fn matches_prefix_patterns(patterns: &str, path: &str) -> bool {
    patterns.split(',').map(str::trim).any(|pattern| {
        if pattern.is_empty() {
            return false;
        }
        let elements = pattern.split('/').count();
        let prefix: Vec<&str> = path.split('/').take(elements).collect();
        prefix.len() == elements && glob_match(pattern, &prefix.join("/"))
    })
}

/// Go's `path.Match`, for `*` (any run of characters but `/`) and `?` (one
/// character but `/`): what module patterns use.
fn glob_match(pattern: &str, name: &str) -> bool {
    fn go(pattern: &[char], name: &[char]) -> bool {
        match pattern.split_first() {
            None => name.is_empty(),
            Some(('*', rest)) => (0..=name.len())
                .take_while(|&i| i == 0 || name[i - 1] != '/')
                .any(|i| go(rest, &name[i..])),
            Some(('?', rest)) => {
                matches!(name.split_first(), Some((c, tail)) if *c != '/' && go(rest, tail))
            }
            Some((c, rest)) => {
                matches!(name.split_first(), Some((n, tail)) if n == c && go(rest, tail))
            }
        }
    }
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    go(&pattern, &name)
}

/// The `go.sum` lines of each of `modules` at `version`, looked up in
/// sum.golang.org: its zip's hash and its `go.mod`'s.
fn lookup_all(modules: &[String], version: &str) -> Result<Vec<String>, String> {
    // On a thread of its own, with a runtime of its own: this runs in the
    // daemon's blocking threads.
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|err| err.to_string())?;
                runtime.block_on(async {
                    let client = encore_platform::tls::http_client()
                        // The database fetches a version it hasn't seen from
                        // the module proxy first: tens of megabytes.
                        .timeout(Duration::from_secs(60))
                        .build()
                        .map_err(|err| err.to_string())?;
                    let mut tasks = tokio::task::JoinSet::new();
                    for module in modules {
                        let (client, module, version) =
                            (client.clone(), module.clone(), version.to_string());
                        tasks.spawn(async move { lookup(&client, &module, &version).await });
                    }
                    let mut lines = Vec::new();
                    while let Some(result) = tasks.join_next().await {
                        lines.extend(result.map_err(|err| err.to_string())??);
                    }
                    Ok(lines)
                })
            })
            .join()
            .map_err(|_| "the checksum lookup panicked".to_string())?
    })
}

/// The `go.sum` lines of `module` at `version` in sum.golang.org.
async fn lookup(
    client: &reqwest::Client,
    module: &str,
    version: &str,
) -> Result<Vec<String>, String> {
    let url = format!("https://{SUMDB}/lookup/{}@{version}", escape_path(module));
    let response = client
        .get(&url)
        .send()
        .await
        .map_err(|err| format!("{url}: {err}"))?;
    if !response.status().is_success() {
        return Err(format!("{url}: {}", response.status()));
    }
    let body = response
        .text()
        .await
        .map_err(|err| format!("{url}: {err}"))?;
    record_lines(&body, module, version).ok_or_else(|| format!("{url}: no record of {module}"))
}

/// The two `go.sum` lines of `module` at `version` in a lookup's response:
/// a record number, the lines, then the signed tree head.
fn record_lines(body: &str, module: &str, version: &str) -> Option<Vec<String>> {
    let zip = format!("{module} {version} h1:");
    let go_mod = format!("{module} {version}/go.mod h1:");
    let zip = body.lines().find(|line| line.starts_with(&zip))?;
    let go_mod = body.lines().find(|line| line.starts_with(&go_mod))?;
    Some(vec![zip.to_string(), go_mod.to_string()])
}

/// A module path as the checksum database and module proxies spell it in a
/// URL: each capital letter as `!` and its lower case.
fn escape_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        if c.is_ascii_uppercase() {
            out.push('!');
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// `go_sum` with `lines` added, each module's version once, sorted as the go
/// command writes it: by module path, then version, a version's zip before
/// its `go.mod`.
fn merge_go_sum(go_sum: &str, lines: &[String]) -> String {
    let mut entries: BTreeMap<(String, String), String> = BTreeMap::new();
    for line in go_sum
        .lines()
        .map(str::to_string)
        .chain(lines.iter().cloned())
    {
        let mut fields = line.split_whitespace();
        let (Some(path), Some(version)) = (fields.next(), fields.next()) else {
            continue;
        };
        entries.insert((path.to_string(), version.to_string()), line.clone());
    }
    let mut sorted: Vec<((String, String), String)> = entries.into_iter().collect();
    sorted.sort_by(|((pa, va), _), ((pb, vb), _)| {
        pa.cmp(pb).then_with(|| {
            let key = |v: &str| {
                let (version, go_mod) = match v.strip_suffix("/go.mod") {
                    Some(version) => (version.to_string(), true),
                    None => (v.to_string(), false),
                };
                (semver_of(&version), version, go_mod)
            };
            let (a, b) = (key(va), key(vb));
            match (&a.0, &b.0) {
                (Some(x), Some(y)) => x.cmp(y),
                _ => a.1.cmp(&b.1),
            }
            .then(a.2.cmp(&b.2))
        })
    });
    let mut out: String = sorted
        .into_iter()
        .map(|(_, line)| line)
        .collect::<Vec<_>>()
        .join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> semver::Version {
        semver::Version::parse(s).unwrap()
    }

    fn strings(s: &[&str]) -> Vec<String> {
        s.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn plans_by_the_version_required() {
        let cli = v("2.0.0-beta.14");
        let unasked = || -> Result<Vec<String>, String> { panic!("not asked") };
        assert_eq!(
            plan(&strings(&["v2.0.0-beta.14"]), &cli, unasked),
            Plan::Current
        );
        assert_eq!(
            plan(&strings(&["v2.0.0-beta.13"]), &cli, unasked),
            Plan::Move
        );
        assert_eq!(
            plan(&strings(&["v2.0.0-beta.9"]), &cli, unasked),
            Plan::Move
        );
        // A newer version: published, or a template's placeholder.
        let published = || Ok(strings(&["v2.0.0-beta.13", "v2.0.0-beta.15"]));
        assert_eq!(
            plan(&strings(&["v2.0.0-beta.15"]), &cli, published),
            Plan::Newer("v2.0.0-beta.15".into())
        );
        assert_eq!(plan(&strings(&["v2.0.0"]), &cli, published), Plan::Move);
        assert_eq!(
            plan(&strings(&["v2.0.0"]), &cli, || Err("offline".into())),
            Plan::Unknown("offline".into())
        );
    }

    /// What leaves a module as it is, without running the go command: no go
    /// command is on this `PATH`, so one that ran would fail the alignment.
    #[test]
    fn leaves_modules_it_has_no_business_moving() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        std::fs::create_dir_all(&app).unwrap();
        let env = BTreeMap::from([("PATH".to_string(), String::new())]);
        let released = SdkTarget::Released {
            version: "2.0.0-beta.14".into(),
        };
        for go_mod in [
            // This release's already.
            "module app\n\nrequire sdk.encore.dev/v2 v2.0.0-beta.14\n",
            // No SDK.
            "module app\n\nrequire example.com/a v1.0.0\n",
        ] {
            std::fs::write(app.join("go.mod"), go_mod).unwrap();
            let aligned = align(&app, &app, &released, Some(&env)).unwrap();
            assert!(
                aligned.changes.is_empty() && aligned.warnings.is_empty(),
                "{go_mod}"
            );
            assert_eq!(std::fs::read_to_string(app.join("go.mod")).unwrap(), go_mod);
        }
    }

    /// A module that can't be moved is an error, the module untouched:
    /// Encore's build uses the SDK it requires.
    #[test]
    fn a_module_that_cannot_be_moved_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        std::fs::create_dir_all(&app).unwrap();
        let go_mod = "module app\n\nrequire sdk.encore.dev/v2 v2.0.0-beta.9\n";
        std::fs::write(app.join("go.mod"), go_mod).unwrap();
        let env = BTreeMap::from([("PATH".to_string(), String::new())]);
        let released = SdkTarget::Released {
            version: "2.0.0-beta.14".into(),
        };
        let err = align(&app, &app, &released, Some(&env)).unwrap_err();
        assert!(
            err.to_string()
                .contains("updating sdk.encore.dev/v2 to v2.0.0-beta.14"),
            "{err}"
        );
        assert_eq!(std::fs::read_to_string(app.join("go.mod")).unwrap(), go_mod);
    }

    /// A checkout's build replaces the SDK and its runtime modules with its
    /// own, once; a release then drops those replacements. Runs the go
    /// command, when there is one.
    #[test]
    fn a_checkout_replaces_the_sdk_with_its_own_and_a_release_drops_it() {
        if Command::new("go").arg("version").output().is_err() {
            return;
        }
        let Ok(sdk) = encore_lib::toolchain::infra_sdk_path() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(
            app.join("go.mod"),
            "module app\n\ngo 1.27\n\nrequire sdk.encore.dev/v2 v2.0.0\n",
        )
        .unwrap();
        let checkout = SdkTarget::Checkout {
            root: dir.path().join("encore"),
        };
        let aligned = align(&app, &app, &checkout, None).unwrap();
        let runtimes = runtime_modules(&sdk);
        assert!(!runtimes.is_empty(), "{}", sdk.display());
        assert_eq!(
            aligned.changes.len(),
            1 + runtimes.len(),
            "{:?}",
            aligned.changes
        );
        let contents = std::fs::read_to_string(app.join("go.mod")).unwrap();
        let replaced = local_replacements(&contents);
        let wanted = std::iter::once((INFRA_SDK_MODULE.to_string(), sdk.clone())).chain(runtimes);
        for (module, dir) in wanted {
            assert!(
                replaced
                    .iter()
                    .any(|(m, target)| *m == module && same_path(&app.join(target), &dir)),
                "{module} in {contents}"
            );
        }
        // Again: nothing to do.
        assert!(
            align(&app, &app, &checkout, None)
                .unwrap()
                .changes
                .is_empty()
        );

        // A release drops it before it moves the module, which this release,
        // never published, can't be moved to: an error, the replacement gone.
        let released = SdkTarget::Released {
            version: "2.0.0-beta.999".into(),
        };
        let env: BTreeMap<String, String> = std::env::vars()
            .chain([("GOPROXY".to_string(), "off".to_string())])
            .collect();
        assert!(align(&app, &app, &released, Some(&env)).is_err());
        let contents = std::fs::read_to_string(app.join("go.mod")).unwrap();
        assert!(local_replacements(&contents).is_empty(), "{contents}");
    }

    #[test]
    fn a_local_sdks_runtime_modules_are_its_runtime_directories() {
        let dir = tempfile::tempdir().unwrap();
        let sdk = dir.path();
        for (name, go_mod) in [
            (
                "linux-amd64",
                "module sdk.encore.dev/runtime/linux-amd64/v2\n",
            ),
            (
                "darwin-arm64",
                "// The core.\nmodule \"sdk.encore.dev/runtime/darwin-arm64/v2\"\n",
            ),
            ("other", "module example.com/other\n"),
        ] {
            std::fs::create_dir_all(sdk.join("runtime").join(name)).unwrap();
            std::fs::write(sdk.join("runtime").join(name).join("go.mod"), go_mod).unwrap();
        }
        // A directory without a module, as the README beside them is no module.
        std::fs::create_dir_all(sdk.join("runtime/empty")).unwrap();
        std::fs::write(sdk.join("runtime/README.md"), "# Runtime modules\n").unwrap();
        assert_eq!(
            runtime_modules(sdk),
            [
                (
                    "sdk.encore.dev/runtime/darwin-arm64/v2".to_string(),
                    sdk.join("runtime/darwin-arm64")
                ),
                (
                    "sdk.encore.dev/runtime/linux-amd64/v2".to_string(),
                    sdk.join("runtime/linux-amd64")
                ),
            ]
        );
        assert!(runtime_modules(&sdk.join("nowhere")).is_empty());
        assert_eq!(module_path("modules x\n"), None);
    }

    #[test]
    fn finds_the_enclosing_go_mod_within_the_app() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        std::fs::create_dir_all(app.join("svc/inner")).unwrap();
        std::fs::write(dir.path().join("go.mod"), "module outside\n").unwrap();
        assert_eq!(enclosing_go_mod(&app.join("svc/inner"), &app), None);
        std::fs::write(app.join("go.mod"), "module app\n").unwrap();
        assert_eq!(
            enclosing_go_mod(&app.join("svc/inner"), &app),
            Some(app.join("go.mod"))
        );
        std::fs::write(app.join("svc/go.mod"), "module svc\n").unwrap();
        assert_eq!(
            enclosing_go_mod(&app.join("svc/inner"), &app),
            Some(app.join("svc/go.mod"))
        );
    }

    #[test]
    fn reads_gosumdb_and_the_patterns_exempting_modules() {
        assert!(uses_default_sumdb("sum.golang.org"));
        assert!(uses_default_sumdb(
            "sum.golang.org+033de0ae+Ac4zctda0e5eza+HJyk9SxEdh+s3Ux18htTTAD8OuAn8"
        ));
        assert!(!uses_default_sumdb("off"));
        assert!(!uses_default_sumdb("sum.golang.google.cn"));
        assert!(!uses_default_sumdb(
            "sum.golang.org https://sumdb.example.com"
        ));

        let runtime = "sdk.encore.dev/runtime/linux-amd64/v2";
        assert!(matches_prefix_patterns("sdk.encore.dev", runtime));
        assert!(matches_prefix_patterns(
            "example.com, *.encore.dev",
            runtime
        ));
        assert!(matches_prefix_patterns("sdk.encore.dev/runtime/*", runtime));
        assert!(!matches_prefix_patterns("", runtime));
        assert!(!matches_prefix_patterns("encore.dev", runtime));
        assert!(!matches_prefix_patterns(
            "sdk.encore.dev/runtime/linux-amd64/v2/x",
            runtime
        ));
        // `*` matches the first element, and doesn't cross a `/`.
        assert!(matches_prefix_patterns("*", runtime));
        assert!(!glob_match("*", "a/b"));
    }

    #[test]
    fn reads_a_lookup_response() {
        let body = "72030292\n\
            sdk.encore.dev/runtime/linux-amd64/v2 v2.0.0-beta.13 h1:zip=\n\
            sdk.encore.dev/runtime/linux-amd64/v2 v2.0.0-beta.13/go.mod h1:mod=\n\
            \n\
            go.sum database tree\n";
        assert_eq!(
            record_lines(
                body,
                "sdk.encore.dev/runtime/linux-amd64/v2",
                "v2.0.0-beta.13"
            ),
            Some(strings(&[
                "sdk.encore.dev/runtime/linux-amd64/v2 v2.0.0-beta.13 h1:zip=",
                "sdk.encore.dev/runtime/linux-amd64/v2 v2.0.0-beta.13/go.mod h1:mod=",
            ]))
        );
        assert_eq!(record_lines(body, "other", "v1.0.0"), None);
        assert_eq!(escape_path("github.com/Azure/x"), "github.com/!azure/x");
    }

    #[test]
    fn merges_go_sum_lines_in_the_go_commands_order() {
        let go_sum = "sdk.encore.dev/v2 v2.0.0-beta.14 h1:sdk=\n\
            sdk.encore.dev/v2 v2.0.0-beta.14/go.mod h1:sdkmod=\n\
            example.com/a v1.10.0/go.mod h1:a10=\n\
            example.com/a v1.9.0 h1:a9=\n";
        let added = strings(&[
            "sdk.encore.dev/runtime/linux-amd64/v2 v2.0.0-beta.14/go.mod h1:rmod=",
            "sdk.encore.dev/runtime/linux-amd64/v2 v2.0.0-beta.14 h1:r=",
            // Already there: once.
            "sdk.encore.dev/v2 v2.0.0-beta.14 h1:sdk=",
        ]);
        assert_eq!(
            merge_go_sum(go_sum, &added),
            "example.com/a v1.9.0 h1:a9=\n\
             example.com/a v1.10.0/go.mod h1:a10=\n\
             sdk.encore.dev/runtime/linux-amd64/v2 v2.0.0-beta.14 h1:r=\n\
             sdk.encore.dev/runtime/linux-amd64/v2 v2.0.0-beta.14/go.mod h1:rmod=\n\
             sdk.encore.dev/v2 v2.0.0-beta.14 h1:sdk=\n\
             sdk.encore.dev/v2 v2.0.0-beta.14/go.mod h1:sdkmod=\n"
        );
    }

    /// Moves a module requiring the SDK's placeholder to v2.0.0-beta.13
    /// against the real module proxy and checksum database, and checks that
    /// it builds without Encore having downloaded any runtime module but the
    /// host's. Needs the network and a C toolchain:
    /// `cargo test -p encore-cli go_module_moves_to_a_release -- --ignored`.
    #[test]
    #[ignore]
    fn go_module_moves_to_a_release() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        let cache = dir.path().join("modcache");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(
            app.join("go.mod"),
            "module example.com/app\n\ngo 1.27.4\n\nrequire sdk.encore.dev/v2 v2.0.0\n",
        )
        .unwrap();
        std::fs::write(
            app.join("main.go"),
            "package main\n\nimport \"sdk.encore.dev/v2/secrets\"\n\n\
             var greeting = secrets.New[string](\"Greeting\", secrets.Config{Scope: secrets.Global})\n\n\
             func main() { _ = greeting }\n",
        )
        .unwrap();
        let mut env: BTreeMap<String, String> = std::env::vars().collect();
        env.insert("GOMODCACHE".into(), cache.display().to_string());
        env.insert("GOFLAGS".into(), "-modcacherw".into());
        let aligned = align(
            &app,
            &app,
            &SdkTarget::Released {
                version: "2.0.0-beta.13".into(),
            },
            Some(&env),
        )
        .unwrap();
        assert!(aligned.warnings.is_empty(), "{:?}", aligned.warnings);
        assert_eq!(aligned.changes.len(), 1);
        let go_mod = std::fs::read_to_string(app.join("go.mod")).unwrap();
        assert!(
            go_mod.contains("sdk.encore.dev/v2 v2.0.0-beta.13"),
            "{go_mod}"
        );
        // The runtime modules are required at the release, and the stand-ins
        // they were replaced with are gone.
        assert!(
            go_mod.contains("sdk.encore.dev/runtime/linux-amd64/v2 v2.0.0-beta.13 // indirect"),
            "{go_mod}"
        );
        assert!(!go_mod.contains("replace"), "{go_mod}");
        let go_sum = std::fs::read_to_string(app.join("go.sum")).unwrap();
        for platform in ["darwin-arm64", "linux-amd64", "windows-amd64"] {
            let module = format!("sdk.encore.dev/runtime/{platform}/v2 v2.0.0-beta.13");
            assert!(go_sum.contains(&format!("{module} h1:")), "{go_sum}");
            assert!(go_sum.contains(&format!("{module}/go.mod h1:")), "{go_sum}");
        }
        // No runtime module's zip came down.
        let downloads = cache.join("cache/download/sdk.encore.dev/runtime");
        let zips = walk_zips(&downloads);
        assert!(zips.is_empty(), "downloaded {zips:?}");

        // A plain `go build` checks the host's against go.sum.
        let go = Go { env: Some(&env) };
        go.run(&app, &["build", "-o", "app", "."]).unwrap();
    }

    /// Completes a module already requiring the release, without a `go.sum`,
    /// which [`align`] leaves as it is, and moves one requiring a newer SDK
    /// back. Needs the network and a C toolchain:
    /// `cargo test -p encore-cli go_module_completes_on_a_release -- --ignored`.
    #[test]
    #[ignore]
    fn go_module_completes_on_a_release() {
        for required in ["v2.0.0-beta.13", "v2.0.1"] {
            let dir = tempfile::tempdir().unwrap();
            let app = dir.path().join("app");
            std::fs::create_dir_all(&app).unwrap();
            std::fs::write(
                app.join("go.mod"),
                format!(
                    "module example.com/app\n\ngo 1.27.0\n\nrequire sdk.encore.dev/v2 {required}\n"
                ),
            )
            .unwrap();
            std::fs::write(
                app.join("main.go"),
                "package main\n\nimport \"sdk.encore.dev/v2/secrets\"\n\n\
                 var greeting = secrets.New[string](\"Greeting\", secrets.Config{Scope: secrets.Global})\n\n\
                 func main() { _ = greeting }\n",
            )
            .unwrap();
            let target = SdkTarget::Released {
                version: "2.0.0-beta.13".into(),
            };
            complete(&app, &app, &target, None).unwrap();
            let go_mod = std::fs::read_to_string(app.join("go.mod")).unwrap();
            assert!(
                go_mod.contains("sdk.encore.dev/v2 v2.0.0-beta.13"),
                "{go_mod}"
            );
            assert!(app.join("go.sum").is_file());
            Go { env: None }
                .run(&app, &["build", "-o", "app", "."])
                .unwrap();
        }
    }

    /// An app of a service and a library in a `go.work`, of Go 1.21, and a
    /// module proxy whose SDK, v2.0.0-beta.14, is of another: `None` without a
    /// go command, which may not download a Go.
    struct OlderGo {
        _dir: tempfile::TempDir,
        root: PathBuf,
        env: BTreeMap<String, String>,
    }

    impl OlderGo {
        fn new(main: &str, sdk_go: &str) -> Option<Self> {
            if Command::new("go").arg("version").output().is_err() {
                return None;
            }
            let dir = tempfile::tempdir().unwrap();
            let root = encore_lib::paths::canonicalize(dir.path()).unwrap();
            let write = |name: &str, contents: &str| {
                let path = root.join(name);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, contents).unwrap();
            };
            write(
                "app/orders/go.mod",
                "module example.com/orders\n\ngo 1.21\n\n\
                 require sdk.encore.dev/v2 v2.0.0-beta.9\n",
            );
            write("app/orders/main.go", main);
            write("app/lib/go.mod", "module example.com/lib\n\ngo 1.21\n");
            write("app/lib/lib.go", "package lib\n");
            write("app/go.work", "go 1.21\n\nuse (\n\t./orders\n\t./lib\n)\n");

            // The layout `GOPROXY=file://…` reads.
            let sdk = &format!("module sdk.encore.dev/v2\n\ngo {sdk_go}\n");
            let at = "proxy/sdk.encore.dev/v2/@v/";
            write(&format!("{at}list"), "v2.0.0-beta.14\n");
            write(
                &format!("{at}v2.0.0-beta.14.info"),
                r#"{"Version":"v2.0.0-beta.14"}"#,
            );
            write(&format!("{at}v2.0.0-beta.14.mod"), sdk);
            write(
                "zip/main.go",
                "package main\n\nimport (\n\t\"archive/zip\"\n\t\"os\"\n)\n\nfunc main() {\n\
                 \tout, _ := os.Create(os.Args[1])\n\tw := zip.NewWriter(out)\n\
                 \tfor i := 2; i < len(os.Args); i += 2 {\n\
                 \t\tf, _ := w.Create(os.Args[i])\n\t\tf.Write([]byte(os.Args[i+1]))\n\t}\n\
                 \tw.Close()\n\tout.Close()\n}\n",
            );
            let file = |name: &str| format!("sdk.encore.dev/v2@v2.0.0-beta.14/{name}");
            let zipped = Command::new("go")
                .args(["run", "main.go"])
                .arg(root.join(format!("{at}v2.0.0-beta.14.zip")))
                .args([&file("go.mod"), sdk])
                .args([&file("secrets/secrets.go"), "package secrets\n"])
                .current_dir(root.join("zip"))
                .env("GOWORK", "off")
                .output()
                .unwrap();
            assert!(zipped.status.success(), "{zipped:?}");

            let mut env: BTreeMap<String, String> = std::env::vars().collect();
            env.remove("GOWORK");
            let proxy = root.join("proxy").display().to_string().replace('\\', "/");
            let slash = if proxy.starts_with('/') { "" } else { "/" };
            env.extend(
                [
                    ("GOPROXY", format!("file://{slash}{proxy}")),
                    ("GOSUMDB", "off".to_string()),
                    ("GOTOOLCHAIN", "local".to_string()),
                    ("GOFLAGS", "-modcacherw".to_string()),
                    ("GOMODCACHE", root.join("modcache").display().to_string()),
                ]
                .map(|(key, value)| (key.to_string(), value)),
            );
            Some(OlderGo {
                _dir: dir,
                root,
                env,
            })
        }

        fn align(&self) -> Result<Aligned, Error> {
            let released = SdkTarget::Released {
                version: "2.0.0-beta.14".into(),
            };
            let app = self.root.join("app");
            align(&app.join("orders"), &app, &released, Some(&self.env))
        }

        fn read(&self, name: &str) -> String {
            std::fs::read_to_string(self.root.join("app").join(name)).unwrap()
        }
    }

    #[test]
    fn a_module_of_an_older_go_is_moved_with_its_go_line_and_go_work() {
        // The library isn't published: an import tidy goes on past.
        let Some(app) = OlderGo::new(
            "package main\n\nimport (\n\t_ \"example.com/lib\"\n\
             \t_ \"sdk.encore.dev/v2/secrets\"\n)\n\nfunc main() {}\n",
            "1.22",
        ) else {
            return;
        };
        let aligned = app.align().unwrap();
        let go_mod = app.read("orders/go.mod");
        assert_eq!(
            required_versions(&go_mod, INFRA_SDK_MODULE),
            ["v2.0.0-beta.14"]
        );
        assert_eq!(go_directive(&go_mod), Some("1.22"), "{go_mod}");
        let go_work = app.read("go.work");
        assert_eq!(go_directive(&go_work), Some("1.22"), "{go_work}");
        // The go command sorts them.
        assert_eq!(work_uses(&go_work), ["./lib", "./orders"]);
        let work = Change {
            manifest: app.root.join("app/go.work"),
            from: "go 1.21".into(),
            to: "go 1.22".into(),
        };
        assert_eq!(aligned.changes.len(), 2, "{:?}", aligned.changes);
        assert!(
            aligned.changes[1].from == work.from
                && aligned.changes[1].to == work.to
                && same_path(&aligned.changes[1].manifest, &work.manifest),
            "{:?}",
            aligned.changes
        );
        // The library's, which nothing raises, is as it was.
        assert_eq!(
            app.read("lib/go.mod"),
            "module example.com/lib\n\ngo 1.21\n"
        );
    }

    #[test]
    fn a_go_work_the_module_is_not_in_is_left_alone() {
        let Some(app) = OlderGo::new(
            "package main\n\nimport _ \"sdk.encore.dev/v2/secrets\"\n\nfunc main() {}\n",
            "1.22",
        ) else {
            return;
        };
        let work = "go 1.21\n\nuse ./lib\n";
        std::fs::write(app.root.join("app/go.work"), work).unwrap();
        assert_eq!(app.align().unwrap().changes.len(), 1);
        assert_eq!(app.read("go.work"), work);
    }

    /// What tidy can't resolve of the SDK it removes the SDK over.
    #[test]
    fn a_module_tidy_would_remove_the_sdk_from_is_an_error_and_left_as_it_was() {
        let Some(app) = OlderGo::new(
            "package main\n\nimport _ \"sdk.encore.dev/v2/removed\"\n\nfunc main() {}\n",
            "1.22",
        ) else {
            return;
        };
        let (go_mod, go_work) = (app.read("orders/go.mod"), app.read("go.work"));
        let err = app.align().unwrap_err().to_string();
        assert!(err.contains("sdk.encore.dev/v2/removed"), "{err}");
        assert_eq!(app.read("orders/go.mod"), go_mod);
        assert_eq!(app.read("go.work"), go_work);
        assert!(!app.root.join("app/orders/go.sum").exists());
    }

    #[test]
    fn a_module_moved_to_an_sdk_of_a_go_there_is_not_is_an_error_saying_so() {
        let main = "package main\n\nimport _ \"sdk.encore.dev/v2/secrets\"\n\nfunc main() {}\n";
        let Some(app) = OlderGo::new(main, "1.999.0") else {
            return;
        };
        let (go_mod, go_work) = (app.read("orders/go.mod"), app.read("go.work"));
        let err = app.align().unwrap_err().to_string();
        assert!(err.contains("requires go >= 1.999.0"), "{err}");
        assert_eq!(app.read("orders/go.mod"), go_mod);
        assert_eq!(app.read("go.work"), go_work);
    }

    /// A requirement nothing imports is tidy's to remove.
    #[test]
    fn an_sdk_nothing_imports_may_go() {
        let Some(app) = OlderGo::new("package main\n\nfunc main() {}\n", "1.22") else {
            return;
        };
        app.align().unwrap();
        let go_mod = app.read("orders/go.mod");
        assert!(
            required_versions(&go_mod, INFRA_SDK_MODULE).is_empty(),
            "{go_mod}"
        );
    }

    /// A module just written from a service template, which requires the SDK
    /// at the placeholder `v2.0.0` and has no `go.sum`, is moved to the
    /// release and completed, so plain `go` commands work in it.
    #[test]
    fn a_template_module_is_completed_on_the_release() {
        let Some(app) = OlderGo::new(
            "package main\n\nimport _ \"sdk.encore.dev/v2/secrets\"\n\nfunc main() {}\n",
            "1.21",
        ) else {
            return;
        };
        let orders = app.root.join("app/orders");
        std::fs::write(
            orders.join("go.mod"),
            "module example.com/orders\n\ngo 1.21\n\nrequire sdk.encore.dev/v2 v2.0.0\n",
        )
        .unwrap();
        let released = SdkTarget::Released {
            version: "2.0.0-beta.14".into(),
        };
        complete(&orders, &app.root.join("app"), &released, Some(&app.env)).unwrap();
        let go_mod = app.read("orders/go.mod");
        assert_eq!(
            required_versions(&go_mod, INFRA_SDK_MODULE),
            ["v2.0.0-beta.14"],
            "{go_mod}"
        );
        let go_sum = app.read("orders/go.sum");
        assert!(
            go_sum.contains("sdk.encore.dev/v2 v2.0.0-beta.14 h1:"),
            "{go_sum}"
        );
        Go {
            env: Some(&app.env),
        }
        .run(&orders, &["vet", "./..."])
        .unwrap();
    }

    #[test]
    fn tidys_progress_is_no_error_about_a_module() {
        let said = "go: downloading sdk.encore.dev/v2 v2.0.0-beta.17\n\
                    go: finding module for package sdk.encore.dev/v2/x\n\
                    go: example.com/a imports\n\
                    \tsdk.encore.dev/v2/secrets: sdk.encore.dev/v2@v2.0.0-beta.17 requires go >= 1.27.4\n\
                    go: example.com/a imports\n\
                    \texample.com/lib: cannot find module providing package example.com/lib\n";
        let errors = errors_about(INFRA_SDK_MODULE, said);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("requires go >= 1.27.4"));
        assert!(errors_about(API_FRAMEWORK_MODULE, said).is_empty());
    }

    /// Moves a module of an older Go to v2.0.0-beta.17, whose SDK needs Go
    /// 1.27.4, against the real module proxy, as `GOTOOLCHAIN=auto` allows
    /// on a machine with an older Go too. Needs the network and a C toolchain:
    /// `cargo test -p encore-cli a_module_on_an_older_go -- --ignored`.
    #[test]
    #[ignore]
    fn a_module_on_an_older_go_moves_to_a_release_with_its_go_work() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let app = root.join("orders");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::create_dir_all(root.join("lib")).unwrap();
        std::fs::write(
            app.join("go.mod"),
            "module example.com/orders\n\ngo 1.25.0\n\nrequire sdk.encore.dev/v2 v2.0.0-beta.15\n",
        )
        .unwrap();
        std::fs::write(
            app.join("main.go"),
            "package main\n\nimport (\n\t_ \"example.com/lib\"\n\
             \t_ \"sdk.encore.dev/v2/secrets\"\n)\n\nfunc main() {}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("lib/go.mod"),
            "module example.com/lib\n\ngo 1.25.0\n",
        )
        .unwrap();
        std::fs::write(root.join("lib/lib.go"), "package lib\n").unwrap();
        std::fs::write(
            root.join("go.work"),
            "go 1.25.0\n\nuse (\n\t./orders\n\t./lib\n)\n",
        )
        .unwrap();
        let mut env: BTreeMap<String, String> = std::env::vars().collect();
        env.remove("GOWORK");
        env.insert("GOTOOLCHAIN".into(), "auto".into());
        let released = SdkTarget::Released {
            version: "2.0.0-beta.17".into(),
        };
        align(&app, &root, &released, Some(&env)).unwrap();
        let go_mod = std::fs::read_to_string(app.join("go.mod")).unwrap();
        assert!(
            go_mod.contains("sdk.encore.dev/v2 v2.0.0-beta.17"),
            "{go_mod}"
        );
        assert!(go_mod.contains("go 1.27.4"), "{go_mod}");
        let go_work = std::fs::read_to_string(root.join("go.work")).unwrap();
        assert!(go_work.contains("go 1.27.4"), "{go_work}");
        let build = Command::new("go")
            .args(["build", "-o", "app", "."])
            .current_dir(&app)
            .env_clear()
            .envs(&env)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&build.stderr);
        assert!(build.status.success(), "{stderr}");
    }

    fn walk_zips(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let Ok(entries) = std::fs::read_dir(dir) else {
            return out;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                out.extend(walk_zips(&path));
            } else if path.extension().is_some_and(|e| e == "zip") {
                out.push(path);
            }
        }
        out
    }
}
