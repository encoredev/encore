//! Installing the packages of JavaScript services. A build installs those of
//! the services it builds before it builds them (build ADR 0002): a framework
//! service's entry is written into `node_modules`, and a bundle keeps packages
//! there. A CI host installs them the same way on every build, so a build
//! from a fresh checkout works. `encore run`, `test` and `build` install them
//! again when they have made a service depend on this Encore's SDK
//! ([`crate::sdk_deps`]), without the lockfile, which no longer matches: a
//! build as it installs the others. `encore run` and `test` also install
//! those of the services and frontends they start or test that have none
//! installed ([`Install::installed`]), so that a fresh checkout runs and
//! tests too.
//!
//! A service names its command in `build.install`, run in its directory, or
//! leaves it empty to install nothing. Otherwise the build picks one: the
//! package manager `package.json` names in `packageManager`, else the one
//! whose lockfile is there, else npm, installing from the lockfile when there
//! is one. A package that is a member of a workspace is installed from the
//! workspace's root, filtered to the members being built. Services that share
//! a package or a workspace share one install.
//!
//! None of it reaches outside the project: a service's package is searched
//! for only up to the app's root, and a workspace above the app only within
//! the Git or jj repository the app is in. An app in no repository uses
//! nothing above its root, so a build never installs, or runs the scripts of,
//! some other project the app happens to sit in. A package manager looks for
//! a workspace above where it runs by itself, though: when one beyond that
//! boundary has the install's directory as a member, npm and pnpm are told
//! to ignore it, and Bun and Yarn, which can't be, are not run.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use globset::{Glob, GlobSet, GlobSetBuilder};

use crate::daemon::js::{self, JsTool};

/// One install to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Install {
    /// Where it runs.
    pub dir: PathBuf,
    /// The command, its program first.
    pub cmd: Vec<String>,
    /// The services it installs the packages of.
    pub services: Vec<String>,
    /// Whether it is a command a service names, rather than one the build
    /// picks.
    pub named: bool,
}

impl Install {
    /// Whether the packages it installs for the app at `app_root` have been
    /// installed: there is a `node_modules`, or the `.pnp.cjs` Yarn writes in
    /// its place, where they go. That is `dir` for an install the build
    /// picks. A command a service names may put them anywhere Node looks for
    /// them from `dir` up to the package it is in, or up to the root of the
    /// workspace that package is a member of; not in a package above that,
    /// such as a repository's own tooling. It says nothing of whether they
    /// are the ones a `package.json` asks for.
    pub(crate) fn installed(&self, app_root: &Path) -> bool {
        let has = |dir: &Path| dir.join("node_modules").is_dir() || dir.join(".pnp.cjs").is_file();
        if !self.named {
            return has(&self.dir);
        }
        let Some(package) = package_dir(&self.dir, app_root) else {
            return has(&self.dir);
        };
        let boundary = repository_root(app_root).unwrap_or(app_root);
        let top = workspace_root(&package, boundary).unwrap_or(package);
        self.dir
            .ancestors()
            .take_while(|dir| dir.starts_with(&top))
            .any(has)
    }
}

/// A service whose packages a build installs.
pub(crate) struct Service<'a> {
    pub name: &'a str,
    /// Its directory.
    pub root_dir: &'a Path,
    /// What its `build.install` says.
    pub install: &'a encore_parser::ir::JsInstall,
    /// Whether its `package.json` was just rewritten, so that its lockfile
    /// no longer matches it and is installed again rather than from.
    pub stale: bool,
}

/// What `build` says of how to install a service's packages: its
/// `build.install` for a TypeScript or script build, else nothing, which
/// leaves the build to choose.
pub(crate) fn configured(build: &encore_parser::ir::BuildConfig) -> &encore_parser::ir::JsInstall {
    static CHOSEN: encore_parser::ir::JsInstall = None;
    match build {
        encore_parser::ir::BuildConfig::TypeScript(ts) => &ts.install,
        encore_parser::ir::BuildConfig::Script(script) => &script.install,
        _ => &CHOSEN,
    }
}

