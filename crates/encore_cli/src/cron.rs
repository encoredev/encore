//! `encore cron`: running one of the app's cron jobs now, as the platform
//! runs it when it is due.

use std::io::Write as _;

use clap::Subcommand;
use encore_daemon_api as v3;

use crate::{api, daemon_api, find_app_root, run_log, runtime, said, term, workspace};

#[derive(Subcommand)]
pub enum CronCommands {
    /// Trigger a cron job immediately
    ///
    /// Runs one of the app's cron jobs right away, just as Encore does when
    /// it is scheduled: sends a POST request to the job's endpoint on the
    /// owning service with the platform headers
    /// (`x-encore-meta-caller: encore:platform`,
    /// `x-encore-cron-trigger: manual`, and the execution ID in
    /// `x-encore-cron-execution`). Starts any required services first, prints
    /// the response and resulting logs, and exits with an error if the
    /// endpoint returns a non-2xx status.
    ///
    /// Works whether or not the job is also running on its schedule in an
    /// open session.
    Trigger {
        /// Name of the cron job to trigger
        job: String,
        /// Execution ID to send (defaults to a new ID; reuse an ID to simulate a retry)
        #[arg(long)]
        execution_id: Option<String>,
        /// Run against currently running services without rebuilding stale ones first
        #[arg(long)]
        no_rebuild: bool,
    },
}

/// Runs an `encore cron` subcommand.
pub fn run(cmd: CronCommands) -> anyhow::Result<()> {
    let socket_path = crate::daemon::default_socket_path()?;
    let app_root = find_app_root()?;
    match cmd {
        CronCommands::Trigger {
            job,
            execution_id,
            no_rebuild,
        } => {
            let triggered = runtime()?.block_on(async {
                let api = daemon_api(&socket_path).await?;
                api.workspaces
                    .trigger_cron_job(v3::TriggerCronJobRequest {
                        workspace: workspace(&app_root, None),
                        job: job.clone(),
                        execution_id: execution_id.unwrap_or_default(),
                        rebuild: !no_rebuild,
                        environ: std::env::vars().map(|(k, v)| format!("{k}={v}")).collect(),
                        client: "encore cron trigger".into(),
                        ..Default::default()
                    })
                    .await
                    // The daemon's message says what there is instead.
                    .map_err(said)
                    .map(|triggered| triggered.into_owned())
            })?;
            print(&job, &triggered)
        }
    }
}

/// Prints what triggering `job` answered, failing if the job's endpoint did not
/// answer with a 2xx.
fn print(job: &str, triggered: &v3::TriggerCronJobResponse) -> anyhow::Result<()> {
    let call = triggered.call.as_option().cloned().unwrap_or_default();
    println!(
        "triggered cron job {job}: POST {} on {} · execution {} · HTTP {} · {} ms",
        triggered.path, triggered.service, triggered.execution_id, call.status, call.duration_ms
    );
    if !call.trace_id.is_empty() {
        println!("trace {}", call.trace_id);
    }
    let body = String::from_utf8_lossy(&call.body);
    if !body.trim().is_empty() {
        println!("\n{}", body.trim_end());
    }

    let events: Vec<_> = call
        .events
        .iter()
        .map(api::down::<_, crate::daemon::pb::RunMessage>)
        .filter_map(crate::run_ui::to_event)
        .collect();
    if !events.is_empty() {
        println!();
        let query = run_log::Query {
            all: true,
            ..Default::default()
        };
        let stdout = std::io::stdout();
        run_log::print(
            &events,
            &query,
            &mut stdout.lock(),
            term::colors_enabled_stdout(),
        )?;
    }
    let mut stderr = std::io::stderr();
    if !call.stale.is_empty() {
        writeln!(
            stderr,
            "note: {} responded from a build older than the current source",
            call.stale.join(", ")
        )?;
    }
    for problem in &call.problems {
        writeln!(stderr, "problem: {}", problem.summary)?;
    }

    if !(200..300).contains(&call.status) {
        anyhow::bail!(
            "cron job {job} failed: endpoint returned HTTP {}",
            call.status
        );
    }
    Ok(())
}
