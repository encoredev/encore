//! `encore deploy new` — asking Encore Cloud to roll something out.
//!
//! One request, and the deploy then happens on the platform: nothing is built
//! or uploaded here. What it hands back is a dashboard URL, which is where the
//! rollout can be watched — or, with `--wait`, the command watches it itself,
//! as `encore deploy wait` does.
//!
//! The platform deploys what its git remote already has, so both `--commit` and
//! `--branch` name something it must be able to find — which is why "cannot
//! find commit" is a normal outcome and its advice is to push. Naming neither
//! is refused rather than defaulted to `HEAD`, which is frequently not what the
//! remote has.
//!
//! # Nothing is assumed about this directory
//!
//! `--app` names the app, so this may be running anywhere: a CI job with no
//! checkout, or somebody else's repository. Git is consulted only when the
//! `encore.app.json` here holds the very id being deployed — two repositories can
//! both answer git's questions, and the wrong one answers just as confidently.
//!
//! That is also what the unpushed-work warning rests on. `--branch` is the one
//! silent way to deploy the wrong thing: an unknown commit is refused outright,
//! but a branch the platform has an older version of deploys happily. So the
//! local repository is asked whether it is ahead, and says so on stderr —
//! advisory only, since the deploy may well be intended. The remote is not
//! contacted, so the wording claims only that *you* have not pushed.

use std::path::{Path, PathBuf};

use clap::{Args, ValueEnum};
use console::Style;
use encore_lib::paths::find_app_root;
use encore_platform::app as cloud_app;
use encore_platform::env as cloud_env;
use encore_platform::rollout::{self as cloud_rollout, Overrides, Rollout, Source};
use encore_platform::{GitHubLink, PlatformError};

use super::DeployError;
use super::follow;
use crate::located::Located;
use crate::platform::remote::{self, NAME, ORIGIN};
use crate::report::{Out, Streams};
use crate::session::Session;

/// The arguments `encore deploy new` takes.
#[derive(Debug, Clone, Args)]
#[command(group(
    clap::ArgGroup::new("version")
        .required(true)
        .args(["commit", "branch", "redeploy"])
))]
pub struct New {
    /// App to deploy (defaults to the app in the current directory)
    #[arg(long, value_name = "SLUG")]
    pub app: Option<String>,

    /// Environment to deploy to
    ///
    /// Accepts an environment name or ID as shown in the Platform Dashboard.
    /// Required because an app's primary environment is typically production.
    #[arg(short, long, value_name = "NAME")]
    pub env: String,

    /// Commit to deploy
    ///
    /// Accepts a full 40-character SHA anywhere. Inside the app's git checkout,
    /// any git commit reference (`HEAD`, a short SHA, a tag) is also accepted.
    /// The commit must already be pushed, since the Encore Platform deploys from its remote.
    #[arg(long, value_name = "COMMIT")]
    pub commit: Option<String>,

    /// Branch to deploy at its latest pushed commit
    #[arg(long, value_name = "NAME")]
    pub branch: Option<String>,

    /// Redeploy the commit currently running in the environment
    #[arg(long)]
    pub redeploy: bool,

    /// Skip running tests during the build
    #[arg(long)]
    pub skip_tests: bool,

    /// Build from scratch without cached build artifacts
    #[arg(long)]
    pub force_rebuild: bool,

    /// Restart and re-release all services, even unchanged ones
    #[arg(long)]
    pub force_redeploy: bool,

    /// Follow the deploy until it finishes and exit non-zero on failure
    #[arg(long)]
    pub wait: bool,

    /// Stream deploy logs as it runs (implies --wait)
    ///
    /// With --format json, logs are written to stderr so stdout contains only JSON.
    #[arg(long)]
    pub logs: bool,

    /// Stop waiting after this duration when using --wait (e.g. `90s`, `20m`, `1h`); the deploy continues in the background
    #[arg(long, value_name = "DURATION", value_parser = crate::run_log::parse_since)]
    pub timeout: Option<std::time::Duration>,

    /// Output format
    #[arg(short, long, value_enum, default_value_t = Format::Text)]
    pub format: Format,
}

/// How a deploy is reported, by every `encore deploy` command that has a
/// `--format`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum Format {
    /// Human-readable text
    #[default]
    Text,
    /// Machine-readable JSON
    Json,
}

/// What starts a rollout.
///
/// A trait so the command can be tested without a platform: the interesting
/// behaviour is how a refusal is explained and how the result is rendered.
trait Platform {
    fn start(
        &self,
        app: &str,
        env: &str,
        source: Source<'_>,
        overrides: &Overrides,
    ) -> Result<Rollout, PlatformError>;

    /// Every environment the app has.
    ///
    /// Asked only to explain a refusal, so a deploy that works never pays for
    /// it — see [`refused`].
    fn envs(&self, app: &str) -> Result<Vec<String>, PlatformError>;

    /// How the app is connected to GitHub, if it is. Read-only, unlike its
    /// neighbours `begin_github_link` and `widen_github_link`.
    fn github_link(&self, app: &str) -> Result<GitHubLink, PlatformError>;
}

impl Platform for Session {
    fn start(
        &self,
        app: &str,
        env: &str,
        source: Source<'_>,
        overrides: &Overrides,
    ) -> Result<Rollout, PlatformError> {
        self.runtime.block_on(cloud_rollout::start(
            &self.client,
            &self.token,
            app,
            env,
            source,
            overrides,
        ))
    }

    fn github_link(&self, app: &str) -> Result<GitHubLink, PlatformError> {
        self.runtime
            .block_on(cloud_app::github_link(&self.client, &self.token, app))
    }

    fn envs(&self, app: &str) -> Result<Vec<String>, PlatformError> {
        self.runtime
            .block_on(cloud_env::names(&self.client, &self.token, app))
    }
}

/// Runs `encore deploy new`.
pub fn run(args: New) -> anyhow::Result<()> {
    let cwd = std::env::current_dir()?;
    match execute(&cwd, &args) {
        Ok(()) => Ok(()),
        Err(err) => crate::report::fail(&err),
    }
}

/// Resolves the app, connects, and starts the rollout.
fn execute(cwd: &Path, args: &New) -> Result<(), DeployError> {
    // Both resolved before connecting: a malformed SHA, or a directory that is
    // not a linked app, should not need a network round trip to find out.
    let target = target_of(cwd, args)?;
    let args = &resolved(&target, args)?;
    let source = source_of(args)?;

    let cloud = Session::connect::<DeployError>()?;

    // After connecting, because it asks the platform which remote is even
    // relevant, but before the deploy, so the warning does not arrive
    // underneath the URL it contradicts.
    let mut out = Streams::detect();
    if let Some(warning) = unpushed_work(&target, source, &cloud) {
        out.warn(&warning);
    }

    let rollout = execute_with(
        &target.app,
        args,
        source,
        &cloud,
        &mut out,
        crate::term::colors_enabled_stdout(),
    )?;
    if !args.waits() {
        return Ok(());
    }
    let options = super::wait::options(args.logs, args.format, args.timeout);
    let rollout = follow::follow(&target.app, rollout, options, &cloud, &mut out)?;
    super::wait::conclude(&target.app, &rollout, args.format, &cloud, &mut out)
}

impl New {
    /// Whether the command follows the deploy rather than returning once it
    /// has started.
    fn waits(&self) -> bool {
        self.wait || self.logs
    }
}

/// The app to deploy, and what this directory is to it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    app: String,
    /// The repository root, set only when this directory is a checkout of
    /// [`app`](Target::app) itself. `None` when it is not, or when there is no
    /// repository at all — both mean nothing git says applies.
    checkout: Option<PathBuf>,
}

