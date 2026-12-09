//! Snapshots of a checkout's working tree, as git trees: what says which
//! files a change touched, finds edits no session recorded (drift), and
//! undoes a change. And the worktrees a phase's services move in: made from
//! a snapshot of the checkout, merged back into it, removed.
//!
//! A snapshot is taken through an index of its own — the checkout's index,
//! copied, with the working tree added to it — so nothing the developer has
//! staged is touched, nothing is committed, and no branch moves. Each tree is
//! wrapped in a commit on `refs/encore/migration/snapshots`, a chain no
//! branch points at, only so that `git gc` keeps it.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::process::Command;

use super::record::FileChange;

/// The ref the checkout's snapshots are kept reachable from.
const REF: &str = "refs/encore/migration/snapshots";

/// Where a worktree's snapshots are kept reachable from: this, then its name.
/// Each has its own, so that snapshots taken side by side don't race for
/// one ref.
const WORKTREE_REFS: &str = "refs/encore/migration/worktrees";

/// A checkout that is a git repository (or a jj one with git colocated).
#[derive(Clone, Debug)]
pub struct Repo {
    /// The repository's top.
    top: PathBuf,
    /// Where the app is in it, relative to the top, with a trailing '/' (or
    /// empty when the app is at the top).
    prefix: String,
    /// The ref its snapshots are kept reachable from.
    snapshots: String,
}

impl Repo {
    /// The repository the app at `app_root` is in, if it is in one.
    pub async fn find(app_root: &Path) -> Option<Repo> {
        let top = git(app_root, &["rev-parse", "--show-toplevel"], None)
            .await
            .ok()?;
        let prefix = git(app_root, &["rev-parse", "--show-prefix"], None)
            .await
            .ok()?;
        Some(Repo {
            top: PathBuf::from(top.trim()),
            prefix: prefix.trim().to_string(),
            snapshots: REF.to_string(),
        })
    }

    /// The repository of a worktree made by [`Repo::add_worktree`] as
    /// `name`, if it is there.
    pub async fn worktree(app_root: &Path, name: &str) -> Option<Repo> {
        let repo = Repo::find(app_root).await?;
        Some(Repo {
            snapshots: format!("{WORKTREE_REFS}/{name}"),
            ..repo
        })
    }

    /// Where the app is in this checkout.
    pub fn app_root(&self) -> PathBuf {
        self.top.join(self.prefix.trim_end_matches('/'))
    }

    /// The path in the repository of `path`, relative to the app root.
    fn path(&self, path: &str) -> String {
        let path = path.trim_start_matches("./").trim_end_matches('/');
        match path {
            "" | "." => self.prefix.trim_end_matches('/').to_string(),
            path => format!("{}{path}", self.prefix),
        }
    }