/// The packages of `svc` a build installs: a TypeScript or script build's.
pub(crate) fn of_service(svc: &encore_parser::ir::Service) -> Option<Service<'_>> {
    use encore_parser::ir::BuildConfig;
    matches!(
        svc.build,
        BuildConfig::TypeScript(_) | BuildConfig::Script(_)
    )
    .then(|| Service {
        name: &svc.name,
        root_dir: Path::new(&svc.root_dir),
        install: configured(&svc.build),
        stale: false,
    })
}

/// The packages of frontend `fe` a build installs: a TypeScript one's, or a
/// script build's.
pub(crate) fn of_frontend(fe: &encore_parser::ir::Frontend) -> Option<Service<'_>> {
    let installs = fe.lang == encore_parser::ir::ServiceLang::TypeScript
        || matches!(fe.build, encore_parser::ir::BuildConfig::Script(_));
    installs.then(|| Service {
        name: &fe.name,
        root_dir: Path::new(&fe.root_dir),
        install: configured(&fe.build),
        stale: false,
    })
}

/// An install the build won't run, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Refused {
    pub services: Vec<String>,
    pub why: String,
}

/// The installs that put the packages in place of `services`, of the app at
/// `app_root`: one per package or workspace they share, and one per command
/// a service names. Refused when one would install a workspace outside the
/// app's repository.
pub(crate) fn plan(app_root: &Path, services: &[Service<'_>]) -> Result<Vec<Install>, Refused> {
    // How far up a workspace may be: the repository's root, else the app's.
    let boundary = repository_root(app_root).unwrap_or(app_root);
    // The installs the build picks, by the directory they run in.
    let mut roots: BTreeMap<PathBuf, Root> = BTreeMap::new();
    // The ones services name, by directory and command.
    let mut named: BTreeMap<(PathBuf, Vec<String>), Vec<String>> = BTreeMap::new();
    for svc in services {
        match svc.install {
            Some(cmd) if cmd.is_empty() => {}
            Some(cmd) => named
                .entry((svc.root_dir.to_path_buf(), cmd.clone()))
                .or_default()
                .push(svc.name.to_string()),
            None => {
                // No package, no packages.
                let Some(package) = package_dir(svc.root_dir, app_root) else {
                    continue;
                };
                let (dir, member) = match workspace_root(&package, boundary) {
                    Some(root) if root != package => (root, package_name(&package)),
                    _ => (package, None),
                };
                let root = roots.entry(dir).or_default();
                root.services.push(svc.name.to_string());
                root.stale |= svc.stale;
                match member {
                    Some(name) => {
                        root.members.insert(name);
                    }
                    // The package itself, or a member it can't name: all of it.
                    None => root.whole = true,
                }
            }
        }
    }
    let mut installs = Vec::new();
    for (dir, root) in roots {
        let members = if root.whole {
            BTreeSet::new()
        } else {
            root.members
        };
        let outer = enclosing_workspace(&dir, boundary);
        let cmd = command(&dir, &members, root.stale, outer.is_some()).map_err(|tool| Refused {
            why: format!(
                "{} would install the workspace at {}, which includes {} as a member but is \
                 outside the app's repository; specify the install command in \
                 \"build\".install",
                tool.program(),
                outer.as_deref().unwrap_or(&dir).display(),
                dir.display(),
            ),
            services: root.services.clone(),
        })?;
        installs.push(Install {
            cmd,
            dir,
            services: root.services,
            named: false,
        });
    }
    installs.extend(named.into_iter().map(|((dir, cmd), services)| Install {
        dir,
        cmd,
        services,
        named: true,
    }));
    Ok(installs)
}

/// What the services installing from one directory need of it.
#[derive(Default)]
struct Root {
    /// The workspace members to install, by package name.
    members: BTreeSet<String>,
    /// Whether to install all of it instead.
    whole: bool,
    /// Whether a package of it was just rewritten (see [`Service::stale`]).
    stale: bool,
    services: Vec<String>,
}

/// The command installing the packages of the package or workspace in `dir`,
/// only `members`' when they are named, from its lockfile unless that is
/// `stale`. When a workspace beyond the app's repository has `dir` as a
/// member (`outer`), one that keeps to `dir`, or the package manager when it
/// has none.
fn command(
    dir: &Path,
    members: &BTreeSet<String>,
    stale: bool,
    outer: bool,
) -> Result<Vec<String>, JsTool> {
    let tool = JsTool::detect(dir);
    // Only npm and pnpm can be kept from a workspace above them, and then
    // not while installing members of one of their own.
    if outer && (!members.is_empty() || !matches!(tool, JsTool::Npm | JsTool::Pnpm)) {
        return Err(tool);
    }
    let locked = !stale && has_lockfile(dir, tool);
    let mut cmd = vec![tool.program().to_string()];
    let mut push = |args: &[&str]| cmd.extend(args.iter().map(|a| a.to_string()));
    match tool {
        JsTool::Npm => {
            push(&[if locked { "ci" } else { "install" }]);
            if outer {
                push(&["--no-workspaces"]);
            }
            for member in members {
                push(&["--workspace", member]);
            }
        }
        JsTool::Pnpm => {
            push(&["install"]);
            if locked {
                push(&["--frozen-lockfile"]);
            }
            if outer {
                push(&["--ignore-workspace"]);
            }
            // With the workspace packages it depends on.
            for member in members {
                push(&["--filter", &format!("{member}...")]);
            }
        }
        JsTool::Bun => {
            push(&["install"]);
            if locked {
                push(&["--frozen-lockfile"]);
            }
            for member in members {
                push(&["--filter", member]);
            }
        }
        JsTool::Yarn if yarn_berry(dir) => {
            if members.is_empty() {
                push(&["install"]);
                if locked {
                    push(&["--immutable"]);
                }
            } else {
                push(&["workspaces", "focus"]);
                for member in members {
                    push(&[member]);
                }
            }
        }
        // Yarn 1 can't install part of a workspace.
        JsTool::Yarn => {
            push(&["install"]);
            if locked {
                push(&["--frozen-lockfile"]);
            }
        }
    }
    Ok(cmd)
}

/// Whether `dir` has `tool`'s lockfile.
fn has_lockfile(dir: &Path, tool: JsTool) -> bool {
    let names: &[&str] = match tool {
        JsTool::Npm => &["package-lock.json", "npm-shrinkwrap.json"],
        JsTool::Pnpm => &["pnpm-lock.yaml"],
        JsTool::Yarn => &["yarn.lock"],
        JsTool::Bun => &["bun.lock", "bun.lockb"],
    };
    names.iter().any(|name| dir.join(name).is_file())
}

/// Whether the Yarn of the package in `dir` is Yarn 2 or later: what
/// `packageManager` names, else what its configuration and lockfile are for.
fn yarn_berry(dir: &Path) -> bool {
    if let Some((name, version)) = js::package_manager(dir)
        && name == "yarn"
    {
        return !version.starts_with("1.") && version != "1";
    }
    dir.join(".yarnrc.yml").is_file()
        || std::fs::read_to_string(dir.join("yarn.lock"))
            .is_ok_and(|lock| lock.contains("__metadata:"))
}

/// The directory of the package the code in `dir` is in: the nearest one at
/// or above it with a `package.json`, within the app at `app_root`.
fn package_dir(dir: &Path, app_root: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .take_while(|d| d.starts_with(app_root))
        .find(|d| d.join("package.json").is_file())
        .map(Path::to_path_buf)
}

/// The root of the workspace `package` is in: itself if it declares one, else
/// the nearest directory above it, up to `boundary`, whose workspace has it
/// as a member.
fn workspace_root(package: &Path, boundary: &Path) -> Option<PathBuf> {
    package
        .ancestors()
        .take_while(|d| d.starts_with(boundary))
        .find(|dir| match workspace_patterns(dir) {
            None => false,
            Some(_) if *dir == package => true,
            Some(patterns) => package
                .strip_prefix(dir)
                .ok()
                .and_then(|rel| rel.to_str())
                .is_some_and(|rel| is_member(&patterns, &rel.replace('\\', "/"))),
        })
        .map(Path::to_path_buf)
}

/// The workspace beyond `boundary` that has `dir` as a member, if there is
/// one: the nearest above it a package manager run in `dir` would find and
/// install instead.
fn enclosing_workspace(dir: &Path, boundary: &Path) -> Option<PathBuf> {
    boundary
        .ancestors()
        .skip(1)
        .find(|root| {
            workspace_patterns(root).is_some_and(|patterns| {
                dir.strip_prefix(root)
                    .ok()
                    .and_then(|rel| rel.to_str())
                    .is_some_and(|rel| is_member(&patterns, &rel.replace('\\', "/")))
            })
        })
        .map(Path::to_path_buf)
}

/// The root of the Git or jj repository `dir` is in: the nearest directory
/// at or above it holding `.git` (a directory, or a worktree's file) or
/// `.jj`.
fn repository_root(dir: &Path) -> Option<&Path> {
    dir.ancestors()
        .find(|d| d.join(".git").exists() || d.join(".jj").exists())
}

/// The member patterns of the workspace `dir` is the root of, if it is one:
/// `pnpm-workspace.yaml`'s `packages` (which pnpm reads instead of
/// `package.json`), else `package.json`'s `workspaces`, a list or an object
/// with one in `packages`.
fn workspace_patterns(dir: &Path) -> Option<Vec<String>> {
    let strings = |list: &[serde_json::Value]| {
        list.iter()
            .filter_map(|p| p.as_str().map(str::to_string))
            .collect::<Vec<_>>()
    };
    if let Ok(text) = std::fs::read_to_string(dir.join("pnpm-workspace.yaml")) {
        let config: serde_yaml_ng::Value = serde_yaml_ng::from_str(&text).ok()?;
        let packages = config.get("packages")?.as_sequence()?;
        return Some(
            packages
                .iter()
                .filter_map(|p| p.as_str().map(str::to_string))
                .collect(),
        );
    }
    let workspaces = js::read_package_json(dir)?.get("workspaces")?.clone();
    match workspaces {
        serde_json::Value::Array(list) => Some(strings(&list)),
        serde_json::Value::Object(obj) => Some(strings(obj.get("packages")?.as_array()?)),
        _ => None,
    }
}

/// Whether the package at `rel`, relative to a workspace's root, is a member
/// of it by its `patterns`: matched by one, and by no `!` exclusion.
fn is_member(patterns: &[String], rel: &str) -> bool {
    let set = |negated: bool| -> GlobSet {
        let mut set = GlobSetBuilder::new();
        for pattern in patterns {
            let (is_negated, pattern) = match pattern.strip_prefix('!') {
                Some(rest) => (true, rest),
                None => (false, pattern.as_str()),
            };
            if is_negated != negated {
                continue;
            }
            let pattern = pattern.trim_start_matches("./").trim_end_matches('/');
            if let Ok(glob) = Glob::new(pattern) {
                set.add(glob);
            }
        }
        set.build().unwrap_or_else(|_| GlobSet::empty())
    };
    set(false).is_match(rel) && !set(true).is_match(rel)
}

/// The `name` of the package in `dir`.
fn package_name(dir: &Path) -> Option<String> {
    js::read_package_json(dir)?
        .get("name")?
        .as_str()
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::fs;

    /// A repository in a temporary directory, with `files` in it.
    fn repo(files: &[(&str, &str)]) -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join(".git")).unwrap();
        for (path, contents) in files {
            let path = tmp.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }
        tmp
    }

    /// The installs of the services at `dirs` in `repo`, chosen by the build,
    /// where the app is `repo`.
    fn installs(repo: &Path, dirs: &[&str]) -> Vec<(String, Vec<String>, Vec<String>)> {
        installs_of(repo, repo, dirs)
    }

    /// The installs of the services at `dirs` in the app at `app`, a
    /// directory in `repo`, with their directories relative to `repo`.
    fn installs_of(
        repo: &Path,
        app: &Path,
        dirs: &[&str],
    ) -> Vec<(String, Vec<String>, Vec<String>)> {
        let paths: Vec<PathBuf> = dirs.iter().map(|d| app.join(d)).collect();
        let services: Vec<Service<'_>> = dirs
            .iter()
            .zip(&paths)
            .map(|(name, root_dir)| Service {
                name,
                root_dir,
                install: &None,
                stale: false,
            })
            .collect();
        plan(app, &services)
            .unwrap()
            .into_iter()
            .map(|install| {
                let dir = install.dir.strip_prefix(repo).unwrap();
                (
                    dir.to_string_lossy().into_owned(),
                    install.cmd,
                    install.services,
                )
            })
            .collect()
    }

    fn strings(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn services_sharing_the_apps_package_share_its_install() {
        let repo = repo(&[
            ("package.json", r#"{ "name": "app" }"#),
            ("bun.lock", "{}"),
            ("todos/encore.service.json", "{}"),
            ("notifier/encore.service.json", "{}"),
        ]);
        assert_eq!(
            installs(repo.path(), &["todos", "notifier"]),
            [(
                String::new(),
                strings(&["bun", "install", "--frozen-lockfile"]),
                strings(&["todos", "notifier"])
            )]
        );
    }

    #[test]
    fn the_package_manager_is_the_one_package_json_names() {
        let repo = repo(&[
            ("web/package.json", r#"{ "packageManager": "pnpm@9.1.0" }"#),
            ("web/package-lock.json", "{}"),
        ]);
        // Not npm's lockfile's, and with none of its own it has nothing to
        // install from.
        assert_eq!(
            installs(repo.path(), &["web"])[0].1,
            [if cfg!(windows) { "pnpm.cmd" } else { "pnpm" }, "install"]
        );
    }

    #[test]
    fn npm_installs_from_its_lockfile_when_there_is_one() {
        let npm = if cfg!(windows) { "npm.cmd" } else { "npm" };
        let repo = repo(&[("web/package.json", "{}")]);
        assert_eq!(installs(repo.path(), &["web"])[0].1, [npm, "install"]);
        fs::write(repo.path().join("web/package-lock.json"), "{}").unwrap();
        assert_eq!(installs(repo.path(), &["web"])[0].1, [npm, "ci"]);
    }

    #[test]
    fn a_workspace_member_is_installed_alone_from_the_workspace_root() {
        let files = |manager: &str, lock: (&str, &str)| {
            vec![
                (
                    "package.json".to_string(),
                    format!(
                        r#"{{ "private": true, "packageManager": "{manager}",
                            "workspaces": ["apps/*", "!apps/legacy"] }}"#
                    ),
                ),
                (lock.0.to_string(), lock.1.to_string()),
                (
                    "apps/api/package.json".into(),
                    r#"{ "name": "api" }"#.into(),
                ),
                (
                    "apps/web/package.json".into(),
                    r#"{ "name": "web" }"#.into(),
                ),
                ("apps/api/users/encore.service.json".into(), "{}".into()),
            ]
        };
        let case = |manager: &str, lock: (&str, &str), dirs: &[&str]| {
            let files = files(manager, lock);
            let files: Vec<(&str, &str)> = files
                .iter()
                .map(|(p, c)| (p.as_str(), c.as_str()))
                .collect();
            let repo = repo(&files);
            let mut installs = installs(repo.path(), dirs);
            assert_eq!(installs.len(), 1, "{installs:?}");
            let (dir, mut cmd, _) = installs.remove(0);
            assert_eq!(dir, "");
            cmd.remove(0);
            cmd
        };

        // The service's package is the nearest above it.
        assert_eq!(
            case("bun@1.2.0", ("bun.lock", "{}"), &["apps/api/users"]),
            ["install", "--frozen-lockfile", "--filter", "api"]
        );
        // Members built together are installed together.
        assert_eq!(
            case(
                "pnpm@9.1.0",
                ("pnpm-lock.yaml", ""),
                &["apps/api/users", "apps/web"]
            ),
            [
                "install",
                "--frozen-lockfile",
                "--filter",
                "api...",
                "--filter",
                "web..."
            ]
        );
        assert_eq!(
            case("npm@10.0.0", ("package-lock.json", "{}"), &["apps/api"]),
            ["ci", "--workspace", "api"]
        );
        assert_eq!(
            case("yarn@4.5.0", ("yarn.lock", "__metadata:\n"), &["apps/api"]),
            ["workspaces", "focus", "api"]
        );
        // Yarn 1 can't install part of a workspace.
        assert_eq!(
            case("yarn@1.22.22", ("yarn.lock", ""), &["apps/api"]),
            ["install", "--frozen-lockfile"]
        );
    }

    #[test]
    fn a_package_the_workspace_excludes_is_installed_on_its_own() {
        let repo = repo(&[
            (
                "package.json",
                r#"{ "workspaces": ["apps/*", "!apps/legacy"] }"#,
            ),
            ("apps/legacy/package.json", r#"{ "name": "legacy" }"#),
        ]);
        let installs = installs(repo.path(), &["apps/legacy"]);
        assert_eq!(installs[0].0, "apps/legacy");
        assert!(!installs[0].1.contains(&"--workspace".to_string()));
    }

    #[test]
    fn pnpm_workspaces_are_what_pnpm_workspace_yaml_lists() {
        let repo = repo(&[
            ("package.json", r#"{ "packageManager": "pnpm@9.1.0" }"#),
            ("pnpm-workspace.yaml", "packages:\n  - 'services/**'\n"),
            ("services/backend/api/package.json", r#"{ "name": "api" }"#),
        ]);
        let installs = installs(repo.path(), &["services/backend/api"]);
        assert_eq!(installs[0].0, "");
        assert_eq!(installs[0].1[1..], ["install", "--filter", "api..."]);
    }

    #[test]
    fn a_workspace_beyond_the_repository_is_not_the_apps() {
        let outer = tempfile::tempdir().unwrap();
        fs::write(
            outer.path().join("package.json"),
            r#"{ "workspaces": ["**"] }"#,
        )
        .unwrap();
        let app = outer.path().join("app");
        fs::create_dir_all(app.join(".git")).unwrap();
        fs::write(app.join("package.json"), r#"{ "name": "app" }"#).unwrap();
        assert_eq!(installs(&app, &[""])[0].0, "");
    }

    #[test]
    fn a_service_names_its_own_install_or_none() {
        let repo = repo(&[("package.json", "{}")]);
        let root = repo.path().to_path_buf();
        let cmd = strings(&["pnpm", "install", "--filter", "web..."]);
        let custom = Some(cmd.clone());
        let none = Some(Vec::new());
        let installs = plan(
            &root,
            &[
                Service {
                    name: "web",
                    root_dir: &root,
                    install: &custom,
                    stale: false,
                },
                Service {
                    name: "api",
                    root_dir: &root,
                    install: &none,
                    stale: false,
                },
            ],
        )
        .unwrap();
        assert_eq!(
            installs,
            [Install {
                dir: root.clone(),
                cmd,
                services: strings(&["web"]),
                named: true,
            }]
        );
    }

    #[test]
    fn a_named_install_is_installed_in_its_package_or_workspace() {
        // A service with a package of its own, in an app in a repository
        // whose root is a package too.
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        let app = repo.join("app");
        let users = app.join("users");
        fs::create_dir_all(&users).unwrap();
        fs::write(users.join("package.json"), r#"{ "name": "users" }"#).unwrap();
        let root_package = |workspaces: &str| {
            fs::write(
                repo.join("package.json"),
                format!(r#"{{ "name": "repo"{workspaces} }}"#),
            )
            .unwrap()
        };
        root_package("");
        let install = |named| Install {
            dir: users.clone(),
            cmd: vec!["make".to_string(), "deps".to_string()],
            services: strings(&["users"]),
            named,
        };
        assert!(!install(true).installed(&app));

        // The root's packages are its own tooling's, not the service's.
        fs::create_dir(repo.join("node_modules")).unwrap();
        assert!(!install(true).installed(&app));
        // Unless the service's package is a member of its workspace, whose
        // packages are installed there.
        root_package(r#", "workspaces": ["app/*"]"#);
        assert!(install(true).installed(&app));

        // One the build picks installs in its own directory, and only that
        // says it has.
        assert!(!install(false).installed(&app));
        fs::create_dir(users.join("node_modules")).unwrap();
        assert!(install(false).installed(&app));
    }

    #[test]
    fn an_app_in_a_workspace_installs_from_the_workspaces_root() {
        let repo = repo(&[
            ("package.json", r#"{ "packageManager": "pnpm@9.1.0" }"#),
            ("pnpm-workspace.yaml", "packages:\n  - apps/*\n"),
            ("pnpm-lock.yaml", ""),
            ("apps/backend/encore.app.json", "{}"),
            ("apps/backend/package.json", r#"{ "name": "backend" }"#),
        ]);
        let app = repo.path().join("apps/backend");
        let installs = installs_of(repo.path(), &app, &["hello"]);
        assert_eq!(installs[0].0, "");
        assert_eq!(
            installs[0].1[1..],
            ["install", "--frozen-lockfile", "--filter", "backend..."]
        );
    }

    #[test]
    fn a_service_s_package_is_never_above_its_app() {
        // The repository's package.json is not the app's.
        let repo = repo(&[
            ("package.json", r#"{ "name": "tooling" }"#),
            ("backend/encore.app.json", "{}"),
            ("backend/web/index.ts", ""),
        ]);
        let app = repo.path().join("backend");
        assert!(installs_of(repo.path(), &app, &["web"]).is_empty());
    }

    #[test]
    fn an_app_in_no_repository_uses_nothing_above_its_root() {
        let outer = tempfile::tempdir().unwrap();
        fs::write(
            outer.path().join("package.json"),
            r#"{ "workspaces": ["**"] }"#,
        )
        .unwrap();
        let app = outer.path().join("app");
        fs::create_dir_all(app.join("web")).unwrap();
        // No package of its own: nothing to install, not the outer project.
        assert!(installs_of(outer.path(), &app, &["web"]).is_empty());
        // Its own package is installed alone, with npm told to ignore the
        // outer workspace it would otherwise find and install.
        fs::write(app.join("package.json"), r#"{ "name": "app" }"#).unwrap();
        let installs = installs_of(outer.path(), &app, &["web"]);
        assert_eq!(installs[0].0, "app");
        assert_eq!(installs[0].1[1..], ["install", "--no-workspaces"]);

        // As is pnpm, of one pnpm-workspace.yaml lists.
        fs::write(
            outer.path().join("pnpm-workspace.yaml"),
            "packages:\n  - '**'\n",
        )
        .unwrap();
        fs::write(
            app.join("package.json"),
            r#"{ "name": "app", "packageManager": "pnpm@9.1.0" }"#,
        )
        .unwrap();
        let installs = installs_of(outer.path(), &app, &["web"]);
        assert_eq!(installs[0].1[1..], ["install", "--ignore-workspace"]);

        // Bun and Yarn can't be, so they aren't run.
        for manager in ["bun@1.2.0", "yarn@4.5.0", "yarn@1.22.22"] {
            fs::write(
                app.join("package.json"),
                format!(r#"{{ "name": "app", "packageManager": "{manager}" }}"#),
            )
            .unwrap();
            let web = app.join("web");
            let refused = plan(
                &app,
                &[Service {
                    name: "web",
                    root_dir: &web,
                    install: &None,
                    stale: false,
                }],
            )
            .unwrap_err();
            assert_eq!(refused.services, ["web"]);
            assert!(refused.why.contains("\"build\".install"), "{}", refused.why);
        }
    }

    #[test]
    fn a_workspace_that_does_not_have_the_app_is_no_concern() {
        let outer = tempfile::tempdir().unwrap();
        fs::write(
            outer.path().join("package.json"),
            r#"{ "workspaces": ["packages/*"] }"#,
        )
        .unwrap();
        let app = outer.path().join("app");
        fs::create_dir_all(&app).unwrap();
        fs::write(
            app.join("package.json"),
            r#"{ "name": "app", "packageManager": "bun@1.2.0" }"#,
        )
        .unwrap();
        let installs = installs_of(outer.path(), &app, &[""]);
        assert_eq!(installs[0].1[1..], ["install"]);
    }

    #[test]
    fn a_jj_repository_bounds_it_too() {
        // A workspace beyond the jj repository lists the app, which is not
        // installed as its member, and npm is kept from it.
        let outer = tempfile::tempdir().unwrap();
        fs::write(
            outer.path().join("package.json"),
            r#"{ "workspaces": ["repo/apps/*"] }"#,
        )
        .unwrap();
        let repo = outer.path().join("repo");
        fs::create_dir_all(repo.join(".jj")).unwrap();
        fs::create_dir_all(repo.join("apps/backend")).unwrap();
        fs::write(
            repo.join("apps/backend/package.json"),
            r#"{ "name": "backend" }"#,
        )
        .unwrap();
        let app = repo.join("apps/backend");
        let installs = installs_of(outer.path(), &app, &[""]);
        assert_eq!(
            installs[0].0,
            Path::new("repo").join("apps/backend").to_string_lossy()
        );
        assert_eq!(installs[0].1[1..], ["install", "--no-workspaces"]);
    }

    #[test]
    fn a_rewritten_package_is_installed_again_not_from_its_lockfile() {
        let repo = repo(&[
            ("package.json", r#"{ "packageManager": "pnpm@9.1.0" }"#),
            ("pnpm-workspace.yaml", "packages:\n  - apps/*\n"),
            ("pnpm-lock.yaml", ""),
            ("apps/api/package.json", r#"{ "name": "api" }"#),
            ("apps/web/package.json", r#"{ "name": "web" }"#),
        ]);
        let (api, web) = (repo.path().join("apps/api"), repo.path().join("apps/web"));
        let plan_with = |api_stale: bool| {
            plan(
                repo.path(),
                &[
                    Service {
                        name: "api",
                        root_dir: &api,
                        install: &None,
                        stale: api_stale,
                    },
                    Service {
                        name: "web",
                        root_dir: &web,
                        install: &None,
                        stale: false,
                    },
                ],
            )
            .unwrap()
        };
        // Still filtered to the members, but not frozen once one is rewritten.
        assert_eq!(
            plan_with(true)[0].cmd[1..],
            ["install", "--filter", "api...", "--filter", "web..."]
        );
        assert_eq!(plan_with(false)[0].cmd[2], "--frozen-lockfile");
    }

    #[test]
    fn a_service_without_a_package_installs_nothing() {
        let repo = repo(&[("web/index.ts", "")]);
        assert!(installs(repo.path(), &["web"]).is_empty());
    }
}
