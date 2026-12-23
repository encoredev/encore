//! `encore deploy` — deploying to Encore Cloud, and following what it deploys.
//!
//! A deploy is what the platform calls a rollout: one commit going out to one
//! environment, through a build, an infrastructure change and the deploy
//! itself. `new` starts one, `ls` lists them, `logs` reads one's logs and
//! `wait` follows one to its end, which is what a CI job wants after `new`, or
//! after a push that deploys.
//!
//! Every subcommand takes the app from `--app` or from the `encore.app.json`
//! here, so they work from anywhere with `--app`: a CI job with no checkout
//! included. A deploy is named by its id, with or without the `roll_` prefix,
//! or by its dashboard URL, which carries the app too.

pub(crate) mod check;
mod follow;
mod inert;
mod list;
mod logs;
pub(crate) mod new;
mod status;
mod target;
mod wait;

use clap::Subcommand;
use encore_lib::manifest::ManifestError;
use encore_lib::paths::RootError;
use encore_platform::{AuthError, PlatformError};

use crate::report::{Hint, no_such_env};

/// The `encore deploy` subcommands, in the order `--help` lists them.
#[derive(Subcommand)]
pub enum DeployCommands {
    /// Check deployment readiness for a cloud environment
    ///
    /// Runs `encore build check` for the target environment and verifies Encore
    /// Platform prerequisites (environment state, app root path, cloud secrets
    /// coverage, and uncommitted changes) without compiling or running tests.
    Check(check::Check),

    /// Deploy to a cloud environment
    ///
    /// Trigger a rollout of a commit or branch to a cloud environment.
    ///
    /// The Encore Platform deploys from its git remote and returns as soon as the
    /// rollout starts; nothing is built locally. Pass --wait to follow the
    /// deploy until it finishes, or --logs to stream stage logs as it runs.
    New(new::New),

    /// List deploys
    ///
    /// Show the app's deploys, newest first, across all environments or for
    /// the environment specified by --env.
    #[command(alias = "ls")]
    List(list::List),

    /// Show logs for a deploy
    ///
    /// Stream logs for each stage in order (build, infrastructure, deploy)
    /// while the deploy runs. Defaults to the newest deploy.
    Logs(logs::Logs),

    /// Wait for a deploy to finish
    ///
    /// Follow a deploy until it finishes, reporting each stage as it changes,
    /// and exit non-zero unless it succeeds. Defaults to the currently running
    /// deploy. Pass --logs to stream stage logs as it runs.
    Wait(wait::Wait),
}

/// Runs an `encore deploy` subcommand.
pub fn run(cmd: DeployCommands) -> anyhow::Result<()> {
    match status::run(cmd) {
        Ok(0) => Ok(()),
        Ok(code) => std::process::exit(code),
        Err(err) => crate::report::fail(&err),
    }
}

fn execute(
    cmd: DeployCommands,
    observe: &dyn Fn(&encore_platform::rollout::Rollout),
) -> Result<i32, DeployError> {
    let cwd = std::env::current_dir().map_err(anyhow::Error::from)?;
    match cmd {
        DeployCommands::Check(args) => return check::run(&cwd, &args),
        DeployCommands::New(args) => new::run(&cwd, &args, observe),
        DeployCommands::List(args) => list::run(&cwd, &args),
        DeployCommands::Logs(args) => logs::run(&cwd, &args, observe),
        DeployCommands::Wait(args) => wait::run(&cwd, &args, observe),
    }?;
    Ok(0)
}

