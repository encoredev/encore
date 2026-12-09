//! What a checkout of an app is called, and where its local infrastructure
//! is kept.
//!
//! Local infrastructure is keyed by `(app, infra namespace)`. Which app a
//! checkout is, and what it is named, is for the daemon's app registry to say
//! (see [`app_registry`](crate::daemon::app_registry)); this module is what
//! the registry learns from version control, and the cluster ids that follow
//! from its answer.
//!
//! Version control names a checkout, so that different worktrees/workspaces
//! of the same app get isolated infrastructure automatically:
//!
//! 1. a Jujutsu workspace (`.jj`) → the current workspace name,
//! 2. a Git worktree (`.git`) → the linked worktree's name,
//! 3. otherwise [`Manifest::DEFAULT_INFRA_NAMESPACE`].
//!
//! The primary checkout (jj's `default` workspace, a git main worktree, or no
//! VCS at all) is `default`. A checkout's infra namespace is its name unless
//! the workspace manifest sets `infra_namespace`.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

use encore_lib::manifest::Manifest;

use crate::daemon::infra::postgres::{ClusterId, ClusterType};

/// A stable, human-readable app name derived from the application directory.
/// Used as the runtime config environment name and as the infra app id fallback
/// for an unlinked app (one with no Encore Cloud app id).
pub fn app_dir_name(app_root: &Path) -> String {
    app_root
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("app")
        .to_string()
}

/// The collapsed app id (the Go CLI's `PlatformOrLocalID`): the Encore Cloud app
/// id when the app is linked, else the directory name. Single-sources the id used
/// both as the infra app id and as the management DB's `app_id`.
pub fn infra_app_id(app_root: &Path, manifest: &Manifest) -> String {
    if manifest.app.app_id.is_empty() {
        app_dir_name(app_root)
    } else {
        manifest.app.app_id.clone()
    }
}

/// The name of the worktree for the main git worktree, the default jj workspace,
/// or a non-VCS checkout. Matches [`Manifest::DEFAULT_INFRA_NAMESPACE`], so the
/// default worktree maps to the default namespace.
pub const DEFAULT_WORKTREE: &str = Manifest::DEFAULT_INFRA_NAMESPACE;

/// The version-control system backing an app's worktree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vcs {
    Git,
    Jj,
    None,
}

impl Vcs {
    /// The stable string stored in the management DB's `workspace.vcs` column.
    pub fn as_str(&self) -> &'static str {
        match self {
            Vcs::Git => "git",
            Vcs::Jj => "jj",
            Vcs::None => "none",
        }
    }
}

/// A description of the VCS worktree/workspace an app is checked out in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeInfo {
    /// The worktree/workspace name. `"default"` for the main git worktree, the
    /// default jj workspace, or a non-VCS directory.
    pub name: String,
    /// The backing VCS.
    pub vcs: Vcs,
}

/// Resolves the current VCS worktree/workspace for the app at `app_root`,
/// preferring jj over git (so a colocated repo uses the jj workspace name).
/// The name is what a checkout is registered under when it is first seen.
pub fn current_worktree(app_root: &Path) -> WorktreeInfo {
    if crate::git::has_ancestor(app_root, ".jj")
        && let Some(name) = jj_workspace_name(app_root)
    {
        return WorktreeInfo { name, vcs: Vcs::Jj };
    }
    if crate::git::has_ancestor(app_root, ".git") {
        // The main worktree has no distinct name; address it as "default".
        let name = git_worktree_name(app_root).unwrap_or_else(|| DEFAULT_WORKTREE.to_string());
        return WorktreeInfo {
            name,
            vcs: Vcs::Git,
        };
    }
    WorktreeInfo {
        name: DEFAULT_WORKTREE.to_string(),
        vcs: Vcs::None,
    }
}

/// Where the app at some root sits in version control.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checkout {
    /// The checkout's worktree/workspace, as version control names it.
    pub worktree: WorktreeInfo,
    /// The directory the checkout is rooted at: the one holding `.jj` or
    /// `.git`. `None` outside version control.
    pub top: Option<PathBuf>,
    /// What every checkout of the app from one repository has in common, and
    /// no other app has: the repository directory they share, and the app's
    /// path inside a checkout. `None` outside version control.
    pub repo: Option<String>,
}

