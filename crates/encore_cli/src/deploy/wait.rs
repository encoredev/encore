//! `encore deploy wait` — following a deploy until it finishes.
//!
//! The exit status is the answer: zero when the deploy succeeded, non-zero when
//! it failed, was canceled, or outlasted `--timeout`. Which is what a CI job
//! after `git push` or `encore deploy new` needs.
//!
//! Without a deploy named, the one running now is followed, of `--env` when
//! given. Not the newest regardless of state: right after a push, the newest
//! may still be the previous deploy, and reporting *its* success would be the
//! one wrong answer a CI job cannot detect.

use std::path::Path;
use std::time::Duration;

use clap::Args;
use console::Style;
use encore_platform::rollout::{Progress, Rollout, StateFilter};

use super::follow::{self, Cloud, LogOutput, Options};
use super::new::Format;
use super::{DeployError, target};
use crate::report::{Out, Streams};
use crate::session::Session;

/// The arguments `encore deploy wait` takes.
#[derive(Debug, Args)]
pub struct Wait {
    /// Deploy ID (from `encore deploy list`) or dashboard URL (defaults to the running deploy)
    #[arg(value_name = "DEPLOY")]
    pub deploy: Option<String>,

    /// App to wait on (defaults to the app in the current directory)
    #[arg(long, value_name = "SLUG")]
    pub app: Option<String>,

    /// Environment whose running deploy to follow (when no deploy is specified)
    #[arg(short, long, value_name = "NAME", conflicts_with = "deploy")]
    pub env: Option<String>,

    /// Stream deploy logs as it runs
    ///
    /// With --format json, logs are written to stderr so stdout contains only JSON.
    #[arg(long)]
    pub logs: bool,

    /// Stop waiting after this duration (e.g. `90s`, `20m`, `1h`); the deploy continues in the background
    #[arg(long, value_name = "DURATION", value_parser = crate::run_log::parse_since)]
    pub timeout: Option<Duration>,

    /// Output format
    #[arg(short, long, value_enum, default_value_t = Format::Text)]
    pub format: Format,
}

/// Runs `encore deploy wait`.
pub(super) fn run(cwd: &Path, args: &Wait, observe: &dyn Fn(&Rollout)) -> Result<(), DeployError> {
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
    args: &Wait,
    cloud: &dyn Cloud,
    out: &mut dyn Out,
    observe: &dyn Fn(&Rollout),
) -> Result<(), DeployError> {
    let first = match id {
        Some(id) => cloud.rollout(app, id)?,
        None => target::newest(cloud, app, args.env.as_deref(), Some(StateFilter::Running))?
            .ok_or_else(|| DeployError::NoDeploy {
                app: app.to_owned(),
                env: args.env.clone(),
                running: true,
            })?,
    };
    announce(app, &first, out);
    let options = options(args.logs, args.format, args.timeout);
    let rollout = follow::follow(app, first, options, cloud, out, observe)?;
    conclude(app, &rollout, args.format, cloud, out)
}

/// How a command that waits follows: narrating always, and streaming the logs
/// when asked to wherever the format leaves room for them.
pub(super) fn options(logs: bool, format: Format, timeout: Option<Duration>) -> Options {
    Options {
        logs: match (logs, format) {
            (false, _) => LogOutput::Off,
            (true, Format::Text) => LogOutput::Stdout,
            (true, Format::Json) => LogOutput::Stderr,
        },
        narrate: true,
        timeout,
    }
}

/// Says which deploy is being followed, on stderr.
fn announce(app: &str, rollout: &Rollout, out: &mut dyn Out) {
    let subject = rollout
        .commit_info
        .as_ref()
        .map(|info| info.subject())
        .map(|subject| super::inert::inert(subject, false))
        .filter(|subject| !subject.is_empty())
        .map(|subject| format!(" ({subject})"))
        .unwrap_or_default();
    out.notice(&format!(
        "Following deploy {} of {}{subject} to {}",
        rollout.short_id(),
        rollout.short_commit(),
        rollout.env,
    ));
    out.notice(&out.dimmed(&format!("  {}", rollout.url(app))));
}

/// Reports how `rollout` finished: on stdout, and as the exit status.
pub(super) fn conclude(
    app: &str,
    rollout: &Rollout,
    format: Format,
    cloud: &dyn Cloud,
    out: &mut dyn Out,
) -> Result<(), DeployError> {
    let progress = rollout.progress();
    match format {
        Format::Json => {
            let mut result = summary(app, rollout);
            if progress == Progress::Succeeded
                && let Ok(env) = cloud.environment(app, &rollout.env)
            {
                result["static_frontends"] = serde_json::json!(env.static_frontends);
                result["gateway_urls"] = serde_json::json!(env.gateway_urls);
            }
            out.line(&result.to_string());
        }
        Format::Text if progress == Progress::Succeeded => {
            let took = follow::span(
                rollout
                    .started_at
                    .as_deref()
                    .or(rollout.queued_at.as_deref()),
                rollout.completed_at.as_deref(),
            )
            .map(|took| format!(" in {took}"))
            .unwrap_or_default();
            out.line(&format!(
                "{} Deployed {} to {}{took}",
                Style::new()
                    .green()
                    .force_styling(out.styling().out)
                    .apply_to(crate::term::TICK),
                rollout.short_commit(),
                rollout.env,
            ));
            show_routes(app, rollout, cloud, out);
        }
        // A failure is reported as the error, on stderr.
        Format::Text => {}
    }

    let hint = format!(
        "view logs with `encore deploy logs {}` or at {}",
        rollout.short_id(),
        rollout.url(app)
    );
    let how = match progress {
        Progress::Succeeded => return Ok(()),
        Progress::Canceled => match rollout.conclusion_reason.as_str() {
            "superseded" => "was canceled (superseded by a newer deploy)".to_owned(),
            "env_deleted" => "was canceled (environment was deleted)".to_owned(),
            _ => "was canceled".to_owned(),
        },
        _ => match rollout.conclusion_reason.as_str() {
            "build_failed" => "failed during build".to_owned(),
            "provisioning_failed" => "failed during infrastructure provisioning".to_owned(),
            "deploy_failed" => "failed during deploy".to_owned(),
            "infra_rejected" => "was stopped (infrastructure changes were rejected)".to_owned(),
            "migration" => "failed during database migration".to_owned(),
            _ => "failed".to_owned(),
        },
    };
    Err(DeployError::Unsuccessful {
        env: rollout.env.clone(),
        how,
        hint,
    })
}