/// Which app to deploy, and whether git has standing to say anything about it.
///
/// The `encore.app.json` here is read even when `--app` names the app outright: it
/// is the only thing that can establish this directory as that app's checkout.
/// Being outside an app is then not an error — `--app` exists so a deploy need
/// not be run from one.
fn target_of(cwd: &Path, args: &New) -> Result<Target, DeployError> {
    let local = local_app_id(cwd);

    let Some(app) = args.app.clone() else {
        // Nothing else named it, so this directory has to — and the two ways
        // of failing are worth telling apart.
        find_app_root(cwd)?;
        let app = local.ok_or(DeployError::NotLinked)?;
        return Ok(Target {
            app,
            checkout: crate::git::repo_root(cwd).ok().flatten(),
        });
    };

    let ours = local.is_some_and(|id| id == app);
    Ok(Target {
        app,
        checkout: ours
            .then(|| crate::git::repo_root(cwd).ok().flatten())
            .flatten(),
    })
}

/// The cloud id of the app this directory belongs to, if any.
fn local_app_id(cwd: &Path) -> Option<String> {
    Located::find::<DeployError>(cwd).ok()?.app_id
}

/// What to deploy. clap has already refused neither and both.
fn source_of(args: &New) -> Result<Source<'_>, DeployError> {
    if let Some(commit) = &args.commit {
        check_commit(commit)?;
        return Ok(Source::Commit(commit));
    }
    if args.redeploy {
        return Ok(Source::Running);
    }
    let branch = args.branch.as_deref().ok_or(DeployError::NoSource)?;
    Ok(Source::Branch(branch))
}

/// The overrides the flags ask for.
fn overrides_of(args: &New) -> Overrides {
    Overrides {
        skip_tests: args.skip_tests,
        force_rebuild: args.force_rebuild,
        force_redeploy: args.force_redeploy,
    }
}

/// `args` with its `--commit` as the full SHA the platform needs.
///
/// A full SHA is taken as it is, so a CI job with no checkout needs no git.
/// Anything else is git's to resolve, and only in the app's own checkout:
/// another repository would answer just as confidently, with a commit of
/// something else.
fn resolved(target: &Target, args: &New) -> Result<New, DeployError> {
    let mut args = args.clone();
    let Some(commit) = args.commit.as_deref() else {
        return Ok(args);
    };
    if check_commit(commit).is_ok() {
        return Ok(args);
    }
    let unusable = || DeployError::UnusableCommit {
        commit: commit.to_owned(),
    };
    let Some(root) = &target.checkout else {
        return Err(unusable());
    };
    // Not an option, however it is spelled.
    if commit.starts_with('-') {
        return Err(unusable());
    }
    let sha = crate::git::run(
        root,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{commit}^{{commit}}"),
        ],
    )
    .map_err(|_| DeployError::UnknownCommit {
        commit: commit.to_owned(),
    })?;
    args.commit = Some(sha.trim().to_owned());
    Ok(args)
}

/// The length of a whole SHA-1.
const SHA_LEN: usize = 40;

/// Checks a commit is a whole SHA, the only form the platform matches.
///
/// Anything else is either expanded by [`resolved`], in the app's own
/// checkout, or refused: run with `--app` from elsewhere, there is no
/// repository whose word on an abbreviation counts.
fn check_commit(commit: &str) -> Result<(), DeployError> {
    if commit.len() == SHA_LEN && commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(());
    }
    Err(DeployError::UnusableCommit {
        commit: commit.to_owned(),
    })
}

/// Where an app's code has to reach before a deploy can see it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Deploys {
    /// By push to the `encore` remote, which is Encore Cloud's own git.
    ToEncoreCloud,
    /// From a connected GitHub repository, which `origin` points at.
    ToGitHub,
}

impl Deploys {
    /// The git remote the code travels through.
    fn remote(self) -> &'static str {
        match self {
            Deploys::ToEncoreCloud => NAME,
            Deploys::ToGitHub => ORIGIN,
        }
    }

    fn destination(self) -> &'static str {
        match self {
            Deploys::ToEncoreCloud => "the Encore Platform",
            Deploys::ToGitHub => "GitHub",
        }
    }
}

/// What this clone has that the deploy will not include.
fn unpushed_work(target: &Target, source: Source<'_>, platform: &dyn Platform) -> Option<String> {
    // Only deploys via branch name can deploy something unexpected
    let Source::Branch(branch) = source else {
        return None;
    };

    let root = target.checkout.as_ref()?;
    let deploys = deploys_from(root, &target.app, platform)?;

    let ahead = ahead_of_remote(root, deploys.remote(), branch)?;
    let dirty = uncommitted_on(root, branch);
    describe(branch, deploys, ahead, dirty)
}

/// How Encore Cloud gets this app's code.
fn deploys_from(root: &Path, app: &str, platform: &dyn Platform) -> Option<Deploys> {
    match platform.github_link(app) {
        Ok(link) if link.linked => {
            points_at(&origin_url(root)?, &link).then_some(Deploys::ToGitHub)
        }
        // Confirmed not connected to GitHub, so it deploys by push.
        Ok(_) => encore_remote(root, app).then_some(Deploys::ToEncoreCloud),
        // The platform would not say; fallback to reading the remote in git
        Err(_) if encore_remote(root, app) => Some(Deploys::ToEncoreCloud),
        Err(_) => origin_url(root).map(|_| Deploys::ToGitHub),
    }
}

/// Whether the repository has an `encore` remote for *this* app — the URL
/// carries the app id, so one naming a different app is rejected.
fn encore_remote(root: &Path, app: &str) -> bool {
    matches!(
        remote::existing(root),
        Ok(remote::Existing::Encore { ref app_id, .. }) if app_id == app
    )
}

/// The URL of the `origin` remote, if the repository has one. Read from the
/// remote itself, so a `refs/remotes/origin/...` outliving the remote it came
/// from cannot stand in for one.
fn origin_url(root: &Path) -> Option<String> {
    crate::git::remotes(root)
        .ok()?
        .into_iter()
        .find(|(name, _)| name == ORIGIN)
        .map(|(_, url)| url)
}

/// Whether `url` is the repository the app is connected to.
///
/// The host comes from the link rather than being assumed to be github.com:
/// `owner/name` on an Enterprise host is not `owner/name` on github.com.
/// Compared case-insensitively, which is how GitHub treats both.
fn points_at(url: &str, link: &GitHubLink) -> bool {
    const GITHUB: &str = "github.com";
    let Some((host, owner, name)) = remote::repo_in(url) else {
        return false;
    };
    let expected = if link.github_host.is_empty() {
        GITHUB
    } else {
        &link.github_host
    };
    host.eq_ignore_ascii_case(expected)
        && owner.eq_ignore_ascii_case(&link.owner)
        && name.eq_ignore_ascii_case(&link.name)
}

/// How many commits `branch` has that `<remote>/<branch>` does not.
///
/// `None` when there is no such remote-tracking ref, or no such local branch —
/// a branch that only exists on the remote is perfectly deployable, and this
/// clone has nothing to say about it.
fn ahead_of_remote(root: &Path, remote: &str, branch: &str) -> Option<usize> {
    let range = format!("{remote}/{branch}..{branch}");
    let count = crate::git::run(root, &["rev-list", "--count", &range]).ok()?;
    count.parse().ok()
}

/// Whether `branch` is checked out with modifications to tracked files.
///
/// Edits belong to whatever `HEAD` is, so they say nothing about deploying some
/// other branch. Untracked files are excluded: true that they will not deploy,
/// but not news, and build output would otherwise warn on every deploy.
fn uncommitted_on(root: &Path, branch: &str) -> bool {
    let on = crate::git::run(root, &["rev-parse", "--abbrev-ref", "HEAD"]);
    if on.ok().as_deref() != Some(branch) {
        return false;
    }
    crate::git::run(root, &["status", "--porcelain", "--untracked-files=no"])
        .is_ok_and(|changes| !changes.is_empty())
}