/// Looks at the version control around the app at `app_root`, which should be
/// canonical: the repository is compared between checkouts as a path.
pub fn checkout(app_root: &Path) -> Checkout {
    let worktree = current_worktree(app_root);
    let located = match worktree.vcs {
        Vcs::Jj => jj_repository(app_root),
        Vcs::Git => git_repository(app_root),
        Vcs::None => None,
    };
    let (top, repo) = match located {
        Some((top, repo)) => {
            // Two apps in one repository are two apps: where the app is in
            // the checkout is part of which one it is.
            let inside = app_root.strip_prefix(&top).unwrap_or(Path::new(""));
            let repo = format!("{}:{}", repo.display(), inside.display());
            (Some(top), Some(repo))
        }
        None => (None, None),
    };
    Checkout {
        worktree,
        top,
        repo,
    }
}

/// The nearest directory at or above `start` that has an entry named `name`.
fn ancestor_with<'a>(start: &'a Path, name: &str) -> Option<&'a Path> {
    start.ancestors().find(|dir| dir.join(name).exists())
}

/// The jj workspace `app_root` is in, and the repository it shares with every
/// other workspace of it.
///
/// Read off the disk rather than asked of `jj`, which has no command for it:
/// the workspace a repository was made in holds it at `.jj/repo`, and any
/// other has a file there instead, naming where it is.
fn jj_repository(app_root: &Path) -> Option<(PathBuf, PathBuf)> {
    let top = ancestor_with(app_root, ".jj")?;
    let dot = top.join(".jj");
    let repo = dot.join("repo");
    let repo = if repo.is_dir() {
        repo
    } else {
        // Relative to the `.jj` it is in. `join` leaves an absolute one be.
        dot.join(std::fs::read_to_string(&repo).ok()?.trim())
    };
    Some((
        top.to_path_buf(),
        encore_lib::paths::canonicalize(repo).ok()?,
    ))
}

/// The git worktree `app_root` is in, and the repository it shares with every
/// other worktree of it (git's "common dir").
///
/// Read off the disk, as [`jj_repository`] is, so that one answer is not from
/// a tool and the other from the files: a linked worktree's `.git` is a file
/// naming its own git dir, and that has a `commondir` naming the shared one.
fn git_repository(app_root: &Path) -> Option<(PathBuf, PathBuf)> {
    let top = ancestor_with(app_root, ".git")?;
    let dot = top.join(".git");
    let git_dir = if dot.is_dir() {
        dot
    } else {
        let text = std::fs::read_to_string(&dot).ok()?;
        top.join(text.trim().strip_prefix("gitdir:")?.trim())
    };
    let common = match std::fs::read_to_string(git_dir.join("commondir")) {
        Ok(relative) => git_dir.join(relative.trim()),
        // The main worktree, or a submodule: its git dir is the whole of it.
        Err(_) => git_dir,
    };
    Some((
        top.to_path_buf(),
        encore_lib::paths::canonicalize(common).ok()?,
    ))
}

/// Resolves the `Run` cluster id for the app at `app_root`: the
/// `(app, namespace)` key its local infrastructure is isolated by, using the
/// app's automatically-derived infra namespace.
///
/// Shared by the run orchestrator and the `db` commands so they target the same
/// cluster.
pub fn cluster_id_for(app_root: &Path) -> ClusterId {
    cluster_id_with_namespace(app_root, None)
}

/// Whether `name` (an app's storage key, or an infra namespace) is a plain
/// name: one directory name, not `.` or `..`, with no root, drive or
/// separator. Both name a directory of the app's local data, with directories
/// of their own in it (a bucket's): a name of several parts would be another
/// name's directory inside it — namespace `a/b` would be bucket `b` of
/// namespace `a` — and one that is not a name at all somewhere else.
pub fn is_plain_name(name: &str) -> bool {
    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        // The whole of it: "a/" and "a/." are one component too, "a".
        (Some(std::path::Component::Normal(only)), None) => only == std::ffi::OsStr::new(name),
        _ => false,
    }
}

/// The directory that keeps the local data of an app's storage key or infra
/// namespace: the name itself when it is plain (see [`is_plain_name`]), else
/// `%` and its hex, so that every name has a directory of its own and none
/// is somewhere else. A plain name that begins with `%` is given its hex too,
/// so it cannot be taken for another name's.
pub(crate) fn data_dir_name(name: &str) -> String {
    match is_plain_name(name) && !name.starts_with('%') {
        true => name.to_string(),
        false => format!("%{}", hex::encode(name)),
    }
}

