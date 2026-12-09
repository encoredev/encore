//! Running git, for the commands that need to.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Something that went wrong running git.
#[derive(Debug, thiserror::Error)]
pub enum GitError {
    #[error("could not run git {command}: {source}")]
    NotRun {
        command: String,
        #[source]
        source: std::io::Error,
    },

    /// Git ran and exited non-zero.
    ///
    /// `code` is carried so a caller can act on it, but only where git actually
    /// documents one. `git config` does: "the section or key is invalid
    /// (ret=1)", in a list it calls partial. Most of git does not — `rev-parse`
    /// promises only "non-zero status" — and 128 being its fatal-error code is a
    /// convention, not a contract. Treat an undocumented code as an
    /// observation, not a guarantee, and prefer asking a second question over
    /// leaning on one. `None` when a signal killed it.
    #[error("git {command} failed: {message}")]
    Failed {
        command: String,
        code: Option<i32>,
        message: String,
    },
}

/// How long to let a git command that talks to a network run.
///
/// Every other git command here is local — config, rev-parse, init — and answers
/// at once. Asking a *remote* what it holds is different: DNS, TCP and TLS can
/// each stall for as long as they like, and none of that is worth a hung
/// `encore platform link`. Not knowing costs only the plainer behaviour.
const REMOTE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// How often to look in on a running remote command.
const REMOTE_POLL: std::time::Duration = std::time::Duration::from_millis(50);

/// What a repository we do not have said when asked what it holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Remote {
    /// It answered. `empty` when it advertised no branches at all — a repository
    /// that exists and has never been pushed to.
    Answered { empty: bool },
    /// It did not: no network, no credentials, no such repository, or an answer
    /// that took too long. Those are indistinguishable from here, and they all
    /// mean the same thing — nothing was learned.
    Silent,
}

/// The ssh command to probe with: whatever this machine is configured to use,
/// plus the options that keep it from asking questions.
///
/// ssh reads a passphrase and a host-key confirmation from `/dev/tty` directly,
/// so without `BatchMode` a question nobody asked for appears in the middle of
/// `encore platform link` and waits. It turns "would interrupt" into "did not
/// work", which is an answer the caller can act on.
///
/// Appended rather than substituted: `GIT_SSH_COMMAND` overrides
/// `core.sshCommand`, which is how a deploy key is usually configured, and ssh
/// takes the first value given for an option — so anything already there wins.
fn ssh_command(dir: &Path) -> String {
    let configured = std::env::var("GIT_SSH_COMMAND").ok().or_else(|| {
        // `git config --get` exits 1 for a key that is not set, which is one of
        // the few exit codes git documents.
        match run(dir, &["config", "--get", "core.sshCommand"]) {
            Ok(value) if !value.is_empty() => Some(value),
            _ => None,
        }
    });

    let base = configured.unwrap_or_else(|| "ssh".to_owned());
    format!("{base} -oBatchMode=yes -oConnectTimeout=5")
}

/// Asks a repository what branches it has, without cloning it and without ever
/// stopping to ask a human anything.
///
/// `git ls-remote --exit-code` is the whole of it, and its exit code is the
/// answer rather than its output: 2 is git's documented "no matching refs",
/// against a 0 that means it reached the remote. So nothing is read from the
/// pipe, which is also what keeps a repository with more branches than a pipe
/// buffer holds from deadlocking this.
///
/// Prompts are turned off first (see [`ssh_command`]), and the timeout is the
/// backstop for the credential helpers that cannot be talked out of asking.
pub fn inspect_remote(dir: &Path, url: &str) -> Remote {
    use std::process::Stdio;

    let mut command = Command::new("git");
    command
        .args(["ls-remote", "--exit-code", "--heads", url])
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    command.env("GIT_SSH_COMMAND", ssh_command(dir));

    let Ok(mut child) = command.spawn() else {
        return Remote::Silent;
    };

    let deadline = std::time::Instant::now() + REMOTE_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return match status.code() {
                    Some(0) => Remote::Answered { empty: false },
                    Some(2) => Remote::Answered { empty: true },
                    // Anything else is git failing to talk to the remote, which
                    // is not the same as the remote having nothing.
                    _ => Remote::Silent,
                };
            }
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(REMOTE_POLL);
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Remote::Silent;
            }
        }
    }
}

/// Runs git in `dir` and returns its stdout, trimmed.
///
/// `dir` need not be a repository root: git walks up to find one, which is what
/// makes [`repo_root`] work.
pub fn run(dir: &Path, args: &[&str]) -> Result<String, GitError> {
    let command = args.first().copied().unwrap_or_default().to_owned();

    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .map_err(|source| GitError::NotRun {
            command: command.clone(),
            source,
        })?;

    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned());
    }

    // The first line only: git's later lines are advice aimed at a terminal, and
    // this string ends up inside a one-line warning or error.
    let stderr = String::from_utf8_lossy(&output.stderr);
    Err(GitError::Failed {
        command,
        code: output.status.code(),
        message: stderr
            .trim()
            .lines()
            .next()
            .unwrap_or("no output")
            .to_owned(),
    })
}