/// What went wrong with a deploy.
#[derive(Debug, thiserror::Error)]
pub enum DeployError {
    #[error(transparent)]
    Root(#[from] RootError),

    #[error(transparent)]
    Manifest(#[from] ManifestError),

    #[error(transparent)]
    Auth(#[from] AuthError),

    #[error(transparent)]
    Platform(#[from] PlatformError),

    /// The directory is an Encore app, but not one on Encore Cloud — so it has
    /// no environments to deploy to.
    #[error("this app is not linked to the Encore Platform")]
    NotLinked,

    /// Refused before anything is sent: the platform matches a commit exactly,
    /// so an abbreviation would come back as a commit that does not exist —
    /// advice to push something that may well be pushed already.
    #[error("{commit:?} is not a full commit SHA")]
    UnusableCommit { commit: String },

    /// The platform's `app_not_found`. Reachable from a `--app` typo and from an
    /// `encore.app.json` naming an app this account cannot see, so it does not
    /// presume which.
    #[error("no app named {app:?} on the Encore Platform")]
    NoSuchApp { app: String },

    /// Neither `--commit` nor `--branch`, which clap already refuses — an error
    /// rather than a panic, since only an attribute enforces it.
    #[error("no deploy source specified")]
    NoSource,

    /// In the app's checkout, git does not know the commit `--commit` names.
    #[error("git commit {commit:?} not found in this repository")]
    UnknownCommit { commit: String },

    /// `--redeploy` to an environment with nothing deployed to redeploy.
    #[error("{app}'s {env:?} environment has nothing running to redeploy")]
    NothingRunning { app: String, env: String },

    /// The platform's `validation` on the `commit` field.
    #[error("the Encore Platform cannot find commit {commit}")]
    NoSuchCommit { commit: String },

    /// The platform's `validation` on the `branch` field.
    #[error("the Encore Platform cannot find branch {branch:?}")]
    NoSuchBranch { branch: String },

    /// The platform's `validation` on the `env` field.
    #[error("{}", no_such_env(app, env, found))]
    NoSuchEnv {
        app: String,
        env: String,
        /// Named in the message; empty when they could not be fetched, which
        /// the wording accounts for.
        found: Vec<String>,
    },

    /// Neither a deploy id nor a dashboard URL of one.
    #[error("{given:?} is not a valid deploy ID or dashboard URL")]
    UnusableDeploy { given: String },

    /// A dashboard URL naming one app, and `--app` another.
    #[error("deploy URL is for app {url:?}, which conflicts with --app {app:?}")]
    AppMismatch { url: String, app: String },

    /// The platform does not know the deploy, or not as one of this app's.
    #[error("{app} has no deploy {id:?}")]
    NoSuchDeploy { app: String, id: String },

    /// Nothing named a deploy, and there is none to fall back on.
    #[error("{} {}", if *running { "nothing is deploying to" } else { "nothing has been deployed to" }, match env {
        Some(env) => format!("{app}'s {env:?} environment"),
        None => format!("any of {app}'s environments"),
    })]
    NoDeploy {
        app: String,
        env: Option<String>,
        /// Whether only a running deploy would have done.
        running: bool,
    },

    /// The deploy finished, and not by succeeding.
    #[error("deploy to {env:?} {how}")]
    Unsuccessful {
        env: String,
        /// `failed`, `failed during build`, `was canceled`, …
        how: String,
        /// The command that shows what went wrong.
        hint: String,
    },

    /// `--timeout` ran out first.
    #[error("deploy to {env:?} is still running after {after}")]
    TimedOut { env: String, after: String },

    /// Everything that is not this command's own failure — today only building
    /// the tokio runtime, which is `anyhow` all the way down.
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl Hint for DeployError {
    fn hint(&self) -> Option<&str> {
        match self {
            DeployError::NotLinked => {
                Some("run `encore platform link` to connect this app to the Encore Platform")
            }
            DeployError::UnusableCommit { .. } => Some(
                "pass a full 40-character SHA (from `git rev-parse HEAD`), or run from the app's \
                 git checkout to use `HEAD` or a short SHA",
            ),
            DeployError::UnknownCommit { .. } => {
                Some("pass a valid commit from this repository or a full 40-character SHA")
            }
            DeployError::NothingRunning { .. } => {
                Some("deploy a commit or branch first with --commit or --branch")
            }
            DeployError::NoSource => Some("pass --commit <SHA>, --branch <NAME>, or --redeploy"),
            DeployError::NoSuchApp { .. } => {
                Some("check your available apps in the Platform Dashboard")
            }
            DeployError::NoSuchCommit { .. } | DeployError::NoSuchBranch { .. } => {
                Some("push it first — the Encore Platform deploys from its git remote")
            }
            // The message already names them, or suggests the one that was
            // probably meant; the dashboard is only worth a trip when neither
            // could be established.
            DeployError::NoSuchEnv { found, .. } if found.is_empty() => {
                Some("check this app's environments in the Platform Dashboard")
            }
            DeployError::NoSuchEnv { .. } => None,
            DeployError::UnusableDeploy { .. } => {
                Some("pass a deploy ID from `encore deploy list`, or the deploy's dashboard URL")
            }
            DeployError::AppMismatch { .. } => {
                Some("omit --app; the URL already specifies the app")
            }
            DeployError::NoSuchDeploy { .. } => {
                Some("run `encore deploy list` to list this app's deploys")
            }
            DeployError::NoDeploy { running: true, .. } => {
                Some("specify a deploy ID to wait for; run `encore deploy list` to list deploys")
            }
            DeployError::NoDeploy { .. } => Some("start a deploy with `encore deploy new`"),
            DeployError::Unsuccessful { hint, .. } => Some(hint),
            DeployError::TimedOut { .. } => Some(
                "the deploy continues in the background; run `encore deploy wait` to resume \
                 following it",
            ),
            DeployError::Root(err) => err.hint(),
            DeployError::Auth(err) => err.hint(),
            DeployError::Platform(err) => err.hint(),
            DeployError::Manifest(_) | DeployError::Other(_) => None,
        }
    }
}
