//! `encore deploy list` — the app's deploys, newest first.

use std::path::Path;

use clap::{Args, ValueEnum};
use console::Style;
use encore_platform::rollout::{Progress, Query, Rollout, StateFilter};

use super::follow::{self, Cloud};
use super::new::Format;
use super::wait::summary;
use super::{DeployError, target};
use crate::report::{Out, Streams};
use crate::session::Session;

/// The arguments `encore deploy list` takes.
#[derive(Debug, Args)]
pub struct List {
    /// App to list deploys for (defaults to the app in the current directory)
    #[arg(long, value_name = "SLUG")]
    pub app: Option<String>,

    /// Filter deploys to this environment
    #[arg(short, long, value_name = "NAME")]
    pub env: Option<String>,

    /// Filter deploys by state
    #[arg(long, value_enum)]
    pub state: Option<State>,

    /// Maximum number of deploys to show (1–100)
    #[arg(short = 'n', long, default_value_t = 20, value_parser = clap::value_parser!(u32).range(1..=100))]
    pub limit: u32,

    /// Output format
    #[arg(short, long, value_enum, default_value_t = Format::Text)]
    pub format: Format,
}

/// The states `--state` narrows to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum State {
    Running,
    Succeeded,
    Failed,
}

/// Runs `encore deploy list`.
pub(super) fn run(cwd: &Path, args: &List) -> Result<(), DeployError> {
    let app = target::app_of(cwd, args.app.as_deref())?;
    let cloud = Session::connect::<DeployError>()?;
    execute(
        &app,
        args,
        &cloud,
        &mut Streams::detect(),
        chrono::Utc::now(),
    )
}