/// Whether `start` or any ancestor directory contains an entry named `name`.
///
/// `.git` may be a directory in the main worktree or a file in a linked one, so
/// this only asks whether the entry exists.
pub fn has_ancestor(start: &Path, name: &str) -> bool {
    start.ancestors().any(|dir| dir.join(name).exists())
}

/// Whether a repository exists at or above `dir`, according to the filesystem.
fn repository_present(dir: &Path) -> bool {
    has_ancestor(dir, ".git")
}

/// The root of the working tree `dir` sits in, or `None` if it is not in one.
pub fn repo_root(dir: &Path) -> Result<Option<PathBuf>, GitError> {
    match run(dir, &["rev-parse", "--show-toplevel"]) {
        Ok(path) => Ok(Some(PathBuf::from(path))),
        Err(err @ GitError::Failed { .. }) if repository_present(dir) => Err(err),
        Err(GitError::Failed { .. }) => Ok(None),
        Err(err) => Err(err),
    }
}

/// Whether `HEAD` resolves to a commit.
pub fn has_commits(dir: &Path) -> Result<bool, GitError> {
    match run(dir, &["rev-parse", "--verify", "--quiet", "HEAD"]) {
        Ok(_) => Ok(true),
        Err(GitError::Failed { .. }) if repository_present(dir) => Ok(false),
        Err(err) => Err(err),
    }
}

/// Whether the current branch has an upstream configured. Without one, git's
/// default `push.default` refuses a bare `git push <remote>`.
pub fn has_upstream(dir: &Path) -> bool {
    let Ok(branch) = run(dir, &["symbolic-ref", "--short", "HEAD"]) else {
        return false;
    };
    run(
        dir,
        &["config", "--get", &format!("branch.{branch}.remote")],
    )
    .is_ok()
}

/// Sets the current branch's upstream to the branch of the same name on
/// `remote`, which need not exist there yet. Returns the branch name.
pub fn set_upstream(dir: &Path, remote: &str) -> Result<String, GitError> {
    let branch = run(dir, &["symbolic-ref", "--short", "HEAD"])?;
    run(dir, &["config", &format!("branch.{branch}.remote"), remote])?;
    run(
        dir,
        &[
            "config",
            &format!("branch.{branch}.merge"),
            &format!("refs/heads/{branch}"),
        ],
    )?;
    Ok(branch)
}

/// Every configured remote and its URL.
///
/// Read from config rather than parsed out of `git remote -v`, which lists each
/// remote twice — once for fetch and once for push — and formats for people.
pub fn remotes(dir: &Path) -> Result<Vec<(String, String)>, GitError> {
    let listing = match run(dir, &["config", "--get-regexp", r"^remote\..*\.url$"]) {
        Ok(listing) => listing,
        // The one exit code git documents here: `ret=1` is "the section or key
        // is invalid", which for a fixed and valid regex can only mean nothing
        // matched — a repository with no remotes. The documented list is
        // explicitly partial, so everything else propagates rather than being
        // read as "no remotes" and having `ensure` add one blind.
        Err(GitError::Failed { code: Some(1), .. }) => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };

    Ok(listing.lines().filter_map(parse_remote_line).collect())
}

/// Turns `remote.<name>.url <url>` into its two halves.
///
/// Split at the first space: a config key cannot contain one, and a URL can.
/// The name is whatever sits between the fixed prefix and suffix, so a remote
/// called `foo.bar` survives being read back.
fn parse_remote_line(line: &str) -> Option<(String, String)> {
    let (key, url) = line.split_once(' ')?;
    let name = key.strip_prefix("remote.")?.strip_suffix(".url")?;
    (!name.is_empty()).then(|| (name.to_owned(), url.to_owned()))
}

/// Version-control markers that mean "this is already somebody's repository".
///
/// Wider than the `.git`/`.jj` pair the daemon cares about, because the question
/// here is only whether to create a repository — and running `git init` on top
/// of a Mercurial or Subversion checkout would be worse than doing nothing.
pub const VCS_MARKERS: &[&str] = &[".git", ".jj", ".hg", ".svn"];

/// Runs `git init` in `dir` unless it is already under version control.
///
/// `Ok(true)` when a repository was created and `Ok(false)` when one was
/// already there. Never commits: a repository we did not create is not ours to
/// write history into.
pub fn ensure_repository(dir: &Path) -> Result<bool, GitError> {
    if let Some(marker) = VCS_MARKERS.iter().find(|marker| has_ancestor(dir, marker)) {
        tracing::debug!(
            marker,
            "already under version control; not running git init"
        );
        return Ok(false);
    }

    run(dir, &["init", "--quiet"])?;
    Ok(true)
}