/// The URLs currently serving this environment. Looking them up is supplementary
/// and must never turn a successful deployment into a failed command.
pub(super) fn show_routes(app: &str, rollout: &Rollout, cloud: &dyn Cloud, out: &mut dyn Out) {
    if let Ok(env) = cloud.environment(app, &rollout.env)
        && (!env.gateway_urls.is_empty() || !env.static_frontends.is_empty())
    {
        out.line("Current environment routes");
        crate::envs::show_routes(&env, out);
    }
}

/// A deploy as JSON, for `--format json`. Its `id` is the short form, as
/// `encore deploy new --format json` has always printed it.
pub(super) fn summary(app: &str, rollout: &Rollout) -> serde_json::Value {
    serde_json::json!({
        "id": rollout.short_id(),
        "env": rollout.env,
        "app": app,
        "url": rollout.url(app),
        "commit": rollout.commit,
        "status": rollout.status,
        "conclusion": rollout.conclusion,
        "conclusion_reason": rollout.conclusion_reason,
        "queued_at": rollout.queued_at,
        "started_at": rollout.started_at,
        "completed_at": rollout.completed_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deploy::follow::tests::{Scripted, rollout, stage};
    use crate::report::Collected;
    use encore_platform::rollout::Page;

    fn args() -> Wait {
        Wait {
            deploy: None,
            app: None,
            env: None,
            logs: false,
            timeout: None,
            format: Format::Text,
        }
    }

    fn succeeded() -> Rollout {
        rollout(
            "completed",
            "success",
            &[stage("b", "completed", "success")],
        )
    }

    #[test]
    fn a_success_says_so_and_exits_zero() {
        let cloud = Scripted::polling(vec![succeeded()]);
        let mut out = Collected::default();
        execute("shop", Some("00tt"), &args(), &cloud, &mut out, &|_| {}).unwrap();
        assert_eq!(
            out.lines,
            [
                format!("{} Deployed 0123456 to staging in 3m2s", crate::term::TICK),
                "Current environment routes".to_owned(),
                "  frontend web  https://shop.example".to_owned()
            ]
        );
        assert!(out.notices[0].starts_with("Following deploy 00tt of 0123456 to staging"));
    }

    #[test]
    fn a_failure_is_an_error_that_says_where_to_look() {
        let mut failed = rollout(
            "completed",
            "failure",
            &[stage("b", "completed", "failure")],
        );
        failed.conclusion_reason = "build_failed".into();
        let cloud = Scripted::polling(vec![failed]);
        let err = execute(
            "shop",
            Some("00tt"),
            &args(),
            &cloud,
            &mut Collected::default(),
            &|_| {},
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "deploy to \"staging\" failed during build");
        assert!(crate::report::render(&err).contains("encore deploy logs 00tt"));
    }

    /// JSON is printed whichever way it went, so a script has it either way.
    #[test]
    fn json_is_printed_even_for_a_failure() {
        let cloud = Scripted::polling(vec![rollout("completed", "canceled", &[])]);
        let mut out = Collected::default();
        let args = Wait {
            format: Format::Json,
            ..args()
        };
        let result = execute("shop", Some("00tt"), &args, &cloud, &mut out, &|_| {});
        assert!(matches!(result, Err(DeployError::Unsuccessful { .. })));
        let printed: serde_json::Value = serde_json::from_str(&out.lines[0]).unwrap();
        assert_eq!(printed["id"], "00tt");
        assert_eq!(printed["conclusion"], "canceled");
        assert_eq!(
            printed["url"],
            "https://app.encore.dev/shop/envs/staging/deploys/00tt"
        );
    }

    #[test]
    fn with_nothing_named_follows_what_is_running() {
        let cloud = Scripted::polling(vec![succeeded()]);
        cloud.pages.borrow_mut().push(Page {
            rollouts: vec![rollout("running", "pending", &[])],
            total: 1,
        });
        let args = Wait {
            env: Some("staging".into()),
            ..args()
        };
        let mut out = Collected::default();
        execute("shop", None, &args, &cloud, &mut out, &|_| {}).unwrap();
        assert_eq!(
            *cloud.queries.borrow(),
            ["env=Some(\"staging\") state=Some(Running) limit=1"]
        );
    }

    /// Nothing running is an error, not a success: the deploy a push started
    /// may not exist yet.
    #[test]
    fn with_nothing_running_says_so() {
        let cloud = Scripted::polling(vec![succeeded()]);
        let mut out = Collected::default();
        let err = execute("shop", None, &args(), &cloud, &mut out, &|_| {}).unwrap_err();
        assert_eq!(
            err.to_string(),
            "nothing is deploying to any of shop's environments"
        );
    }
}