/// Refuses an infra namespace a client gave that is not a plain name (see
/// [`is_plain_name`]).
pub fn check_namespace(namespace: &str) -> Result<(), String> {
    if is_plain_name(namespace) {
        return Ok(());
    }
    Err(format!(
        "invalid infra namespace {namespace:?}: must be a single name \
         without \"/\", \".\", or \"..\""
    ))
}

/// Like [`cluster_id_for`], but lets the caller override the infra namespace
/// (e.g. the `db` commands' `--namespace` flag). An empty or absent override
/// falls back to the checkout's own namespace.
///
/// The app is named by its storage key, which is the daemon's to say (see
/// [`app_registry`](crate::daemon::app_registry)): for an app never seen
/// before that is its Encore Cloud id when linked, else its directory's name.
pub fn cluster_id_with_namespace(app_root: &Path, namespace_override: Option<&str>) -> ClusterId {
    let identity = crate::daemon::app_registry::identify(app_root);
    let namespace = match namespace_override.filter(|ns| !ns.is_empty()) {
        Some(ns) => ns.to_string(),
        None => identity.namespace,
    };
    ClusterId::with_namespace(identity.key, namespace, ClusterType::Run)
}

/// The [`ClusterId`] of the app's `encore test` cluster.
///
/// A cluster of the app's own, apart from the one `encore run` uses, in the
/// same infra namespace. Every test run of the app shares it, whatever its
/// source: the cluster outlives a run, so the next one finds the migrated
/// templates the last one left (see `daemon::test`).
pub fn test_cluster_id(app_root: &Path) -> ClusterId {
    let run = cluster_id_for(app_root);
    ClusterId::with_namespace(run.name, run.namespace, ClusterType::Test)
}

/// The current Jujutsu workspace name, or `None` if it can't be determined.
fn jj_workspace_name(app_root: &Path) -> Option<String> {
    let out = run(
        app_root,
        "jj",
        &[
            "workspace",
            "list",
            // Don't snapshot or mutate the working copy just to read a name.
            "--ignore-working-copy",
            "-T",
            // Render only the current workspace's name.
            r#"if(target.current_working_copy(), name ++ "\n", "")"#,
        ],
    )?;
    parse_jj_workspace_name(&out)
}