#[cfg(test)]
pub(crate) mod test_repo {
    use super::*;

    /// A git repository in a temporary directory.
    ///
    /// A real one, not a fixture: what these functions do is talk to git, so a
    /// stand-in for git would test nothing.
    pub struct Repo {
        pub dir: tempfile::TempDir,
    }

    impl Repo {
        pub fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            run(dir.path(), &["init", "--quiet"]).unwrap();
            Self { dir }
        }

        pub fn path(&self) -> &Path {
            self.dir.path()
        }

        pub fn git(&self, args: &[&str]) -> String {
            run(self.path(), args).unwrap()
        }

        /// Makes a commit, so `HEAD` resolves.
        pub fn commit(&self) {
            std::fs::write(self.path().join("file"), "x").unwrap();
            self.git(&["add", "--all"]);
            // Identity on the command line, so the test does not depend on
            // whatever the machine running it has configured.
            self.git(&[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@encore.dev",
                "commit",
                "--quiet",
                "--message",
                "commit",
            ]);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_configured_ssh_command_is_added_to_rather_than_replaced() {
        // The per-repository ssh command a deploy key is configured through.
        // Discarding it would have made ssh fail here and told us, wrongly, that
        // this machine cannot use ssh.
        let repo = test_repo::Repo::new();
        repo.git(&["config", "core.sshCommand", "ssh -i /keys/deploy"]);

        let command = ssh_command(repo.path());

        assert!(command.starts_with("ssh -i /keys/deploy"), "{command}");
        assert!(command.contains("-oBatchMode=yes"), "{command}");
    }

    #[test]
    fn an_unconfigured_one_is_plain_ssh_that_will_not_ask() {
        let repo = test_repo::Repo::new();

        assert_eq!(
            ssh_command(repo.path()),
            "ssh -oBatchMode=yes -oConnectTimeout=5"
        );
    }

    #[test]
    fn a_repository_with_no_branches_reads_as_empty() {
        // What a repository created on GitHub a moment ago looks like, and the
        // whole reason for asking: adopting one deploys nothing, and pushing to
        // it cannot conflict with anything.
        let empty = test_repo::Repo::new();
        let asker = test_repo::Repo::new();

        assert_eq!(
            inspect_remote(asker.path(), &empty.path().to_string_lossy()),
            Remote::Answered { empty: true }
        );
    }

    #[test]
    fn a_repository_with_a_branch_does_not() {
        let full = test_repo::Repo::new();
        full.commit();
        let asker = test_repo::Repo::new();

        assert_eq!(
            inspect_remote(asker.path(), &full.path().to_string_lossy()),
            Remote::Answered { empty: false }
        );
    }

    #[test]
    fn a_repository_that_does_not_answer_says_nothing_either_way() {
        // The case every caller has to treat as "no information": absent, or
        // present behind credentials we do not have. Git cannot tell them apart
        // and neither can we.
        let asker = test_repo::Repo::new();
        let nowhere = asker.path().join("no-such-repository");

        assert_eq!(
            inspect_remote(asker.path(), &nowhere.to_string_lossy()),
            Remote::Silent
        );
    }

    use super::test_repo::Repo;
    use super::*;

    #[test]
    fn a_failing_command_is_told_apart_from_a_missing_git() {
        let repo = Repo::new();
        let err = run(repo.path(), &["rev-parse", "--verify", "nope"]).unwrap_err();
        assert!(matches!(err, GitError::Failed { .. }), "{err:?}");
        assert!(
            err.to_string().starts_with("git rev-parse failed:"),
            "{err}"
        );
    }

    #[test]
    fn the_repository_root_is_found_from_a_subdirectory() {
        let repo = Repo::new();
        let sub = repo.path().join("services").join("api");
        std::fs::create_dir_all(&sub).unwrap();

        let root = repo_root(&sub).unwrap().unwrap();
        // Compared canonically: macOS puts temporary directories behind a
        // symlink, so git reports the resolved path and the tempdir does not.
        assert_eq!(
            encore_lib::paths::canonicalize(&root).unwrap(),
            encore_lib::paths::canonicalize(repo.path()).unwrap()
        );
    }

    #[test]
    fn a_directory_outside_a_repository_has_no_root() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(repo_root(tmp.path()).unwrap(), None);
    }

    #[test]
    fn a_repository_git_refuses_is_an_error_not_an_absence() {
        // A `.git` pointing nowhere stands in for the real cases — dubious
        // ownership, unreadable objects — which all fail the same way, exit 128.
        // Reporting "no repository" here would send the caller off to `git init`
        // on top of somebody's repository.
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(".git"), "gitdir: /nonexistent\n").unwrap();

