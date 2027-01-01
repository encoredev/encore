//! `encore deploy logs` — a deploy's logs, stage by stage.
//!
//! The build's, then the infrastructure change's, then the deploy's, each read
//! from its start. A deploy still running is followed until it finishes, so
//! this is `wait --logs` without the narration and without the exit status:
//! the logs are the result here, not whether the deploy succeeded.

use std::path::Path;

use clap::Args;
use encore_platform::rollout::Rollout;

use super::follow::{self, Cloud, LogOutput, Options};
use super::{DeployError, target};
use crate::report::{Out, Streams};
use crate::session::Session;

/// The arguments `encore deploy logs` takes.
#[derive(Debug, Args)]
pub struct Logs {
    /// Deploy ID (from `encore deploy list`) or dashboard URL (defaults to the newest deploy)
    #[arg(value_name = "DEPLOY")]
    pub deploy: Option<String>,

    /// App to show logs for (defaults to the app in the current directory)
    #[arg(long, value_name = "SLUG")]
    pub app: Option<String>,

    /// Environment whose newest deploy logs to show (when no deploy is specified)
    #[arg(short, long, value_name = "NAME", conflicts_with = "deploy")]
    pub env: Option<String>,

    /// Print raw log records as newline-delimited JSON
    #[arg(long)]
    pub json: bool,
}

/// Runs `encore deploy logs`.
pub(super) fn run(cwd: &Path, args: &Logs, observe: &dyn Fn(&Rollout)) -> Result<(), DeployError> {
    let (app, id) = target::resolve(cwd, args.app.as_deref(), args.deploy.as_deref())?;
    let cloud = Session::connect::<DeployError>()?;
    execute(
        &app,
        id.as_deref(),
        args,
        &cloud,
        &mut Streams::detect(),
        observe,
    )
}

pub(super) fn execute(
    app: &str,
    id: Option<&str>,
    args: &Logs,
    cloud: &dyn Cloud,
    out: &mut dyn Out,
    observe: &dyn Fn(&Rollout),
) -> Result<(), DeployError> {
    let first = match id {
        Some(id) => cloud.rollout(app, id)?,
        None => target::newest(cloud, app, args.env.as_deref(), None)?.ok_or_else(|| {
            DeployError::NoDeploy {
                app: app.to_owned(),
                env: args.env.clone(),
                running: false,
            }
        })?,
    };
    let options = Options {
        logs: if args.json {
            LogOutput::Raw
        } else {
            LogOutput::Stdout
        },
        narrate: false,
        timeout: None,
    };
    let rollout = follow::follow(app, first, options, cloud, out, observe)?;
    if !args.json && rollout.progress() == encore_platform::rollout::Progress::Succeeded {
        super::wait::show_routes(app, &rollout, cloud, out);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deploy::follow::tests::{Scripted, done, line, rollout, stage};
    use crate::report::Collected;
    use encore_platform::rollout::Page;

    fn args() -> Logs {
        Logs {
            deploy: None,
            app: None,
            env: None,
            json: false,
        }
    }

    /// A deploy that failed still has its logs shown, and showing them is not
    /// itself a failure.
    #[test]
    fn shows_a_failed_deploys_logs_and_succeeds() {
        let cloud = Scripted::polling(vec![rollout(
            "completed",
            "failure",
            &[stage("b", "completed", "failure")],
        )])
        .streams(
            "build",
            vec![Ok(vec![line("1", "compile", "error: nope"), done()])],
        );
        let mut out = Collected::default();
        execute("shop", Some("00tt"), &args(), &cloud, &mut out, &|_| {}).unwrap();
        assert_eq!(out.lines, ["10:00:01 compile   error: nope"]);
        assert!(out.notices.is_empty());
    }

    #[test]
    fn with_nothing_named_shows_the_newest_whatever_its_state() {
        let cloud = Scripted::polling(vec![rollout("completed", "success", &[])]);
        cloud.pages.borrow_mut().push(Page {
            rollouts: vec![rollout("completed", "success", &[])],
            total: 1,
        });
        let mut out = Collected::default();
        execute("shop", None, &args(), &cloud, &mut out, &|_| {}).unwrap();
        assert_eq!(*cloud.queries.borrow(), ["env=None state=None limit=1"]);
    }

    #[test]
    fn with_no_deploys_at_all_says_so() {
        let cloud = Scripted::polling(vec![rollout("completed", "success", &[])]);
        let args = Logs {
            env: Some("prod".into()),
            ..args()
        };
        let mut out = Collected::default();
        let err = execute("shop", None, &args, &cloud, &mut out, &|_| {}).unwrap_err();
        assert_eq!(
            err.to_string(),
            "nothing has been deployed to shop's \"prod\" environment"
        );
    }
}
