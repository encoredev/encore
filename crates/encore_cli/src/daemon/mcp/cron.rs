//! The cron tools: running one of the app's cron jobs now, as the platform
//! runs it when it is due, and which of them run on schedule while the app's
//! session is open (`workspace::cron`).

use std::fmt::Write as _;
use std::path::Path;

use serde_json::{Map, Value, json};

use super::{Tools, answer, flag, text};
use crate::daemon::workspace;

impl Tools {
    pub(super) async fn cron_trigger(&self, args: &Map<String, Value>) -> Result<String, String> {
        let job = text(args, "job").ok_or("`job` is required: the cron job's name")?;
        let triggered = workspace::cron::trigger(
            &self.daemon.workspaces,
            workspace::cron::Trigger {
                app_root: self.app_root()?,
                job: job.clone(),
                execution_id: text(args, "execution_id").unwrap_or_default(),
                rebuild: flag(args, "rebuild").unwrap_or(true),
                // The client's environment is not to be had, as for `call`.
                environ: Vec::new(),
                timeout_seconds: 0,
                client: self.client.clone(),
            },
        )
        .await
        .map_err(|status| status.message().to_string())?;
        Ok(format!(
            "triggered cron job {job} ({}): POST {} on {}, execution {}\n\n{}",
            triggered.schedule,
            triggered.path,
            triggered.service,
            triggered.execution_id,
            answer(triggered.called)
        ))
    }

    pub(super) async fn cron_list(&self) -> Result<String, String> {
        let jobs = workspace::cron::list(&self.daemon.workspaces, Path::new(&self.app_root()?))
            .await
            .map_err(|status| status.message().to_string())?;
        if jobs.is_empty() {
            return Ok("the app declares no cron jobs".to_string());
        }
        let mut out = String::new();
        for job in &jobs {
            let _ = writeln!(out, "{}", describe(job));
        }
        Ok(out)
    }

    pub(super) async fn cron_set(&self, args: &Map<String, Value>) -> Result<String, String> {
        let job = text(args, "job").ok_or("`job` is required: the cron job's name")?;
        let run_locally = match text(args, "run_locally").as_deref() {
            Some("on") => Some(true),
            Some("off") => Some(false),
            Some("declared") => None,
            _ => {
                return Err(
                    "`run_locally` is required: \"on\", \"off\", or \"declared\" to have \
                    the job's declaration decide"
                        .to_string(),
                );
            }
        };
        let state = workspace::cron::set_override(
            &self.daemon.workspaces,
            Path::new(&self.app_root()?),
            &job,
            run_locally,
        )
        .await
        .map_err(|status| status.message().to_string())?;
        Ok(describe(&state))
    }
}

/// One line on a job: when it runs, where its request goes, and whether and
/// why it runs on schedule locally.
fn describe(job: &workspace::cron::JobState) -> String {
    let declared = match job.declared_local {
        true => "declared to run locally",
        false => "not declared to run locally",
    };
    let local = match (job.run_locally, job.override_local) {
        (true, Some(_)) => format!("runs locally (overridden; {declared})"),
        (false, Some(_)) => format!("does not run locally (overridden; {declared})"),
        (true, None) => format!("runs locally ({declared})"),
        (false, None) => format!("does not run locally ({declared})"),
    };
    let next = match job.next_run {
        Some(at) => format!(", next at {}", at.format("%Y-%m-%d %H:%M UTC")),
        None if job.run_locally => ", once a session is open".to_string(),
        None => String::new(),
    };
    format!(
        "{} ({}): POST {} on {}; {local}{next}",
        job.name, job.schedule, job.path, job.service
    )
}

/// The cron tools, as `tools/list` describes them.
pub(super) fn tools() -> Vec<Value> {
    vec![
        json!({
            "name": "cron_list",
            "description": "List the app's cron jobs with their schedules, target service and \
                path, and whether local scheduling is enabled. While a session is open, the \
                daemon runs enabled jobs on schedule in UTC (with \
                `x-encore-cron-trigger: scheduled`); nothing runs when no session is open. A job \
                runs locally if enabled in its declaration (`run_in.local`, off by default) or \
                overridden for this checkout via `cron_set`.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": { "readOnlyHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "cron_set",
            "description": "Enable or disable local scheduled runs for a cron job in this \
                checkout, or reset it to follow its declaration. Overrides persist across \
                sessions and take effect at the next minute in an open session. To run a job \
                immediately, use `cron_trigger`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "job": { "type": "string", "description": "The cron job's name." },
                    "run_locally": {
                        "type": "string",
                        "enum": ["on", "off", "declared"],
                        "description": "\"on\" or \"off\": whether the job runs on schedule while \
                            the app's session is open, whatever its declaration says. \
                            \"declared\": clear the override, so the declaration decides."
                    }
                },
                "required": ["job", "run_locally"]
            },
            "annotations": { "readOnlyHint": false, "idempotentHint": true, "openWorldHint": false },
        }),
        json!({
            "name": "cron_trigger",
            "description": "Run a cron job immediately by sending a POST request to its target \
                service and path through the service proxy, with platform headers \
                (`x-encore-meta-caller: encore:platform`, `x-encore-cron-trigger: manual`, and \
                `x-encore-cron-execution` as the execution/idempotency ID). Returns the same \
                response details as `call`, regardless of whether local scheduling is enabled.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "job": { "type": "string", "description": "The cron job's name." },
                    "execution_id": {
                        "type": "string",
                        "description": "The run's id, sent in `x-encore-cron-execution`. Left \
                            out, a new one. Send one again to run the job as the platform's retry \
                            of that run would."
                    },
                    "rebuild": {
                        "type": "boolean",
                        "description": "Rebuild stale services first, as `call` does. Default true."
                    }
                },
                "required": ["job"]
            },
            "annotations": { "readOnlyHint": false, "openWorldHint": false },
        }),
    ]
}