        let err = repo_root(tmp.path()).unwrap_err();
        assert!(matches!(err, GitError::Failed { .. }), "{err:?}");
    }

    #[test]
    fn the_documented_config_exit_code_is_the_one_relied_on() {
        // `remotes` reads `ret=1` as "nothing matched" — the only exit code git
        // documents for `config`, and the one real dependency this module has on
        // git's numbering. Pinned so a change shows up here rather than as a
        // repository whose remotes quietly read as absent.
        let repo = Repo::new();
        let err = run(
            repo.path(),
            &["config", "--get-regexp", r"^remote\..*\.url$"],
        )
        .unwrap_err();

        assert!(
            matches!(err, GitError::Failed { code: Some(1), .. }),
            "{err:?}"
        );
    }

    #[test]
    fn a_fresh_repository_has_no_commits() {
        let repo = Repo::new();
        assert!(!has_commits(repo.path()).unwrap());

        repo.commit();
        assert!(has_commits(repo.path()).unwrap());
    }

    #[test]
    fn no_repository_at_all_is_not_the_same_as_no_commits() {
        // Outside a repository git exits 128, not 1. Answering `false` would be
        // asserting something about a repository that was never read.
        let tmp = tempfile::tempdir().unwrap();
        let err = has_commits(tmp.path()).unwrap_err();
        assert!(
            matches!(
                err,
                GitError::Failed {
                    code: Some(128),
                    ..
                }
            ),
            "{err:?}"
        );
    }

    #[test]
    fn a_repository_with_no_remotes_lists_none() {
        // Exit code 1 from `config --get-regexp`, which must not read as failure.
        let repo = Repo::new();
        assert_eq!(remotes(repo.path()).unwrap(), Vec::new());
    }

    #[test]
    fn every_remote_is_listed_with_its_url() {
        let repo = Repo::new();
        repo.git(&[
            "remote",
            "add",
            "origin",
            "https://github.com/fredr/shop.git",
        ]);
        repo.git(&["remote", "add", "encore", "encore://shop-a4b2"]);

        let mut found = remotes(repo.path()).unwrap();
        found.sort();
        assert_eq!(
            found,
            vec![
                ("encore".to_owned(), "encore://shop-a4b2".to_owned()),
                (
                    "origin".to_owned(),
                    "https://github.com/fredr/shop.git".to_owned()
                ),
            ]
        );
    }

    #[test]
    fn a_remote_name_containing_a_dot_survives_being_read_back() {
        // `remote.foo.bar.url` has to split at the *last* `.url`, not the first
        // dot, or the name comes back truncated.
        let repo = Repo::new();
        repo.git(&["remote", "add", "foo.bar", "encore://shop-a4b2"]);

        assert_eq!(
            remotes(repo.path()).unwrap(),
            vec![("foo.bar".to_owned(), "encore://shop-a4b2".to_owned())]
        );
    }

    #[test]
    fn a_url_containing_a_space_is_kept_whole() {
        let repo = Repo::new();
        repo.git(&["config", "remote.odd.url", "/tmp/a path/repo.git"]);

        assert_eq!(
            remotes(repo.path()).unwrap(),
            vec![("odd".to_owned(), "/tmp/a path/repo.git".to_owned())]
        );
    }

    #[test]
    fn a_malformed_config_line_is_skipped_rather_than_guessed_at() {
        assert_eq!(
            parse_remote_line("remote.origin.url https://x"),
            Some(("origin".into(), "https://x".into()))
        );
        for line in [
            "",
            "remote.origin.url",         // no value
            "branch.main.remote origin", // not a remote url
            "remote..url https://x",     // no name
            "remote.origin.pushurl https://x",
        ] {
            assert_eq!(parse_remote_line(line), None, "{line:?}");
        }
    }

    #[test]
    fn a_repository_is_created_only_where_there_is_none() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(ensure_repository(tmp.path()).unwrap());
        assert!(tmp.path().join(".git").exists());

        // Idempotent: the second call finds the marker it just made.
        assert!(!ensure_repository(tmp.path()).unwrap());
    }

    #[test]
    fn any_version_control_marker_counts_as_a_repository() {
        for marker in VCS_MARKERS {
            let tmp = tempfile::tempdir().unwrap();
            std::fs::create_dir(tmp.path().join(marker)).unwrap();
            assert!(
                !ensure_repository(tmp.path()).unwrap(),
                "{marker} should count as version control"
            );
        }
    }

    #[test]
    fn a_repository_above_the_directory_counts_as_one() {
        // An app in a subfolder is versioned by the repository around it, so
        // there is nothing to create.
        let repo = Repo::new();
        let sub = repo.path().join("services");
        std::fs::create_dir(&sub).unwrap();

        assert!(!ensure_repository(&sub).unwrap());
        assert!(!sub.join(".git").exists());
    }
}
