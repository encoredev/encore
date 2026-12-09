//! Making and removing checkouts of an app: the git worktrees and jj
//! workspaces the registry knows as its workspaces (see
//! [`app_registry`](super::app_registry)).
//!
//! A new checkout is of the repository an existing one is in, made with the
//! version control that one uses — jj when it is a jj repository, colocated
//! or not, else git — so that the registry finds it the same app, by the
//! repository the two share, and names it as version control does. These run
//! `git` and `jj`, and look at the disk: call them off the async runtime.

use std::path::{Path, PathBuf};
use std::process::Command;

use super::run::namespace::{self, DEFAULT_WORKTREE, Vcs, data_dir_name, is_plain_name};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0} is not in a git or jj repository")]
    NotVersioned(PathBuf),
    #[error(
        "invalid workspace name {0:?}: must be a single name without \"/\", \".\" or \"..\", \
         not starting with \"-\", and not `default`"
    )]
    Name(String),
    #[error("{0}")]
    Invalid(String),
    #[error("{0} already exists")]
    Exists(PathBuf),
    #[error("the app's main checkout is never removed")]
    Main,
    #[error("{0} has changes that are not committed; remove it with force to lose them")]
    Changed(PathBuf),
    #[error("{0}")]
    Failed(String),
}

/// What a new checkout is to be.
#[derive(Debug, Clone, Default)]
pub struct New<'a> {
    /// The workspace's name.
    pub name: &'a str,
    /// What to check out; empty for the default (see [`add`]).
    pub revision: &'a str,
    /// Where the checkout goes; `None` for [`default_path`].
    pub path: Option<&'a Path>,
}

/// Where a checkout of the app with storage key `app_key` named `name` goes
/// when no path is given: `workspaces/<app>/<name>` in Encore's home
/// directory — outside every repository, and with no space in it (a path with
/// one trips up build scripts), as the migration's worktrees are.
pub fn default_path(app_key: &str, name: &str) -> Result<PathBuf, Error> {
    let home = encore_lib::paths::encore_home_dir()
        .ok_or_else(|| Error::Failed("there is no home directory to put it in".into()))?;
    Ok(home
        .join("workspaces")
        .join(data_dir_name(app_key))
        .join(name))
}

/// Makes a checkout of the repository the app at `from` is in, and returns
/// the app's root in it: the app is where it is in `from`'s checkout.
///
/// With git a branch called `name` is made from `revision` (HEAD when empty),
/// or checked out when there is one already and `revision` is empty or `name`.
/// With jj the new working-copy commit's parent is `revision`, and when that
/// is empty the parent of `from`'s.
pub fn add(from: &Path, app_key: &str, new: &New) -> Result<PathBuf, Error> {
    // Both go to git or jj as arguments of their own, where one that starts
    // with `-` would be read as an option.
    if !is_plain_name(new.name) || new.name == DEFAULT_WORKTREE || new.name.starts_with('-') {
        return Err(Error::Name(new.name.to_string()));
    }
    if new.revision.starts_with('-') {
        return Err(Error::Invalid(format!(
            "invalid revision {:?}: it can't start with \"-\"",
            new.revision
        )));
    }
    let checkout = namespace::checkout(from);
    let Some(top) = checkout.top else {
        return Err(Error::NotVersioned(from.to_path_buf()));
    };
    let inside = from
        .strip_prefix(&top)
        .unwrap_or(Path::new(""))
        .to_path_buf();
    let path = match new.path {
        Some(path) if !path.is_absolute() => {
            return Err(Error::Invalid(format!(
                "the workspace's path must be absolute: {}",
                path.display()
            )));
        }
        Some(path) => path.to_path_buf(),
        None => default_path(app_key, new.name)?,
    };
    if path.exists() {
        return Err(Error::Exists(path));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|err| Error::Failed(format!("make {}: {err}", parent.display())))?;
    }
    match checkout.worktree.vcs {
        Vcs::Jj => add_jj(&top, &path, new)?,
        Vcs::Git => add_git(&top, &path, new)?,
        Vcs::None => return Err(Error::NotVersioned(from.to_path_buf())),
    }
    let top = encore_lib::paths::canonicalize(&path).unwrap_or(path);
    Ok(top.join(inside))
}