/// The warning, or `None` when there is nothing to warn about.
fn describe(branch: &str, deploys: Deploys, ahead: usize, dirty: bool) -> Option<String> {
    let commits = match ahead {
        0 => None,
        1 => Some("1 unpushed commit".to_owned()),
        n => Some(format!("{n} unpushed commits")),
    };
    let changes = dirty.then_some("uncommitted changes");

    // `it`/`they` to agree with whatever is being described, and committing is
    // part of the remedy only when something is uncommitted.
    let (what, subject, fix) = match (commits, changes) {
        (None, None) => return None,
        (Some(commits), None) if ahead == 1 => (commits, "it", "push it"),
        (Some(commits), None) => (commits, "they", "push them"),
        (None, Some(changes)) => (changes.to_owned(), "they", "commit and push"),
        (Some(commits), Some(changes)) => (
            format!("{commits} and {changes}"),
            "they",
            "commit and push",
        ),
    };
    Some(format!(
        "you have {what} on {branch} — {subject} will not be deployed unless you \
         {fix} to {}",
        deploys.destination(),
    ))
}

/// Starts the rollout and reports where to watch it.
fn execute_with(
    app: &str,
    args: &New,
    source: Source<'_>,
    platform: &dyn Platform,
    out: &mut dyn Out,
    styled: bool,
) -> Result<Rollout, DeployError> {
    let rollout = platform
        .start(app, &args.env, source, &overrides_of(args))
        .map_err(|err| refused(app, args, platform, err))?;

    let url = rollout.url(app);
    match args.format {
        // Following it ends in one object saying how it went, which is the
        // one stdout should hold.
        Format::Json if args.waits() => {}
        Format::Text => {
            let bold = Style::new().bold().force_styling(styled);
            // Set apart by blank lines, matching the Go CLI: the URL is the one
            // thing worth taking from the output.
            out.line(&format!("\n{} {url}\n", bold.apply_to("Started Deploy:")));
        }
        Format::Json => {
            // The keys the Go CLI emits; `--format json` exists to be parsed,
            // so renaming one breaks whatever is parsing it.
            let object = serde_json::json!({
                "id": rollout.short_id(),
                "env": rollout.env,
                "app": app,
                "url": url,
            });
            out.line(&object.to_string());
        }
    }
    Ok(rollout)
}