fn execute(
    app: &str,
    args: &List,
    cloud: &dyn Cloud,
    out: &mut dyn Out,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<(), DeployError> {
    let query = Query {
        env: args.env.as_deref(),
        state: args.state.map(|state| match state {
            State::Running => StateFilter::Running,
            State::Succeeded => StateFilter::Succeeded,
            State::Failed => StateFilter::Failed,
        }),
        limit: args.limit,
        page: 1,
    };
    let page = cloud.list(app, &query)?;

    if args.format == Format::Json {
        let all: Vec<_> = page.rollouts.iter().map(|r| summary(app, r)).collect();
        out.line(&serde_json::Value::Array(all).to_string());
        return Ok(());
    }
    if page.rollouts.is_empty() {
        out.notice("No deploys found.");
        return Ok(());
    }

    let rows: Vec<Row> = page.rollouts.iter().map(|r| Row::of(r, now)).collect();
    let styled = out.styling().out;
    let header = Row {
        id: "ID".into(),
        env: "ENV".into(),
        state: ("STATE".into(), Style::new()),
        commit: "COMMIT".into(),
        started: "STARTED".into(),
        took: "TOOK".into(),
        message: "MESSAGE".into(),
    };
    let widths = Widths::of(std::iter::once(&header).chain(&rows));
    out.line(
        &Style::new()
            .dim()
            .force_styling(styled)
            .apply_to(header.render(&widths, false))
            .to_string(),
    );
    for row in &rows {
        out.line(&row.render(&widths, styled));
    }
    let shown = rows.len() as u64;
    if page.total > shown {
        out.notice(&format!(
            "Showing {shown} of {} deploys (pass -n to show more)",
            page.total
        ));
    }
    Ok(())
}

/// One deploy as the table shows it.
struct Row {
    id: String,
    env: String,
    state: (String, Style),
    commit: String,
    started: String,
    took: String,
    message: String,
}

/// The longest a commit message is let run.
const MESSAGE: usize = 60;

impl Row {
    fn of(rollout: &Rollout, now: chrono::DateTime<chrono::Utc>) -> Self {
        let message = rollout
            .commit_info
            .as_ref()
            .map(|info| super::inert::inert(info.subject(), false))
            .unwrap_or_default();
        let message = if message.chars().count() > MESSAGE {
            let cut: String = message.chars().take(MESSAGE - 1).collect();
            format!("{cut}…")
        } else {
            message
        };
        let started = rollout
            .started_at
            .as_deref()
            .or(rollout.queued_at.as_deref());
        Row {
            id: rollout.short_id().to_owned(),
            env: rollout.env.clone(),
            state: state(rollout),
            commit: rollout.short_commit().to_owned(),
            started: started
                .and_then(|at| ago(at, now))
                .unwrap_or_else(|| "-".into()),
            took: follow::span(started, rollout.completed_at.as_deref())
                .unwrap_or_else(|| "-".into()),
            message,
        }
    }

    fn render(&self, widths: &Widths, styled: bool) -> String {
        // Padded before styling, so escapes do not count towards the width.
        let state = format!("{:<w$}", self.state.0, w = widths.state);
        let state = self.state.1.clone().force_styling(styled).apply_to(state);
        format!(
            "{:<id$}  {:<env$}  {state}  {:<commit$}  {:<started$}  {:<took$}  {}",
            self.id,
            self.env,
            self.commit,
            self.started,
            self.took,
            self.message,
            id = widths.id,
            env = widths.env,
            commit = widths.commit,
            started = widths.started,
            took = widths.took,
        )
        .trim_end()
        .to_owned()
    }
}

/// What a deploy is doing, in a word or two, and how to colour it.
fn state(rollout: &Rollout) -> (String, Style) {
    match rollout.progress() {
        Progress::Succeeded => ("succeeded".into(), Style::new().green()),
        Progress::Failed => ("failed".into(), Style::new().red()),
        Progress::Canceled => ("canceled".into(), Style::new().dim()),
        Progress::Waiting => ("queued".into(), Style::new().dim()),
        Progress::AwaitingApproval | Progress::Running => {
            let current = rollout
                .stages()
                .filter(|(_, stage)| !stage.progress().is_finished())
                .last();
            match current {
                Some((_, stage)) if stage.progress() == Progress::AwaitingApproval => {
                    ("awaiting approval".into(), Style::new().yellow())
                }
                Some((kind, _)) => (format!("running: {}", kind.label()), Style::new().cyan()),
                None => ("running".into(), Style::new().cyan()),
            }
        }
    }
}

/// How long ago an RFC 3339 timestamp was: `40s ago`, `5m ago`, `3d ago`.
fn ago(at: &str, now: chrono::DateTime<chrono::Utc>) -> Option<String> {
    let at = chrono::DateTime::parse_from_rfc3339(at).ok()?;
    let secs = (now - at.with_timezone(&chrono::Utc)).num_seconds().max(0);
    Some(match secs {
        0..=59 => format!("{secs}s ago"),
        60..=3599 => format!("{}m ago", secs / 60),
        3600..=86_399 => format!("{}h ago", secs / 3600),
        _ => format!("{}d ago", secs / 86_400),
    })
}

/// Each column's width: its longest cell.
struct Widths {
    id: usize,
    env: usize,
    state: usize,
    commit: usize,
    started: usize,
    took: usize,
}

impl Widths {
    fn of<'a>(rows: impl Iterator<Item = &'a Row>) -> Self {
        let mut widths = Widths {
            id: 0,
            env: 0,
            state: 0,
            commit: 0,
            started: 0,
            took: 0,
        };
        for row in rows {
            let len = |s: &str| s.chars().count();
            widths.id = widths.id.max(len(&row.id));
            widths.env = widths.env.max(len(&row.env));
            widths.state = widths.state.max(len(&row.state.0));
            widths.commit = widths.commit.max(len(&row.commit));
            widths.started = widths.started.max(len(&row.started));
            widths.took = widths.took.max(len(&row.took));
        }
        widths
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deploy::follow::tests::{Scripted, rollout, stage};
    use crate::report::Collected;
    use encore_platform::rollout::{CommitInfo, Page};

    fn args() -> List {
        List {
            app: None,
            env: None,
            state: None,
            limit: 20,
            format: Format::Text,
        }
    }

    fn now() -> chrono::DateTime<chrono::Utc> {
        "2026-11-17T10:05:00Z".parse().unwrap()
    }

    fn page() -> Page {
        let mut done = rollout(
            "completed",
            "success",
            &[stage("b", "completed", "success")],
        );
        done.commit_info = Some(CommitInfo {
            message: "Fix the thing\n\nAt length.".into(),
            ..CommitInfo::default()
        });
        let mut running = rollout(
            "running",
            "pending",
            &[
                stage("b", "completed", "success"),
                stage("i", "running", "unknown"),
            ],
        );
        running.id = "roll_11aa".into();
        running.env = "production".into();
        Page {
            rollouts: vec![running, done],
            total: 7,
        }
    }

    #[test]
    fn lists_deploys_as_a_table() {
        let cloud = Scripted::default();
        cloud.pages.borrow_mut().push(page());
        let mut out = Collected::default();
        execute("shop", &args(), &cloud, &mut out, now()).unwrap();
        let expected = [
            format!(
                "{:<4}  {:<10}  {:<23}  {:<7}  {:<7}  {:<4}  {}",
                "ID", "ENV", "STATE", "COMMIT", "STARTED", "TOOK", "MESSAGE"
            ),
            format!(
                "{:<4}  {:<10}  {:<23}  {:<7}  {:<7}  {}",
                "11aa", "production", "running: infrastructure", "0123456", "5m ago", "-"
            ),
            format!(
                "{:<4}  {:<10}  {:<23}  {:<7}  {:<7}  {:<4}  {}",
                "00tt", "staging", "succeeded", "0123456", "5m ago", "3m2s", "Fix the thing"
            ),
        ];
        assert_eq!(out.lines, expected);
        assert_eq!(
            out.notices,
            ["Showing 2 of 7 deploys (pass -n to show more)"]
        );
    }

    #[test]
    fn asks_for_what_the_flags_say() {
        let cloud = Scripted::default();
        let args = List {
            env: Some("staging".into()),
            state: Some(State::Failed),
            limit: 5,
            ..args()
        };
        execute("shop", &args, &cloud, &mut Collected::default(), now()).unwrap();
        assert_eq!(
            *cloud.queries.borrow(),
            ["env=Some(\"staging\") state=Some(Failed) limit=5"]
        );
    }

    #[test]
    fn json_is_one_array() {
        let cloud = Scripted::default();
        cloud.pages.borrow_mut().push(page());
        let mut out = Collected::default();
        let args = List {
            format: Format::Json,
            ..args()
        };
        execute("shop", &args, &cloud, &mut out, now()).unwrap();
        let printed: serde_json::Value = serde_json::from_str(&out.lines[0]).unwrap();
        assert_eq!(printed[0]["id"], "11aa");
        assert_eq!(printed[1]["conclusion"], "success");
    }

    #[test]
    fn says_when_there_are_none() {
        let mut out = Collected::default();
        execute("shop", &args(), &Scripted::default(), &mut out, now()).unwrap();
        assert!(out.lines.is_empty());
        assert_eq!(out.notices, ["No deploys found."]);
    }
}