fn add_git(top: &Path, path: &Path, new: &New) -> Result<(), Error> {
    // Git names a worktree for its directory, and the registry names the
    // workspace as git does.
    if path.file_name().and_then(|name| name.to_str()) != Some(new.name) {
        return Err(Error::Invalid(format!(
            "a git worktree is named for its directory: end the path with {:?}",
            new.name
        )));
    }
    // A worktree whose directory is gone still holds its name.
    let _ = run(top, "git", &["worktree", "prune"]);
    let branch = format!("refs/heads/{}", new.name);
    let has_branch = run(top, "git", &["rev-parse", "--verify", "--quiet", &branch]).is_ok();
    let at = path.to_string_lossy();
    let args: Vec<&str> = match (has_branch, new.revision) {
        (true, "") => vec!["worktree", "add", "--quiet", &at, new.name],
        (true, revision) if revision == new.name => {
            vec!["worktree", "add", "--quiet", &at, new.name]
        }
        (true, _) => {
            return Err(Error::Invalid(format!(
                "a branch {:?} exists already: start from it, or name the workspace otherwise",
                new.name
            )));
        }
        (false, "") => vec!["worktree", "add", "--quiet", "-b", new.name, &at],
        (false, revision) => vec!["worktree", "add", "--quiet", "-b", new.name, &at, revision],
    };
    run(top, "git", &args).map(drop)
}

fn add_jj(top: &Path, path: &Path, new: &New) -> Result<(), Error> {
    let at = path.to_string_lossy();
    let mut args = vec!["workspace", "add", "--name", new.name];
    if !new.revision.is_empty() {
        args.extend(["--revision", new.revision]);
    }
    args.push(&at);
    run(top, "jj", &args).map(drop)
}

/// Removes the checkout the app at `app_root` is in, from version control and
/// from the disk. A git worktree with changes that are not committed is kept
/// unless `force`; a jj workspace's changes are snapshotted into its
/// working-copy commit first, which stays in the repository.
pub fn remove(app_root: &Path, force: bool) -> Result<(), Error> {
    let checkout = namespace::checkout(app_root);
    let Some(top) = checkout.top else {
        return Err(Error::NotVersioned(app_root.to_path_buf()));
    };
    if checkout.worktree.name == DEFAULT_WORKTREE {
        return Err(Error::Main);
    }
    match checkout.worktree.vcs {
        Vcs::Git => remove_git(&top, force),
        Vcs::Jj => remove_jj(&top, &checkout.worktree.name),
        Vcs::None => Err(Error::NotVersioned(app_root.to_path_buf())),
    }
}

fn remove_git(top: &Path, force: bool) -> Result<(), Error> {
    // From the repository's own directory rather than the worktree going.
    let common = run(
        top,
        "git",
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let at = top.to_string_lossy();
    let mut args = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    args.push(&at);
    match run(Path::new(common.trim()), "git", &args) {
        Ok(_) => Ok(()),
        Err(Error::Failed(message)) if message.contains("modified or untracked") => {
            Err(Error::Changed(top.to_path_buf()))
        }
        Err(err) => Err(err),
    }
}

fn remove_jj(top: &Path, name: &str) -> Result<(), Error> {
    // Any command snapshots the working copy: what was changed in it is then
    // in its working-copy commit, which forgetting the workspace leaves be.
    run(top, "jj", &["status"])?;
    run(top, "jj", &["workspace", "forget", name])?;
    std::fs::remove_dir_all(top)
        .map_err(|err| Error::Failed(format!("remove {}: {err}", top.display())))
}

/// Something a new checkout can start from: a branch or a bookmark.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Revision {
    /// What [`New::revision`] takes: `main` or `origin/main` for git, `main`
    /// or `main@origin` for jj.
    pub name: String,
    /// The remote it is of; empty for a local one.
    pub remote: String,
    /// The commit it is at, abbreviated, and the first line of its message.
    pub commit: String,
    pub summary: String,
    pub committed_unix_ms: u64,
    /// Whether it is what an empty [`New::revision`] starts from: git's
    /// current branch, or a bookmark at the parent of the jj working copy.
    pub current: bool,
}