    /// The path relative to the app root of `path` in the repository.
    fn unprefixed<'a>(&self, path: &'a str) -> &'a str {
        path.strip_prefix(self.prefix.as_str()).unwrap_or(path)
    }

    /// Where the app is in a worktree of this repository whose top is `top`.
    pub fn app_root_in(&self, top: &Path) -> PathBuf {
        top.join(self.prefix.trim_end_matches('/'))
    }

    /// Whether git ignores `path` (relative to the app root) in this
    /// checkout: it is then in no snapshot, nor in a worktree made from one.
    pub async fn ignored(&self, path: &str) -> bool {
        git(
            &self.top,
            &["check-ignore", "--quiet", "--", &self.path(path)],
            None,
        )
        .await
        .is_ok()
    }

    /// Takes a snapshot of the working tree, and returns its tree's id.
    pub async fn snapshot(&self) -> Result<String, String> {
        self.snapshot_without(None).await
    }

    /// Takes a snapshot of the working tree without what is under `path`
    /// (relative to the app root), if given.
    pub async fn snapshot_without(&self, path: Option<&str>) -> Result<String, String> {
        let index = tempfile::NamedTempFile::new().map_err(|e| format!("snapshot: {e}"))?;
        let real = git(&self.top, &["rev-parse", "--git-path", "index"], None).await?;
        let real = self.top.join(real.trim());
        if real.exists() {
            std::fs::copy(&real, index.path()).map_err(|e| format!("snapshot: {e}"))?;
        } else {
            // A repository with nothing staged yet has no index to start
            // from: an empty one is made by `add`.
            let _ = std::fs::remove_file(index.path());
        }
        let env = Some(index.path());
        git(&self.top, &["add", "--all", "--", "."], env).await?;
        if let Some(path) = path {
            // Out of the index as well: what the copy of the real one had.
            let path = self.path(path);
            git(
                &self.top,
                &[
                    "rm",
                    "-r",
                    "--cached",
                    "--quiet",
                    "--ignore-unmatch",
                    "--",
                    &path,
                ],
                env,
            )
            .await?;
        }
        let tree = git(&self.top, &["write-tree"], env).await?;
        let tree = tree.trim().to_string();
        self.keep(&tree).await;
        Ok(tree)
    }

    /// A commit of `tree`, kept reachable: what a worktree is made at.
    pub async fn commit(&self, tree: &str) -> Result<String, String> {
        self.keep(tree)
            .await
            .ok_or_else(|| format!("could not make a commit of {tree}"))
    }

    /// Keeps `tree` reachable: a commit of it on the snapshots' ref, after
    /// the last. Returns the commit.
    async fn keep(&self, tree: &str) -> Option<String> {
        let parent = git(
            &self.top,
            &["rev-parse", "--verify", "--quiet", &self.snapshots],
            None,
        )
        .await
        .ok()
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty());
        let mut args = vec!["commit-tree", tree, "-m", "encore migrate snapshot"];
        if let Some(parent) = &parent {
            args.extend(["-p", parent.as_str()]);
        }
        let commit = match git_as_encore(&self.top, &args).await {
            Ok(commit) => commit.trim().to_string(),
            Err(err) => {
                tracing::warn!("keep the migration snapshot {tree}: {err}");
                return None;
            }
        };
        if let Err(err) = git(&self.top, &["update-ref", &self.snapshots, &commit], None).await {
            tracing::warn!("keep the migration snapshot {tree}: {err}");
        }
        Some(commit)
    }

    /// Makes a worktree at `path` of `commit`, detached, named `name` (git
    /// names a worktree after its directory, so `path` ends in it). Whatever
    /// was at `path` before goes first.
    pub async fn add_worktree(
        &self,
        path: &Path,
        commit: &str,
        name: &str,
    ) -> Result<Repo, String> {
        self.remove_worktree(path).await;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("make {}: {e}", parent.display()))?;
        }
        let at = path.to_string_lossy();
        git(
            &self.top,
            &["worktree", "add", "--detach", "--quiet", &at, commit],
            None,
        )
        .await?;
        let top = encore_lib::paths::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        Ok(Repo {
            top,
            prefix: self.prefix.clone(),
            snapshots: format!("{WORKTREE_REFS}/{name}"),
        })
    }

    /// Removes the worktree at `path`, and its snapshots' ref when it is one
    /// of ours. Whatever is in it goes too.
    pub async fn remove_worktree(&self, path: &Path) {
        let at = path.to_string_lossy();
        let _ = git(
            &self.top,
            &["worktree", "remove", "--force", "--force", &at],
            None,
        )
        .await;
        if path.exists()
            && let Err(err) = std::fs::remove_dir_all(path)
        {
            tracing::warn!("remove the worktree {}: {err}", path.display());
        }
        let _ = git(&self.top, &["worktree", "prune"], None).await;
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            let _ = git(
                &self.top,
                &["update-ref", "-d", &format!("{WORKTREE_REFS}/{name}")],
                None,
            )
            .await;
        }
    }

    /// The three-way merge of `theirs` into `ours`, both changed from
    /// `base` (all trees): the merged tree, and the files (relative to the
    /// app root) left with conflicts, written into it with conflict markers.
    pub async fn merge(
        &self,
        base: &str,
        ours: &str,
        theirs: &str,
    ) -> Result<(String, Vec<String>), String> {
        let mut commits = Vec::new();
        for tree in [base, ours, theirs] {
            let commit = git_as_encore(
                &self.top,
                &["commit-tree", tree, "-m", "encore migrate merge"],
            )
            .await?;
            commits.push(commit.trim().to_string());
        }
        let merge_base = format!("--merge-base={}", commits[0]);
        let args = [
            "merge-tree",
            "--write-tree",
            "--name-only",
            "--no-messages",
            merge_base.as_str(),
            commits[1].as_str(),
            commits[2].as_str(),
        ];
        let out = Command::new("git")
            .arg("-C")
            .arg(&self.top)
            .args(args)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output()
            .await
            .map_err(|e| format!("run git: {e}"))?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let mut lines = stdout.lines();
        let tree = lines.next().unwrap_or_default().trim().to_string();
        match out.status.code() {
            Some(0) => Ok((tree, Vec::new())),
            // Conflicts: the files follow the tree, up to a blank line.
            Some(1) if !tree.is_empty() => {
                let mut conflicts: Vec<String> = lines
                    .take_while(|line| !line.trim().is_empty())
                    .map(|line| self.unprefixed(line.trim()).to_string())
                    .collect();
                conflicts.sort();
                conflicts.dedup();
                Ok((tree, conflicts))
            }
            _ => Err(format!(
                "git merge-tree: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )),
        }
    }

    /// The files under `path` (relative to the app root, "" for all of it)
    /// that differ between two trees, with their lines added and removed.
    pub async fn diff(&self, from: &str, to: &str, path: &str) -> Result<Vec<FileChange>, String> {
        let spec = self.path(path);
        let mut args = vec!["diff-tree", "-r", "--numstat", "--no-renames", from, to];
        if !spec.is_empty() {
            args.extend(["--", spec.as_str()]);
        }
        let out = git(&self.top, &args, None).await?;
        Ok(out
            .lines()
            .filter_map(|line| {
                let mut parts = line.splitn(3, '\t');
                let (added, removed, file) = (parts.next()?, parts.next()?, parts.next()?);
                Some(FileChange {
                    path: self.unprefixed(file).to_string(),
                    // A binary file says "-".
                    added: added.parse().unwrap_or(0),
                    removed: removed.parse().unwrap_or(0),
                })
            })
            .collect())
    }

    /// Puts `files` (relative to the app root) back as they are in `tree`: a
    /// file that is not in it is deleted.
    pub async fn restore(&self, tree: &str, files: &[String]) -> Result<(), String> {
        for file in files {
            let path = self.path(file);
            let there = git(
                &self.top,
                &["cat-file", "-e", &format!("{tree}:{path}")],
                None,
            )
            .await
            .is_ok();
            if there {
                let source = format!("--source={tree}");
                git(
                    &self.top,
                    &["restore", &source, "--worktree", "--", &path],
                    None,
                )
                .await?;
            } else {
                match std::fs::remove_file(self.top.join(&path)) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => return Err(format!("remove {file}: {err}")),
                }
            }
        }
        Ok(())
    }
}