/// Turns a refusal into something the user can act on.
///
/// The platform reports a commit, a branch and an environment it cannot find
/// with one code and one message, telling them apart only by which field it
/// names — so this reads that field rather than the message.
///
/// A mistyped environment costs one extra request, to list the names worth
/// suggesting; its own failure is discarded, since a suggestion that cannot be
/// built must not replace the error it was there to improve.
fn refused(app: &str, args: &New, platform: &dyn Platform, err: PlatformError) -> DeployError {
    match err.code() {
        Some("app_not_found") => DeployError::NoSuchApp {
            app: app.to_owned(),
        },
        Some("validation") => match err.invalid_field() {
            Some("commit") => match &args.commit {
                Some(commit) => DeployError::NoSuchCommit {
                    commit: commit.clone(),
                },
                None => DeployError::Platform(err),
            },
            Some("branch") => match &args.branch {
                Some(branch) => DeployError::NoSuchBranch {
                    branch: branch.clone(),
                },
                None => DeployError::Platform(err),
            },
            Some("deploy") if args.redeploy => DeployError::NothingRunning {
                app: app.to_owned(),
                env: args.env.clone(),
            },
            Some("env") => DeployError::NoSuchEnv {
                app: app.to_owned(),
                env: args.env.clone(),
                found: platform.envs(app).unwrap_or_default(),
            },
            // A field this command does not know about names itself better in
            // the platform's own message than a guess would.
            _ => DeployError::Platform(err),
        },
        _ => DeployError::Platform(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::{Collected, Hint};
    use encore_platform::ApiError;
    use std::cell::{Cell, RefCell};

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    /// Records what it was asked to deploy, and answers from a script.
    struct Scripted {
        refuse: RefCell<Option<PlatformError>>,
        /// The environments the app has, or an error to answer the listing
        /// with.
        envs: Result<Vec<String>, ()>,
        /// How the app is linked, or an error to answer the read with.
        link: Result<GitHubLink, ()>,
        asked: RefCell<Vec<(String, String, String)>>,
        /// How many times each was asked for, so a path that must not pay for
        /// the request can prove that it did not.
        env_reads: Cell<usize>,
        link_reads: Cell<usize>,
        /// The overrides the last start was asked for.
        overrides: RefCell<Overrides>,
    }

    /// What the fake answers an unscripted read with.
    fn unavailable() -> PlatformError {
        PlatformError::Api(ApiError {
            status: 503,
            code: "internal".to_owned(),
            detailed_error: String::new(),
            detail: None,
        })
    }

    impl Scripted {
        /// Deploys by push: not connected to GitHub.
        fn accepting() -> Self {
            Scripted {
                refuse: RefCell::new(None),
                envs: Ok(Vec::new()),
                link: Ok(GitHubLink::default()),
                asked: RefCell::new(Vec::new()),
                env_reads: Cell::new(0),
                link_reads: Cell::new(0),
                overrides: RefCell::new(Overrides::default()),
            }
        }

        /// Deploys from GitHub, connected to `owner/name` on `host` — empty
        /// for github.com.
        fn linked_to(owner: &str, name: &str, host: &str) -> Self {
            Scripted {
                link: Ok(GitHubLink {
                    linked: true,
                    owner: owner.to_owned(),
                    name: name.to_owned(),
                    github_host: host.to_owned(),
                    ..GitHubLink::default()
                }),
                ..Self::accepting()
            }
        }

        /// The app has these environments.
        fn having_envs(self, names: &[&str]) -> Self {
            Scripted {
                envs: Ok(names.iter().map(|n| (*n).to_owned()).collect()),
                ..self
            }
        }

        /// The listing cannot be fetched.
        fn envs_unknown(self) -> Self {
            Scripted {
                envs: Err(()),
                ..self
            }
        }

        /// The platform will not say how the app is linked.
        fn link_unknown() -> Self {
            Scripted {
                link: Err(()),
                ..Self::accepting()
            }
        }

        fn refusing(code: &str, field: Option<&str>) -> Self {
            let scripted = Self::accepting();
            *scripted.refuse.borrow_mut() = Some(PlatformError::Api(ApiError {
                status: 400,
                code: code.to_owned(),
                detailed_error: "the platform's own words".to_owned(),
                detail: field.map(|field| serde_json::json!({"field": field})),
            }));
            scripted
        }
    }

    impl Platform for Scripted {
        fn envs(&self, _: &str) -> Result<Vec<String>, PlatformError> {
            self.env_reads.set(self.env_reads.get() + 1);
            self.envs.clone().map_err(|()| unavailable())
        }

        fn github_link(&self, _: &str) -> Result<GitHubLink, PlatformError> {
            self.link_reads.set(self.link_reads.get() + 1);
            self.link.clone().map_err(|()| unavailable())
        }

        fn start(
            &self,
            app: &str,
            env: &str,
            source: Source<'_>,
            overrides: &Overrides,
        ) -> Result<Rollout, PlatformError> {
            let named = match source {
                Source::Commit(sha) => format!("commit:{sha}"),
                Source::Branch(branch) => format!("branch:{branch}"),
                Source::Running => "redeploy".to_owned(),
            };
            *self.overrides.borrow_mut() = overrides.clone();
            self.asked
                .borrow_mut()
                .push((app.to_owned(), env.to_owned(), named));
            if let Some(err) = self.refuse.borrow_mut().take() {
                return Err(err);
            }
            Ok(Rollout {
                id: "roll_00tt2knr".to_owned(),
                // Resolved, the way the platform resolves it — so a caller that
                // echoes back what it asked for is caught.
                env: match env {
                    "@primary" => "prod".to_owned(),
                    named => named.to_owned(),
                },
                ..Rollout::default()
            })
        }
    }

    fn args(env: &str, commit: Option<&str>, branch: Option<&str>, format: Format) -> New {
        New {
            app: None,
            env: env.to_owned(),
            commit: commit.map(str::to_owned),
            branch: branch.map(str::to_owned),
            redeploy: false,
            skip_tests: false,
            force_rebuild: false,
            force_redeploy: false,
            wait: false,
            logs: false,
            timeout: None,
            format,
        }
    }

    fn deploy_into(args: &New, platform: &Scripted) -> (Collected, Result<(), DeployError>) {
        deploy_from(Path::new("/nonexistent"), args, platform)
    }

    /// `cwd` decides only whether this counts as the app's checkout; the tests
    /// that do not care pass a directory with no repository in it.
    fn deploy_from(
        cwd: &Path,
        args: &New,
        platform: &Scripted,
    ) -> (Collected, Result<(), DeployError>) {
        let mut out = Collected::default();
        let target = match target_for(cwd, args) {
            Ok(target) => target,
            Err(err) => return (out, Err(err)),
        };
        let args = &match resolved(&target, args) {
            Ok(args) => args,
            Err(err) => return (out, Err(err)),
        };
        let source = match source_of(args) {
            Ok(source) => source,
            Err(err) => return (out, Err(err)),
        };
        let result = execute_with(&target.app, args, source, platform, &mut out, false).map(drop);
        (out, result)
    }

    /// The target these tests deploy, resolved as `execute` resolves it — but
    /// falling back to a fixed app id, so a test needs an `encore.app.json` only
    /// when it is about one.
    fn target_for(cwd: &Path, args: &New) -> Result<Target, DeployError> {
        match target_of(cwd, args) {
            Ok(target) => Ok(target),
            Err(DeployError::Root(_) | DeployError::NotLinked) => Ok(Target {
                app: "shop-a4b2".to_owned(),
                checkout: None,
            }),
            Err(err) => Err(err),
        }
    }

    /// A repository with one commit, whose SHA is returned.
    fn repo_with_a_commit() -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path();
        for args in [
            vec!["init", "--quiet"],
            vec!["config", "user.email", "t@example.com"],
            vec!["config", "user.name", "T"],
            vec!["commit", "--allow-empty", "--quiet", "-m", "one"],
        ] {
            crate::git::run(at, &args).unwrap();
        }
        let sha = crate::git::run(at, &["rev-parse", "HEAD"]).unwrap();
        (dir, sha)
    }

    #[test]
    fn deploys_a_commit_and_says_where_to_watch_it() {
        let platform = Scripted::accepting();
        let (out, result) = deploy_into(&args("staging", Some(SHA), None, Format::Text), &platform);
        result.unwrap();

        assert_eq!(
            *platform.asked.borrow(),
            vec![(
                "shop-a4b2".to_owned(),
                "staging".to_owned(),
                format!("commit:{SHA}")
            )]
        );
        assert!(out.lines[0].contains("Started Deploy:"));
        assert!(
            out.lines[0].contains("https://app.encore.dev/shop-a4b2/envs/staging/deploys/00tt2knr"),
            "{}",
            out.lines[0]
        );
    }

    #[test]
    fn deploys_a_branch() {
        let platform = Scripted::accepting();
        let (_, result) = deploy_into(
            &args("staging", None, Some("main"), Format::Text),
            &platform,
        );
        result.unwrap();
        assert_eq!(platform.asked.borrow()[0].2, "branch:main");
    }

    /// `--format json` exists to be parsed, so the keys are part of the
    /// contract — and the id is the short form the dashboard uses.
    #[test]
    fn json_carries_the_four_keys_the_go_cli_emits() {
        let platform = Scripted::accepting();
        let (out, result) = deploy_into(&args("prod", Some(SHA), None, Format::Json), &platform);
        result.unwrap();

        let object: serde_json::Value = serde_json::from_str(&out.lines[0]).unwrap();
        assert_eq!(object["id"], "00tt2knr");
        assert_eq!(object["env"], "prod");
        assert_eq!(object["app"], "shop-a4b2");
        assert_eq!(
            object["url"],
            "https://app.encore.dev/shop-a4b2/envs/prod/deploys/00tt2knr"
        );
        // Exactly those four, so a fifth cannot appear unnoticed.
        assert_eq!(object.as_object().unwrap().len(), 4);
    }

    /// The environment is read back from the reply rather than echoed, so
    /// `--env @primary` reports the environment that was actually deployed to
    /// — a URL pointing at `/envs/@primary/deploys/...` would go nowhere.
    #[test]
    fn reports_the_environment_the_platform_resolved() {
        let platform = Scripted::accepting();
        let (out, result) =
            deploy_into(&args("@primary", Some(SHA), None, Format::Json), &platform);
        result.unwrap();

        assert_eq!(platform.asked.borrow()[0].1, "@primary", "sent as given");
        let object: serde_json::Value = serde_json::from_str(&out.lines[0]).unwrap();
        assert_eq!(object["env"], "prod", "reported as resolved");
        assert!(
            object["url"]
                .as_str()
                .unwrap()
                .contains("/envs/prod/deploys/")
        );
    }

    /// Outside the app's checkout, anything but a whole SHA is refused before
    /// it is sent: "cannot find commit — push it first" is bad advice for an
    /// abbreviation or a typo.
    #[test]
    fn anything_but_a_whole_sha_is_refused_before_it_is_sent() {
        let platform = Scripted::accepting();
        for commit in [
            "",
            "0123456",                                   // git's own abbreviation
            "0123456789abcdef0123456789abcdef0123456",   // one short of a SHA
            "0123456789abcdef0123456789abcdef012345678", // one over
            "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",  // right length, not hex
            "HEAD",
            "main",
        ] {
            let (_, result) =
                deploy_into(&args("prod", Some(commit), None, Format::Text), &platform);
            let err = result.unwrap_err();
            assert!(
                matches!(err, DeployError::UnusableCommit { .. }),
                "{commit:?} should be refused"
            );
            assert!(err.hint().unwrap().contains("rev-parse"));
        }
        assert!(platform.asked.borrow().is_empty(), "nothing may be sent");
    }

    /// A whole SHA is sent as it is, and git is never consulted about it.
    #[test]
    fn a_whole_sha_is_sent_untouched() {
        let platform = Scripted::accepting();
        let (_, result) = deploy_into(&args("prod", Some(SHA), None, Format::Text), &platform);
        result.unwrap();
        assert_eq!(platform.asked.borrow()[0].2, format!("commit:{SHA}"));
    }

    /// A whole SHA needs no repository, which is what makes `--app` from CI
    /// work at all.
    #[test]
    fn a_whole_sha_deploys_from_anywhere() {
        let empty = tempfile::tempdir().unwrap();
        let platform = Scripted::accepting();
        let mut args = args("prod", Some(SHA), None, Format::Text);
        args.app = Some("shop-a4b2".to_owned());

        let (_, result) = deploy_from(empty.path(), &args, &platform);
        result.unwrap();
        assert_eq!(platform.asked.borrow()[0].2, format!("commit:{SHA}"));
    }

    /// Uppercase is what `git log --format=%H` prints on some configurations,
    /// and hex is hex.
    #[test]
    fn an_uppercase_sha_is_accepted() {
        check_commit(&SHA.to_uppercase()).unwrap();
    }

    #[test]
    fn a_missing_app_is_named() {
        let platform = Scripted::refusing("app_not_found", None);
        let (_, result) = deploy_into(&args("prod", Some(SHA), None, Format::Text), &platform);
        match result.unwrap_err() {
            DeployError::NoSuchApp { app } => assert_eq!(app, "shop-a4b2"),
            other => panic!("expected a missing app, got {other}"),
        }
    }

    /// The platform sends one code and one message for all three; only the
    /// field it names tells them apart.
    #[test]
    fn the_named_field_decides_which_thing_was_not_found() {
        let commit = args("prod", Some(SHA), None, Format::Text);
        let branch = args("prod", None, Some("main"), Format::Text);

        let (_, result) = deploy_into(&commit, &Scripted::refusing("validation", Some("commit")));
        match result.unwrap_err() {
            DeployError::NoSuchCommit { commit } => assert_eq!(commit, SHA),
            other => panic!("expected a missing commit, got {other}"),
        }

        let (_, result) = deploy_into(&branch, &Scripted::refusing("validation", Some("branch")));
        match result.unwrap_err() {
            DeployError::NoSuchBranch { branch } => assert_eq!(branch, "main"),
            other => panic!("expected a missing branch, got {other}"),
        }

        let (_, result) = deploy_into(&commit, &Scripted::refusing("validation", Some("env")));
        match result.unwrap_err() {
            DeployError::NoSuchEnv { app, env, .. } => {
                assert_eq!((app.as_str(), env.as_str()), ("shop-a4b2", "prod"));
            }
            other => panic!("expected a missing environment, got {other}"),
        }
    }

    /// A mistyped environment gets the same treatment here as it does from
    /// `encore secret set`: the one name it was probably meant to be.
    #[test]
    fn a_mistyped_environment_is_answered_with_the_name_it_probably_meant() {
        let platform =
            Scripted::refusing("validation", Some("env")).having_envs(&["prod", "staging"]);
        let args = args("stging", Some(SHA), None, Format::Text);
        let (_, result) = deploy_into(&args, &platform);

        let err = result.unwrap_err();
        assert!(
            err.to_string().contains(r#"did you mean "staging"?"#),
            "{err}"
        );
        // The message carries the suggestion, so the hint has nothing to add.
        assert_eq!(err.hint(), None);
    }

    /// The listing is one more request that can fail, and a suggestion that
    /// cannot be built must not replace the error it was there to improve.
    #[test]
    fn an_unfetchable_listing_still_reports_the_missing_environment() {
        let platform = Scripted::refusing("validation", Some("env")).envs_unknown();
        let args = args("stging", Some(SHA), None, Format::Text);
        let (_, result) = deploy_into(&args, &platform);

        let err = result.unwrap_err();
        assert!(err.to_string().contains("no environment named"), "{err}");
        assert!(err.to_string().contains("stging"), "{err}");
        // With nothing to name, the dashboard is worth a trip after all.
        assert!(err.hint().unwrap().contains("Dashboard"), "{err:?}");
    }

    /// A deploy that works must not pay for the listing.
    #[test]
    fn the_environments_are_not_listed_when_the_deploy_succeeds() {
        let platform = Scripted::accepting().having_envs(&["prod"]);
        let (_, result) = deploy_into(&args("prod", Some(SHA), None, Format::Text), &platform);
        result.unwrap();
        assert_eq!(platform.env_reads.get(), 0);
    }

    /// A missing commit and a missing branch are both fixed by pushing, which
    /// is the whole point of telling them apart from a bad environment.
    #[test]
    fn a_missing_commit_or_branch_advises_pushing() {
        for (args, platform) in [
            (
                args("prod", Some(SHA), None, Format::Text),
                Scripted::refusing("validation", Some("commit")),
            ),
            (
                args("prod", None, Some("main"), Format::Text),
                Scripted::refusing("validation", Some("branch")),
            ),
        ] {
            let (_, result) = deploy_into(&args, &platform);
            assert!(
                result
                    .unwrap_err()
                    .hint()
                    .unwrap()
                    .contains("push it first")
            );
        }
    }

    /// A field this command has not heard of must keep the platform's own
    /// message rather than become a wrong guess about which flag was at fault.
    #[test]
    fn an_unknown_validation_field_keeps_what_the_platform_said() {
        let platform = Scripted::refusing("validation", Some("region"));
        let (_, result) = deploy_into(&args("prod", Some(SHA), None, Format::Text), &platform);
        let err = result.unwrap_err();
        assert!(matches!(err, DeployError::Platform(_)));
        assert!(err.to_string().contains("the platform's own words"));
    }

    /// Same for a `validation` that names no field at all — the older shape,
    /// and what a new endpoint version could send.
    #[test]
    fn a_validation_with_no_field_keeps_what_the_platform_said() {
        let platform = Scripted::refusing("validation", None);
        let (_, result) = deploy_into(&args("prod", Some(SHA), None, Format::Text), &platform);
        assert!(matches!(result.unwrap_err(), DeployError::Platform(_)));
    }

    /// Anything else is passed through, keeping the platform's advice.
    #[test]
    fn another_refusal_is_reported_as_it_is() {
        let platform = Scripted::refusing("internal", None);
        let (_, result) = deploy_into(&args("prod", Some(SHA), None, Format::Text), &platform);
        assert!(matches!(result.unwrap_err(), DeployError::Platform(_)));
    }

    // -- which app, and whether this directory is its checkout -------------

    /// A repository holding an `encore.app.json` for `app`, and its one commit.
    fn checkout_of(app: &str) -> (tempfile::TempDir, String) {
        let (dir, sha) = repo_with_a_commit();
        std::fs::write(
            dir.path().join("encore.app.json"),
            format!("{{\"id\": \"{app}\"}}"),
        )
        .unwrap();
        (dir, sha)
    }

    #[test]
    fn a_linked_app_supplies_its_own_id_and_its_checkout() {
        let (dir, _) = checkout_of("shop-a4b2");
        let args = args("prod", Some(SHA), None, Format::Text);
        let target = target_of(dir.path(), &args).unwrap();
        assert_eq!(target.app, "shop-a4b2");
        assert!(target.checkout.is_some(), "its own repository");
    }

    #[test]
    fn an_unlinked_app_is_reported_as_unlinked() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("encore.app.json"), "{}").unwrap();
        let args = args("prod", Some(SHA), None, Format::Text);
        let err = target_of(dir.path(), &args).unwrap_err();
        assert!(matches!(err, DeployError::NotLinked));
        assert!(err.hint().unwrap().contains("platform link"));
    }

    /// Outside an app and with no `--app`, there is nothing to deploy — and it
    /// is worth saying so before asking for a token.
    #[test]
    fn no_app_anywhere_is_reported_as_such() {
        let empty = tempfile::tempdir().unwrap();
        let args = args("prod", Some(SHA), None, Format::Text);
        assert!(matches!(
            target_of(empty.path(), &args),
            Err(DeployError::Root(_))
        ));
    }

    /// `--app` deploys from anywhere, including from outside any Encore app —
    /// which is what CI looks like.
    #[test]
    fn naming_an_app_needs_no_app_here_at_all() {
        let empty = tempfile::tempdir().unwrap();
        let mut args = args("prod", Some(SHA), None, Format::Text);
        args.app = Some("other-app".to_owned());
        let target = target_of(empty.path(), &args).unwrap();
        assert_eq!(target.app, "other-app");
        assert_eq!(target.checkout, None, "nothing here is that app");
    }

    /// The condition is not "was `--app` passed" but "is this that app": a
    /// repository belonging to something else must not be read, because it
    /// would answer git's questions just as confidently as the right one.
    #[test]
    fn another_apps_repository_is_not_this_apps_checkout() {
        let (dir, _) = checkout_of("shop-a4b2");
        let mut args = args("prod", Some(SHA), None, Format::Text);
        args.app = Some("other-app".to_owned());
        let target = target_of(dir.path(), &args).unwrap();
        assert_eq!(target.app, "other-app");
        assert_eq!(target.checkout, None);
    }

    /// Naming the app you are standing in is redundant but perfectly sensible,
    /// and must not cost the checkout.
    #[test]
    fn naming_the_app_you_are_standing_in_keeps_the_checkout() {
        let (dir, _) = checkout_of("shop-a4b2");
        let mut args = args("prod", Some(SHA), None, Format::Text);
        args.app = Some("shop-a4b2".to_owned());
        let target = target_of(dir.path(), &args).unwrap();
        assert!(target.checkout.is_some());
    }

    /// An Encore app that is not a git repository is still the app — there is
    /// just nothing for git to say about it.
    #[test]
    fn an_app_outside_a_repository_has_no_checkout() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("encore.app.json"), r#"{"id": "shop-a4b2"}"#).unwrap();
        let args = args("prod", Some(SHA), None, Format::Text);
        let target = target_of(dir.path(), &args).unwrap();
        assert_eq!(target.app, "shop-a4b2");
        assert_eq!(target.checkout, None);
    }

    // -- the unpushed-work warning -----------------------------------------

    /// A repository with one commit, a `<remote>` pointing at `url`, and a
    /// remote-tracking ref standing where the remote is believed to be. Returns
    /// the branch that ref was written for.
    ///
    /// The ref is written directly rather than by pushing, which would need a
    /// remote to push to.
    fn repo_with_remote(remote: &str, url: &str) -> (tempfile::TempDir, String) {
        let (dir, sha) = repo_with_a_commit();
        let at = dir.path();
        crate::git::run(at, &["remote", "add", remote, url]).unwrap();
        let branch = crate::git::run(at, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap();
        crate::git::run(
            at,
            &[
                "update-ref",
                &format!("refs/remotes/{remote}/{branch}"),
                &sha,
            ],
        )
        .unwrap();
        (dir, branch)
    }

    /// A checkout of an app that deploys by push to Encore Cloud's own git.
    fn repo_tracking(app: &str) -> (tempfile::TempDir, String) {
        repo_with_remote(NAME, &format!("encore://{app}"))
    }

    /// A checkout of an app that deploys from the GitHub repository at `url`.
    fn repo_with_origin(url: &str) -> (tempfile::TempDir, String) {
        repo_with_remote(ORIGIN, url)
    }

    fn commit_on(root: &Path) {
        crate::git::run(root, &["commit", "--allow-empty", "--quiet", "-m", "next"]).unwrap();
    }

    fn branch_args(branch: &str) -> New {
        args("prod", None, Some(branch), Format::Text)
    }

    /// The warning for an app that deploys by push, which is what most of
    /// these tests are about.
    fn warning_for(cwd: &Path, app: &str, args: &New) -> Option<String> {
        warning_from(cwd, app, args, &Scripted::accepting())
    }

    fn warning_from(cwd: &Path, app: &str, args: &New, platform: &Scripted) -> Option<String> {
        // The checkout is asserted rather than derived, so a test can say "this
        // is the app's own repository" without an `encore.app.json` in it — the
        // tests for *deriving* it are `target_of`'s own, below.
        let target = Target {
            app: app.to_owned(),
            checkout: crate::git::repo_root(cwd).ok().flatten(),
        };
        let source = source_of(args).unwrap();
        unpushed_work(&target, source, platform)
    }

    /// Nothing to say when the remote-tracking ref is where the branch is.
    #[test]
    fn says_nothing_when_the_branch_is_pushed() {
        let (repo, branch) = repo_tracking("shop-a4b2");
        assert_eq!(
            warning_for(repo.path(), "shop-a4b2", &branch_args(&branch)),
            None
        );
    }

    /// The mistake this exists for: the branch has moved on and the deploy
    /// would quietly use the older commit.
    #[test]
    fn warns_about_an_unpushed_commit() {
        let (repo, branch) = repo_tracking("shop-a4b2");
        commit_on(repo.path());

        let warning = warning_for(repo.path(), "shop-a4b2", &branch_args(&branch)).unwrap();
        assert!(warning.contains("1 unpushed commit"), "{warning}");
        // The consequence and the remedy, which are the parts to act on.
        assert!(warning.contains("will not be deployed"), "{warning}");
        assert!(
            warning.contains("push it to the Encore Platform"),
            "{warning}"
        );
        // Never a claim about the remote's contents, which a push from
        // elsewhere would make false.
        assert!(!warning.contains("does not have"), "{warning}");
    }

    #[test]
    fn counts_more_than_one_unpushed_commit() {
        let (repo, branch) = repo_tracking("shop-a4b2");
        commit_on(repo.path());
        commit_on(repo.path());
        let warning = warning_for(repo.path(), "shop-a4b2", &branch_args(&branch)).unwrap();
        assert!(warning.contains("2 unpushed commits"), "{warning}");
    }

    /// Modifications to tracked files can never deploy, whatever the remote
    /// has.
    #[test]
    fn warns_about_uncommitted_changes_to_tracked_files() {
        let (repo, branch) = repo_tracking("shop-a4b2");
        std::fs::write(repo.path().join("a.txt"), "one").unwrap();
        crate::git::run(repo.path(), &["add", "a.txt"]).unwrap();
        crate::git::run(repo.path(), &["commit", "--quiet", "-m", "add"]).unwrap();
        crate::git::run(
            repo.path(),
            &[
                "update-ref",
                &format!("refs/remotes/encore/{branch}"),
                "HEAD",
            ],
        )
        .unwrap();
        std::fs::write(repo.path().join("a.txt"), "two").unwrap();

        let warning = warning_for(repo.path(), "shop-a4b2", &branch_args(&branch)).unwrap();
        assert!(warning.contains("uncommitted changes"), "{warning}");
    }

    /// Build output and scratch files are not news, and would otherwise make
    /// this warn on every single deploy.
    #[test]
    fn ignores_untracked_files() {
        let (repo, branch) = repo_tracking("shop-a4b2");
        std::fs::write(repo.path().join("built.js"), "x").unwrap();
        assert_eq!(
            warning_for(repo.path(), "shop-a4b2", &branch_args(&branch)),
            None
        );
    }

    /// Edits belong to whatever is checked out, so they say nothing about
    /// deploying a different branch.
    #[test]
    fn uncommitted_changes_on_another_branch_are_not_mentioned() {
        let (repo, branch) = repo_tracking("shop-a4b2");
        std::fs::write(repo.path().join("a.txt"), "one").unwrap();
        crate::git::run(repo.path(), &["add", "a.txt"]).unwrap();
        crate::git::run(repo.path(), &["commit", "--quiet", "-m", "add"]).unwrap();
        crate::git::run(repo.path(), &["checkout", "--quiet", "-b", "other"]).unwrap();
        std::fs::write(repo.path().join("a.txt"), "two").unwrap();

        // `branch` is a commit ahead now, so the commit half still fires; the
        // point is that the working tree is not blamed on it.
        let warning = warning_for(repo.path(), "shop-a4b2", &branch_args(&branch)).unwrap();
        assert!(!warning.contains("uncommitted"), "{warning}");
    }

    /// A commit is pinned to its SHA, so what it deploys is what was named and
    /// there is nothing to warn about.
    #[test]
    fn a_commit_deploy_is_never_warned_about() {
        let (repo, _) = repo_tracking("shop-a4b2");
        commit_on(repo.path());
        let sha = crate::git::run(repo.path(), &["rev-parse", "HEAD"]).unwrap();
        let args = args("prod", Some(&sha), None, Format::Text);
        assert_eq!(warning_for(repo.path(), "shop-a4b2", &args), None);
    }

    /// The guard is the checkout, not the flag: a repository belonging to
    /// something else is read as nothing at all.
    ///
    /// The case that makes this load-bearing is a GitHub-connected app, where
    /// the comparison is against `origin`: deploying app B from app A's
    /// checkout would otherwise report A's unpushed commits as though they were
    /// B's, since A's `origin` is a perfectly valid GitHub repository.
    #[test]
    fn another_apps_repository_is_never_compared_against() {
        let (repo, branch) = repo_with_origin("https://github.com/me/a.git");
        let at = repo.path();
        commit_on(at);
        std::fs::write(at.join("encore.app.json"), r#"{"id": "shop-a4b2"}"#).unwrap();
        let platform = Scripted::linked_to("me", "a", "");

        // Standing in shop-a4b2's own checkout, there is something to say.
        let mine = branch_args(&branch);
        let target = target_of(at, &mine).unwrap();
        assert!(target.checkout.is_some());
        assert!(unpushed_work(&target, source_of(&mine).unwrap(), &platform).is_some());

        // Deploying a different app from here, there is not — and the platform
        // is never even asked which remote would have been relevant.
        let mut theirs = branch_args(&branch);
        theirs.app = Some("other-app".to_owned());
        let target = target_of(at, &theirs).unwrap();
        assert_eq!(target.checkout, None);
        assert_eq!(
            unpushed_work(&target, source_of(&theirs).unwrap(), &platform),
            None
        );
        assert_eq!(platform.link_reads.get(), 1, "only the first call asked");
    }

    /// An `encore` remote naming a different app is not where this app
    /// deploys, so its ref must not be the thing compared against. With no
    /// `origin` either, nothing can be established.
    #[test]
    fn an_encore_remote_for_another_app_is_not_used() {
        let (repo, branch) = repo_tracking("someone-else");
        commit_on(repo.path());
        assert_eq!(
            warning_for(repo.path(), "shop-a4b2", &branch_args(&branch)),
            None
        );
    }

    /// A tracking ref outliving the remote it came from is not evidence about
    /// anywhere: `origin` is only trusted when the repository still has it.
    #[test]
    fn a_tracking_ref_for_a_removed_remote_is_not_used() {
        let (repo, sha) = repo_with_a_commit();
        let at = repo.path();
        let branch = crate::git::run(at, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap();
        // The ref, with no remote of that name ever configured.
        crate::git::run(
            at,
            &[
                "update-ref",
                &format!("refs/remotes/{}/{branch}", remote::ORIGIN),
                &sha,
            ],
        )
        .unwrap();
        commit_on(at);

        assert_eq!(warning_for(at, "shop-a4b2", &branch_args(&branch)), None);
    }

    /// No remote-tracking ref means nothing is known — a branch that exists
    /// only on the remote is perfectly deployable.
    #[test]
    fn says_nothing_without_a_tracking_ref() {
        let (repo, _) = repo_with_a_commit();
        assert_eq!(
            warning_for(repo.path(), "shop-a4b2", &branch_args("main")),
            None
        );
    }

    /// Deploying from somewhere that is not a checkout is normal and silent.
    #[test]
    fn says_nothing_outside_a_repository() {
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(
            warning_for(empty.path(), "shop-a4b2", &branch_args("main")),
            None
        );
    }

    // -- which remote the app actually deploys from ------------------------

    /// A GitHub-connected app is compared against `origin`, and only once the
    /// platform has confirmed that is the connected repository.
    #[test]
    fn a_github_app_is_compared_against_its_connected_repository() {
        let (repo, branch) = repo_with_origin("git@github.com:me/shop.git");
        commit_on(repo.path());
        let platform = Scripted::linked_to("me", "shop", "");

        let warning =
            warning_from(repo.path(), "shop-a4b2", &branch_args(&branch), &platform).unwrap();
        assert!(warning.contains("to GitHub"), "{warning}");
    }

    /// The fork case, which is why the repository is checked rather than
    /// assumed: `origin` is a real GitHub repository, just not the one Encore
    /// Cloud deploys.
    #[test]
    fn an_origin_that_is_not_the_connected_repository_is_not_compared_against() {
        let (repo, branch) = repo_with_origin("https://github.com/me/my-fork.git");
        commit_on(repo.path());
        let platform = Scripted::linked_to("acme", "shop", "");

        assert_eq!(
            warning_from(repo.path(), "shop-a4b2", &branch_args(&branch), &platform),
            None
        );
    }

    /// Case is not meaningful in a GitHub owner or repository name, and a
    /// remote URL is frequently typed by hand.
    #[test]
    fn the_repository_comparison_ignores_case() {
        let (repo, branch) = repo_with_origin("https://GitHub.com/Me/Shop.git");
        commit_on(repo.path());
        let platform = Scripted::linked_to("me", "shop", "");
        assert!(warning_from(repo.path(), "shop-a4b2", &branch_args(&branch), &platform).is_some());
    }

    /// `owner/name` on an Enterprise host is not `owner/name` on github.com,
    /// so the host comes from the link rather than being assumed.
    #[test]
    fn an_enterprise_host_is_matched_on_its_own_host() {
        let platform = Scripted::linked_to("me", "shop", "github.acme.test");

        let (enterprise, branch) = repo_with_origin("https://github.acme.test/me/shop.git");
        commit_on(enterprise.path());
        assert!(
            warning_from(
                enterprise.path(),
                "shop-a4b2",
                &branch_args(&branch),
                &platform
            )
            .is_some(),
            "the Enterprise repository is the connected one"
        );

        let (dotcom, branch) = repo_with_origin("https://github.com/me/shop.git");
        commit_on(dotcom.path());
        assert_eq!(
            warning_from(dotcom.path(), "shop-a4b2", &branch_args(&branch), &platform),
            None,
            "the same path on github.com is a different repository"
        );
    }

    /// The stale-remote case: the app was switched to GitHub on the dashboard,
    /// so the `encore` remote still names it but no longer deploys anything.
    /// Asking the platform is what makes this answerable at all.
    #[test]
    fn a_leftover_encore_remote_is_not_used_once_the_app_deploys_from_github() {
        let (repo, branch) = repo_tracking("shop-a4b2");
        commit_on(repo.path());

        // As a push-deployed app, this repository has something to say.
        assert!(warning_for(repo.path(), "shop-a4b2", &branch_args(&branch)).is_some());

        // Connected to GitHub, the `encore` remote is history and there is no
        // `origin` here to compare against instead.
        let platform = Scripted::linked_to("me", "shop", "");
        assert_eq!(
            warning_from(repo.path(), "shop-a4b2", &branch_args(&branch), &platform),
            None
        );
    }

    /// A platform that will not answer falls back to reading the remotes,
    /// which is right whenever the checkout and the app record agree — and is
    /// what this did before the question could be asked at all.
    #[test]
    fn an_unanswered_read_falls_back_to_the_remotes() {
        let (repo, branch) = repo_tracking("shop-a4b2");
        commit_on(repo.path());
        let platform = Scripted::link_unknown();

        let warning =
            warning_from(repo.path(), "shop-a4b2", &branch_args(&branch), &platform).unwrap();
        assert!(warning.contains("to the Encore Platform"), "{warning}");
    }

    /// Nothing to compare means nothing to ask: a deploy from outside a
    /// checkout must not pay for the request.
    #[test]
    fn the_link_is_not_read_when_there_is_no_repository() {
        let empty = tempfile::tempdir().unwrap();
        let platform = Scripted::accepting();
        assert_eq!(
            warning_from(empty.path(), "shop-a4b2", &branch_args("main"), &platform),
            None
        );
        assert_eq!(platform.link_reads.get(), 0);
    }

    /// Nor does a commit deploy, which has nothing to warn about.
    #[test]
    fn the_link_is_not_read_for_a_commit_deploy() {
        let (repo, sha) = repo_with_a_commit();
        let platform = Scripted::accepting();
        let args = args("prod", Some(&sha), None, Format::Text);
        assert_eq!(
            warning_from(repo.path(), "shop-a4b2", &args, &platform),
            None
        );
        assert_eq!(platform.link_reads.get(), 0);
    }

    /// One read per deploy, not one per question asked of the repository.
    #[test]
    fn the_link_is_read_once() {
        let (repo, branch) = repo_tracking("shop-a4b2");
        commit_on(repo.path());
        let platform = Scripted::accepting();
        warning_from(repo.path(), "shop-a4b2", &branch_args(&branch), &platform).unwrap();
        assert_eq!(platform.link_reads.get(), 1);
    }

    /// Both halves at once read as one sentence.
    #[test]
    fn both_kinds_of_local_work_are_reported_together() {
        use Deploys::{ToEncoreCloud, ToGitHub};

        assert_eq!(
            describe("main", ToEncoreCloud, 1, false).unwrap(),
            "you have 1 unpushed commit on main — it will not be deployed \
             unless you push it to the Encore Platform"
        );
        assert_eq!(
            describe("main", ToEncoreCloud, 2, false).unwrap(),
            "you have 2 unpushed commits on main — they will not be deployed \
             unless you push them to the Encore Platform"
        );
        // Committing is part of the remedy only when something is uncommitted.
        assert_eq!(
            describe("main", ToGitHub, 0, true).unwrap(),
            "you have uncommitted changes on main — they will not be deployed \
             unless you commit and push to GitHub"
        );
        assert_eq!(
            describe("release", ToGitHub, 2, true).unwrap(),
            "you have 2 unpushed commits and uncommitted changes on release — they \
             will not be deployed unless you commit and push to GitHub"
        );
        assert_eq!(describe("main", ToEncoreCloud, 0, false), None);
    }

    #[test]
    fn never_prints_anything_when_the_deploy_was_refused() {
        let platform = Scripted::refusing("internal", None);
        let (out, result) = deploy_into(&args("prod", Some(SHA), None, Format::Json), &platform);
        assert!(result.is_err());
        assert!(out.lines.is_empty(), "{:?}", out.lines);
    }

    // -- naming the commit, and what else a deploy can ask for --------------

    /// The app's own checkout, with one commit: its directory and the SHA.
    fn app_checkout() -> (tempfile::TempDir, String) {
        let (dir, sha) = repo_with_a_commit();
        std::fs::write(dir.path().join("encore.app.json"), r#"{"id": "shop-a4b2"}"#).unwrap();
        (dir, sha)
    }

    /// In the app's checkout, git names the commit, and the platform is sent
    /// the whole SHA.
    #[test]
    fn in_the_apps_checkout_git_names_the_commit() {
        let (dir, sha) = app_checkout();
        for commit in ["HEAD", &sha[..7], "main"] {
            let platform = Scripted::accepting();
            let mut args = args("prod", Some(commit), None, Format::Text);
            args.app = None;
            let (_, result) = deploy_from(dir.path(), &args, &platform);
            // `main` is the default branch only where git is set up so.
            if commit == "main" && result.is_err() {
                continue;
            }
            result.unwrap();
            assert_eq!(
                platform.asked.borrow()[0].2,
                format!("commit:{sha}"),
                "{commit}"
            );
        }
    }

    #[test]
    fn a_commit_git_does_not_know_is_refused_as_such() {
        let (dir, _) = app_checkout();
        let platform = Scripted::accepting();
        let mut args = args("prod", Some("no-such-ref"), None, Format::Text);
        args.app = None;
        let (_, result) = deploy_from(dir.path(), &args, &platform);
        assert!(
            matches!(result, Err(DeployError::UnknownCommit { ref commit }) if commit == "no-such-ref"),
            "{result:?}"
        );
        assert!(platform.asked.borrow().is_empty());
    }

    /// Never handed to git as an option.
    #[test]
    fn a_commit_spelled_as_an_option_is_refused() {
        let (dir, _) = app_checkout();
        let mut args = args("prod", Some("--all"), None, Format::Text);
        args.app = None;
        let (_, result) = deploy_from(dir.path(), &args, &Scripted::accepting());
        assert!(
            matches!(result, Err(DeployError::UnusableCommit { .. })),
            "{result:?}"
        );
    }

    /// Another app's id, given from this checkout, is not this checkout's to
    /// resolve for.
    #[test]
    fn another_apps_commit_is_not_resolved_here() {
        let (dir, _) = app_checkout();
        let mut args = args("prod", Some("HEAD"), None, Format::Text);
        args.app = Some("other-app".to_owned());
        let (_, result) = deploy_from(dir.path(), &args, &Scripted::accepting());
        assert!(
            matches!(result, Err(DeployError::UnusableCommit { .. })),
            "{result:?}"
        );
    }

    #[test]
    fn redeploys_what_is_running() {
        let platform = Scripted::accepting();
        let mut args = args("prod", None, None, Format::Text);
        args.redeploy = true;
        let (_, result) = deploy_into(&args, &platform);
        result.unwrap();
        assert_eq!(platform.asked.borrow()[0].2, "redeploy");
    }

    #[test]
    fn a_redeploy_of_nothing_says_so() {
        let platform = Scripted::refusing("validation", Some("deploy"));
        let mut args = args("prod", None, None, Format::Text);
        args.redeploy = true;
        let (_, result) = deploy_into(&args, &platform);
        let err = result.unwrap_err();
        assert_eq!(
            err.to_string(),
            "shop-a4b2's \"prod\" environment has nothing running to redeploy"
        );
    }

    #[test]
    fn the_overrides_reach_the_platform() {
        let platform = Scripted::accepting();
        let mut args = args("prod", Some(SHA), None, Format::Text);
        args.skip_tests = true;
        args.force_rebuild = true;
        args.force_redeploy = true;
        deploy_into(&args, &platform).1.unwrap();
        assert_eq!(
            *platform.overrides.borrow(),
            Overrides {
                skip_tests: true,
                force_rebuild: true,
                force_redeploy: true,
            }
        );
    }

    /// How the flags parse: exactly one version.
    #[test]
    fn the_flags_parse_as_documented() {
        use clap::{Args as _, FromArgMatches as _};
        let parse = |line: &[&str]| {
            let command = New::augment_args(clap::Command::new("new"));
            let mut argv = vec!["new", "--env", "prod"];
            argv.extend_from_slice(line);
            command
                .try_get_matches_from(argv)
                .map(|matches| New::from_arg_matches(&matches).unwrap())
        };
        assert!(parse(&["--redeploy", "--skip-tests", "--force-rebuild"]).is_ok());

        assert!(parse(&[]).is_err(), "a version is required");
        assert!(
            parse(&["--redeploy", "--branch", "main"]).is_err(),
            "only one version"
        );
        assert!(
            parse(&["--commit", "HEAD", "--branch", "main"]).is_err(),
            "only one version"
        );
    }
}