/// The branches (git) or bookmarks (jj) of the repository the app at
/// `app_root` is in, local and remote, the most recently committed to first.
/// What version control the names are for is returned with them.
pub fn revisions(app_root: &Path) -> Result<(Vcs, Vec<Revision>), Error> {
    let checkout = namespace::checkout(app_root);
    let mut revisions = match checkout.worktree.vcs {
        Vcs::Git => git_revisions(app_root)?,
        Vcs::Jj => jj_revisions(app_root)?,
        Vcs::None => return Err(Error::NotVersioned(app_root.to_path_buf())),
    };
    revisions.sort_by(|a, b| {
        b.committed_unix_ms
            .cmp(&a.committed_unix_ms)
            .then_with(|| a.remote.is_empty().cmp(&b.remote.is_empty()).reverse())
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok((checkout.worktree.vcs, revisions))
}

fn git_revisions(app_root: &Path) -> Result<Vec<Revision>, Error> {
    // The subject last: it is the one field that can have a tab in it.
    let format = "%(refname)%09%(symref)%09%(HEAD)%09%(objectname:short)%09\
                  %(committerdate:unix)%09%(subject)";
    let listed = run(
        app_root,
        "git",
        &[
            "for-each-ref",
            &format!("--format={format}"),
            "refs/heads",
            "refs/remotes",
        ],
    )?;
    Ok(listed.lines().filter_map(parse_git_ref).collect())
}

/// One line of [`git_revisions`]' `for-each-ref`.
fn parse_git_ref(line: &str) -> Option<Revision> {
    let mut fields = line.splitn(6, '\t');
    let (refname, symref, head, commit, committed, summary) = (
        fields.next()?,
        fields.next()?,
        fields.next()?,
        fields.next()?,
        fields.next()?,
        fields.next().unwrap_or_default(),
    );
    // `origin/HEAD` names another branch rather than a commit of its own.
    if !symref.is_empty() {
        return None;
    }
    let (name, remote) = match refname.strip_prefix("refs/heads/") {
        Some(branch) => (branch.to_string(), String::new()),
        None => {
            let name = refname.strip_prefix("refs/remotes/")?;
            let remote = name.split_once('/')?.0;
            (name.to_string(), remote.to_string())
        }
    };
    Some(Revision {
        name,
        remote,
        commit: commit.to_string(),
        summary: summary.to_string(),
        committed_unix_ms: committed.parse::<u64>().ok()?.saturating_mul(1000),
        current: head == "*",
    })
}

fn jj_revisions(app_root: &Path) -> Result<Vec<Revision>, Error> {
    // Read, not snapshotted: listing changes nothing.
    let parents = run(
        app_root,
        "jj",
        &[
            "log",
            "--ignore-working-copy",
            "--no-graph",
            "-r",
            "parents(@)",
            "-T",
            r#"commit_id ++ "\n""#,
        ],
    )?;
    let parents: Vec<&str> = parents.lines().map(str::trim).collect();
    let template = r#"if(normal_target, name ++ "\t" ++ remote ++ "\t" ++ normal_target.commit_id() ++ "\t" ++ normal_target.commit_id().short() ++ "\t" ++ normal_target.committer().timestamp().format("%s") ++ "\t" ++ normal_target.description().first_line() ++ "\n")"#;
    let listed = run(
        app_root,
        "jj",
        &[
            "bookmark",
            "list",
            "--all-remotes",
            "--ignore-working-copy",
            "-T",
            template,
        ],
    )?;
    Ok(listed
        .lines()
        .filter_map(|line| parse_jj_bookmark(line, &parents))
        .collect())
}

/// One line of [`jj_revisions`]' `bookmark list`, given the commits the
/// working copy's are the children of.
fn parse_jj_bookmark(line: &str, parents: &[&str]) -> Option<Revision> {
    let mut fields = line.splitn(6, '\t');
    let (name, remote, id, commit, committed, summary) = (
        fields.next()?,
        fields.next()?,
        fields.next()?,
        fields.next()?,
        fields.next()?,
        fields.next().unwrap_or_default(),
    );
    // A colocated repository's git refs, which the local bookmarks are.
    if remote == "git" || name.is_empty() {
        return None;
    }
    Some(Revision {
        name: match remote {
            "" => name.to_string(),
            remote => format!("{name}@{remote}"),
        },
        remote: remote.to_string(),
        commit: commit.to_string(),
        summary: summary.to_string(),
        committed_unix_ms: committed.parse::<u64>().ok()?.saturating_mul(1000),
        current: remote.is_empty() && parents.contains(&id),
    })
}

/// Runs `program args...` in `dir`, returning its stdout. A failure is the
/// first line of what it said.
fn run(dir: &Path, program: &str, args: &[&str]) -> Result<String, Error> {
    let output = Command::new(program)
        .current_dir(dir)
        .args(args)
        .output()
        .map_err(|err| Error::Failed(format!("run {program}: {err}")))?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let said = stderr
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("no output");
    Err(Error::Failed(format!(
        "{program} {}: {said}",
        args.first().copied().unwrap_or_default()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.name=Test", "-c", "user.email=test@encore.dev"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A git repository with an app in `apps/shop`, committed, and where the
    /// checkouts made of it go.
    fn repo() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = encore_lib::paths::canonicalize(tmp.path()).unwrap();
        let main = dir.join("main");
        let app = main.join("apps/shop");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(app.join("encore.app.json"), "{}").unwrap();
        git(&main, &["init", "--quiet", "--initial-branch", "main"]);
        git(&main, &["add", "--all"]);
        git(&main, &["commit", "--quiet", "--message", "app"]);
        (tmp, app, dir.join("checkouts"))
    }

    #[test]
    fn a_git_worktree_is_made_on_a_branch_of_its_name() {
        let (_tmp, app, checkouts) = repo();
        let path = checkouts.join("feature");
        let new = New {
            name: "feature",
            path: Some(&path),
            ..Default::default()
        };
        let root = add(&app, "shop", &new).unwrap();
        // The app is where it is in the main checkout.
        assert_eq!(root, path.join("apps/shop"));
        assert!(root.join("encore.app.json").exists());
        assert_eq!(git(&root, &["branch", "--show-current"]), "feature");
        // Git names it as the workspace is named.
        assert_eq!(namespace::current_worktree(&root).name, "feature");

        // Not twice.
        assert!(matches!(add(&app, "shop", &new), Err(Error::Exists(_))));
    }

    #[test]
    fn a_git_worktree_checks_out_a_branch_that_exists() {
        let (_tmp, app, checkouts) = repo();
        git(&app, &["branch", "fix"]);
        let path = checkouts.join("fix");
        let root = add(
            &app,
            "shop",
            &New {
                name: "fix",
                path: Some(&path),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(git(&root, &["branch", "--show-current"]), "fix");

        // A branch of that name started from elsewhere is not what was asked.
        let other = checkouts.join("main-fix");
        git(&app, &["branch", "main-fix"]);
        let refused = add(
            &app,
            "shop",
            &New {
                name: "main-fix",
                revision: "HEAD~0",
                path: Some(&other),
            },
        );
        assert!(matches!(refused, Err(Error::Invalid(_))), "{refused:?}");
    }

    #[test]
    fn a_name_and_path_that_cannot_be_are_refused() {
        let (_tmp, app, checkouts) = repo();
        for name in ["", "default", "a/b", "..", "--force"] {
            let refused = add(
                &app,
                "shop",
                &New {
                    name,
                    ..Default::default()
                },
            );
            assert!(matches!(refused, Err(Error::Name(_))), "{name:?}");
        }
        // Nor is anything git or jj would take for an option.
        let refused = add(
            &app,
            "shop",
            &New {
                name: "feature",
                revision: "--orphan",
                path: Some(&checkouts.join("feature")),
            },
        );
        assert!(matches!(refused, Err(Error::Invalid(_))), "{refused:?}");
        assert!(!checkouts.join("feature").exists());
        // Git would name it `elsewhere`.
        let path = checkouts.join("elsewhere");
        let refused = add(
            &app,
            "shop",
            &New {
                name: "feature",
                path: Some(&path),
                ..Default::default()
            },
        );
        assert!(matches!(refused, Err(Error::Invalid(_))), "{refused:?}");
        let refused = add(
            &app,
            "shop",
            &New {
                name: "feature",
                path: Some(Path::new("relative/feature")),
                ..Default::default()
            },
        );
        assert!(matches!(refused, Err(Error::Invalid(_))), "{refused:?}");

        // Outside version control there is nothing to make it of.
        let plain = tempfile::tempdir().unwrap();
        let refused = add(
            plain.path(),
            "shop",
            &New {
                name: "feature",
                path: Some(&checkouts.join("feature")),
                ..Default::default()
            },
        );
        assert!(
            matches!(refused, Err(Error::NotVersioned(_))),
            "{refused:?}"
        );
    }

    #[test]
    fn a_git_worktree_with_changes_is_removed_only_by_force() {
        let (_tmp, app, checkouts) = repo();
        let path = checkouts.join("feature");
        let root = add(
            &app,
            "shop",
            &New {
                name: "feature",
                path: Some(&path),
                ..Default::default()
            },
        )
        .unwrap();
        std::fs::write(root.join("new.ts"), "export {}").unwrap();

        assert!(matches!(remove(&root, false), Err(Error::Changed(_))));
        assert!(path.exists());
        remove(&root, true).unwrap();
        assert!(!path.exists());
        assert!(!git(&app, &["worktree", "list"]).contains("feature"));

        // The main checkout stays.
        assert!(matches!(remove(&app, true), Err(Error::Main)));
    }

    #[test]
    fn a_jj_workspace_is_made_and_removed() {
        if Command::new("jj").arg("--version").output().is_err() {
            eprintln!("jj is not installed; skipping");
            return;
        }
        let (_tmp, app, checkouts) = repo();
        let main = app.parent().unwrap().parent().unwrap();
        let jj = |dir: &Path, args: &[&str]| {
            let out = Command::new("jj")
                .current_dir(dir)
                .args([
                    "--config",
                    "user.name=Test",
                    "--config",
                    "user.email=test@encore.dev",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "jj {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        jj(main, &["git", "init", "--colocate"]);

        let path = checkouts.join("jj-feature");
        let root = add(
            &app,
            "shop",
            &New {
                name: "feature",
                path: Some(&path),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(root, path.join("apps/shop"));
        assert!(root.join("encore.app.json").exists());
        // jj names it as asked, whatever its directory is called.
        let worktree = namespace::current_worktree(&root);
        assert_eq!((worktree.name.as_str(), worktree.vcs), ("feature", Vcs::Jj));

        std::fs::write(root.join("new.ts"), "export {}").unwrap();
        remove(&root, false).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn a_git_ref_reads_as_a_revision() {
        let local =
            parse_git_ref("refs/heads/main\t\t*\tab12cd3\t1700000000\tFix\tthe tax").unwrap();
        assert_eq!(
            local,
            Revision {
                name: "main".into(),
                remote: String::new(),
                commit: "ab12cd3".into(),
                // A tab in the subject is the subject's.
                summary: "Fix\tthe tax".into(),
                committed_unix_ms: 1_700_000_000_000,
                current: true,
            }
        );
        let remote =
            parse_git_ref("refs/remotes/origin/feature/x\t\t \tab12cd3\t1700000000\tWip").unwrap();
        assert_eq!(
            (remote.name.as_str(), remote.remote.as_str(), remote.current),
            ("origin/feature/x", "origin", false)
        );
        // `origin/HEAD` points at a branch, listed already.
        assert_eq!(
            parse_git_ref(
                "refs/remotes/origin/HEAD\trefs/remotes/origin/main\t \tab12cd3\t1700000000\tWip"
            ),
            None
        );
    }

    #[test]
    fn a_jj_bookmark_reads_as_a_revision() {
        let parents = ["ab12cd34ef"];
        let local =
            parse_jj_bookmark("main\t\tab12cd34ef\tab12cd34\t1700000000\tFix", &parents).unwrap();
        assert_eq!((local.name.as_str(), local.current), ("main", true));
        // A remote one is named as a revset names it, and is never current.
        let remote = parse_jj_bookmark(
            "main\torigin\tab12cd34ef\tab12cd34\t1700000000\tFix",
            &parents,
        )
        .unwrap();
        assert_eq!(
            (remote.name.as_str(), remote.remote.as_str(), remote.current),
            ("main@origin", "origin", false)
        );
        // A colocated repository's git refs are its local bookmarks again.
        assert_eq!(
            parse_jj_bookmark("main\tgit\tab12cd34ef\tab12cd34\t1700000000\tFix", &parents),
            None
        );
    }

    #[test]
    fn a_git_repository_lists_its_branches_and_its_remotes() {
        let (_tmp, app, checkouts) = repo();
        let main = app.parent().unwrap().parent().unwrap();
        git(main, &["branch", "fix"]);
        let clone = checkouts.join("clone");
        std::fs::create_dir_all(&checkouts).unwrap();
        git(
            &checkouts,
            &["clone", "--quiet", main.to_str().unwrap(), "clone"],
        );

        let (vcs, revisions) = revisions(&clone.join("apps/shop")).unwrap();
        assert_eq!(vcs, Vcs::Git);
        let names: Vec<(&str, &str, bool)> = revisions
            .iter()
            .map(|r| (r.name.as_str(), r.remote.as_str(), r.current))
            .collect();
        // All at the one commit: local first, then by name; no `origin/HEAD`.
        assert_eq!(
            names,
            [
                ("main", "", true),
                ("origin/fix", "origin", false),
                ("origin/main", "origin", false),
            ]
        );
        assert_eq!(revisions[0].summary, "app");
        assert!(revisions[0].committed_unix_ms > 0);

        // Outside version control there is nothing to list.
        let plain = tempfile::tempdir().unwrap();
        assert!(matches!(
            super::revisions(plain.path()),
            Err(Error::NotVersioned(_))
        ));
    }

    #[test]
    fn a_jj_repository_lists_its_bookmarks() {
        if Command::new("jj").arg("--version").output().is_err() {
            eprintln!("jj is not installed; skipping");
            return;
        }
        let (_tmp, app, _checkouts) = repo();
        let main = app.parent().unwrap().parent().unwrap();
        let jj = |args: &[&str]| {
            let out = Command::new("jj")
                .current_dir(main)
                .args([
                    "--config",
                    "user.name=Test",
                    "--config",
                    "user.email=test@encore.dev",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "jj {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        jj(&["git", "init", "--colocate"]);
        jj(&["bookmark", "create", "-r", "@-", "fix"]);

        let (vcs, revisions) = revisions(&app).unwrap();
        assert_eq!(vcs, Vcs::Jj);
        let names: Vec<(&str, bool)> = revisions
            .iter()
            .map(|r| (r.name.as_str(), r.current))
            .collect();
        // Both at the working copy's parent, which an empty revision starts
        // from; the colocated git refs are not listed again.
        assert_eq!(names, [("fix", true), ("main", true)]);
    }
}