/// Runs git in `dir`, with `index` as its index if given, and returns what it
/// wrote, or what it said went wrong.
async fn git(dir: &Path, args: &[&str], index: Option<&Path>) -> Result<String, String> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", index);
    }
    run(command, args).await
}

/// `git`, as Encore: for the commits that keep snapshots, which need an
/// author whatever the developer has configured.
async fn git_as_encore(dir: &Path, args: &[&str]) -> Result<String, String> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    for (key, value) in [
        ("GIT_AUTHOR_NAME", "encore migrate"),
        ("GIT_AUTHOR_EMAIL", "migrate@encore.dev"),
        ("GIT_COMMITTER_NAME", "encore migrate"),
        ("GIT_COMMITTER_EMAIL", "migrate@encore.dev"),
    ] {
        command.env(key, value);
    }
    run(command, args).await
}

async fn run(mut command: Command, args: &[&str]) -> Result<String, String> {
    let out = command
        .output()
        .await
        .map_err(|e| format!("run git: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!(
            "git {}: {}",
            args.first().copied().unwrap_or_default(),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(dir: &Path, script: &str) {
        let status = std::process::Command::new("sh")
            .args(["-c", script])
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .status()
            .unwrap();
        assert!(status.success(), "{script}");
    }

    /// A repository with the app in `app/`, and a commit. Its files are
    /// checked out as they were added, whatever the machine's git converts
    /// line endings to (`core.autocrlf` is on in Git for Windows).
    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        sh(
            dir.path(),
            "git init -q && git config core.autocrlf false && mkdir -p app/orders && printf 'a\\nb\\n' > app/orders/db.ts \
             && echo x > other.txt && git add -A && git commit -qm init",
        );
        dir
    }

    #[tokio::test]
    async fn a_snapshot_sees_unstaged_edits_and_leaves_the_index_alone() {
        let dir = repo();
        let app = dir.path().join("app");
        let repo = Repo::find(&app).await.expect("a git repository");
        assert_eq!(repo.prefix, "app/");
        let before = repo.snapshot().await.unwrap();

        sh(
            dir.path(),
            "printf 'a\\nB\\nc\\n' > app/orders/db.ts && echo new > app/orders/new.ts && echo y > other.txt",
        );
        let after = repo.snapshot().await.unwrap();
        assert_ne!(before, after);

        // Only what is under the service, named from the app root.
        let mut files = repo.diff(&before, &after, "orders").await.unwrap();
        files.sort_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(
            files,
            vec![
                FileChange {
                    path: "orders/db.ts".into(),
                    added: 2,
                    removed: 1
                },
                FileChange {
                    path: "orders/new.ts".into(),
                    added: 1,
                    removed: 0
                },
            ]
        );
        // Nothing was staged.
        let staged = git(dir.path(), &["diff", "--cached", "--name-only"], None)
            .await
            .unwrap();
        assert_eq!(staged.trim(), "");
        // The snapshots are kept from being collected.
        let log = git(dir.path(), &["log", "--format=%T", REF], None)
            .await
            .unwrap();
        assert_eq!(
            log.lines().collect::<Vec<_>>(),
            vec![after.as_str(), before.as_str()]
        );

        // Undoing puts the files back as they were, and removes what is new.
        let names: Vec<String> = files.iter().map(|f| f.path.clone()).collect();
        repo.restore(&before, &names).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(app.join("orders/db.ts")).unwrap(),
            "a\nb\n"
        );
        assert!(!app.join("orders/new.ts").exists());
        // What was outside the change stays.
        assert_eq!(
            std::fs::read_to_string(dir.path().join("other.txt")).unwrap(),
            "y\n"
        );
    }

    #[tokio::test]
    async fn a_directory_outside_any_repository_has_no_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Repo::find(dir.path()).await.is_none());
    }
}