/// Extracts the workspace name from the `jj workspace list` template output.
fn parse_jj_workspace_name(stdout: &str) -> Option<String> {
    let name = stdout.lines().next()?.trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// The current Git worktree name, or `None` for the main worktree (or on error).
fn git_worktree_name(app_root: &Path) -> Option<String> {
    let git_dir = run(app_root, "git", &["rev-parse", "--absolute-git-dir"])?;
    worktree_name_from_git_dir(Path::new(git_dir.trim()))
}

/// Extracts the worktree name from an absolute git dir. Linked worktrees live at
/// `<common>/.git/worktrees/<name>`; the main worktree's git dir is the repo's
/// `.git` itself, which carries no distinct worktree name.
fn worktree_name_from_git_dir(git_dir: &Path) -> Option<String> {
    if git_dir.parent().and_then(Path::file_name) == Some(OsStr::new("worktrees")) {
        git_dir.file_name()?.to_str().map(str::to_string)
    } else {
        None
    }
}

/// Runs `program args...` in `dir`, returning its stdout on success. Returns
/// `None` if the program is missing, exits non-zero, or emits non-UTF-8 output.
fn run(dir: &Path, program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program)
        .current_dir(dir)
        .args(args)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_name_is_one_directory_name() {
        for name in ["default", "pr-123", "feature_x", "shop.v2", "%41"] {
            assert!(is_plain_name(name), "{name}");
        }
        for name in [
            "",
            ".",
            "..",
            "a/b",
            "feature/x",
            "a/",
            "a/.",
            "./a",
            "a//",
            "/a",
            "../a",
        ] {
            assert!(!is_plain_name(name), "{name:?}");
            assert!(check_namespace(name).is_err(), "{name:?}");
        }
    }

    #[test]
    fn every_name_has_a_directory_of_its_own() {
        assert_eq!(data_dir_name("default"), "default");
        // Not a directory inside another's, nor somewhere else.
        assert_eq!(data_dir_name("a/b"), "%612f62");
        assert_eq!(data_dir_name("../x"), "%2e2e2f78");
        // A plain name that looks like another's escape is escaped itself.
        assert_eq!(data_dir_name("%612f62"), "%25363132663632");
        let names = ["a", "a/b", "a/", "a/.", "%612f62", "%", ""];
        let dirs: std::collections::HashSet<String> =
            names.iter().map(|name| data_dir_name(name)).collect();
        assert_eq!(dirs.len(), names.len());
        assert!(dirs.iter().all(|dir| is_plain_name(dir)));
    }

    #[test]
    fn git_worktree_name_only_for_linked_worktrees() {
        // A linked worktree's git dir is under `.git/worktrees/<name>`.
        assert_eq!(
            worktree_name_from_git_dir(Path::new("/repo/.git/worktrees/cairo")).as_deref(),
            Some("cairo")
        );
        // The main worktree's git dir is the repo's `.git`; no distinct name.
        assert_eq!(worktree_name_from_git_dir(Path::new("/repo/.git")), None);
    }

    #[test]
    fn parses_current_jj_workspace_name() {
        assert_eq!(
            parse_jj_workspace_name("default\n").as_deref(),
            Some("default")
        );
        assert_eq!(
            parse_jj_workspace_name("feature-x\nother\n").as_deref(),
            Some("feature-x")
        );
        assert_eq!(parse_jj_workspace_name(""), None);
        assert_eq!(parse_jj_workspace_name("  \n"), None);
    }

    /// The canonical path of a new temporary directory, and what keeps it.
    fn tempdir() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let path = encore_lib::paths::canonicalize(tmp.path()).unwrap();
        (tmp, path)
    }

    #[test]
    fn every_jj_workspace_names_the_one_repository() {
        let (_tmp, dir) = tempdir();
        // The workspace the repository was made in holds it...
        let main = dir.join("main");
        std::fs::create_dir_all(main.join(".jj/repo")).unwrap();
        // ...and another has a file saying where it is, from its own `.jj`.
        let second = dir.join("second");
        std::fs::create_dir_all(second.join(".jj")).unwrap();
        std::fs::write(second.join(".jj/repo"), "../../main/.jj/repo").unwrap();
        std::fs::create_dir_all(second.join("apps/shop")).unwrap();

        let repo = main.join(".jj/repo");
        assert_eq!(jj_repository(&main), Some((main.clone(), repo.clone())));
        assert_eq!(
            jj_repository(&second.join("apps/shop")),
            Some((second.clone(), repo.clone()))
        );
        // An absolute path is where it says.
        std::fs::write(second.join(".jj/repo"), repo.to_str().unwrap()).unwrap();
        assert_eq!(jj_repository(&second), Some((second.clone(), repo)));
        // One that names nothing is no repository to share.
        std::fs::write(second.join(".jj/repo"), "../../gone/.jj/repo").unwrap();
        assert_eq!(jj_repository(&second), None);
    }

    #[test]
    fn every_git_worktree_names_the_one_repository() {
        let (_tmp, dir) = tempdir();
        let main = dir.join("main");
        let linked_git_dir = main.join(".git/worktrees/feature");
        std::fs::create_dir_all(&linked_git_dir).unwrap();
        std::fs::write(linked_git_dir.join("commondir"), "../..\n").unwrap();
        let feature = dir.join("feature");
        std::fs::create_dir_all(feature.join("apps/shop")).unwrap();
        std::fs::write(
            feature.join(".git"),
            format!("gitdir: {}\n", linked_git_dir.display()),
        )
        .unwrap();

        let repo = main.join(".git");
        assert_eq!(git_repository(&main), Some((main.clone(), repo.clone())));
        assert_eq!(
            git_repository(&feature.join("apps/shop")),
            Some((feature.clone(), repo))
        );
        // Not under version control at all.
        assert_eq!(git_repository(&dir), None);
    }

    #[test]
    fn a_checkout_outside_version_control_has_no_repository() {
        let (_tmp, dir) = tempdir();
        assert_eq!(
            checkout(&dir),
            Checkout {
                worktree: WorktreeInfo {
                    name: DEFAULT_WORKTREE.to_string(),
                    vcs: Vcs::None,
                },
                top: None,
                repo: None,
            }
        );
    }

    #[test]
    fn has_ancestor_finds_marker_up_the_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let nested = tmp.path().join("services").join("api");
        std::fs::create_dir_all(&nested).unwrap();
        // A `.git` file (as in a linked worktree) at the repo root.
        std::fs::write(tmp.path().join(".git"), "gitdir: /elsewhere").unwrap();

        assert!(crate::git::has_ancestor(&nested, ".git"));
        assert!(!crate::git::has_ancestor(&nested, ".jj"));
    }
}
