//! The app's cron jobs locally: triggering one now — `Workspaces.TriggerCronJob`,
//! which `encore cron trigger` calls, and the MCP server's `cron_trigger`
//! tool — and running the ones that run locally on schedule while a session
//! is open.
//!
//! What the platform does when a job is due is send a `POST` for its path to
//! the service that declares it, and that is what a run here does, through
//! the service proxy, with the headers the platform's gateway hands the
//! service:
//!
//! - `x-encore-meta-caller: encore:platform`, the caller it names once it has
//!   verified the platform's signature;
//! - `x-encore-cron-trigger`: `manual` for a run asked for now, as for one
//!   started from the dashboard, and `scheduled` for one that was due;
//! - `x-encore-cron-execution`, the run's id, which the platform sends the
//!   same each time it sends a run, so a job's endpoint can take it as an
//!   idempotency key. A new one for each run, unless the caller of a
//!   trigger names one to send a run again as the platform's retry of it
//!   would be;
//! - `x-request-id`, the run's id too, as the platform sends it.
//!
//! The service proxy marks a request with the cron headers as a cron job's
//! run in the feed.
//!
//! # On schedule
//!
//! A job runs locally if its declaration says so (`run_in.local`), unless
//! the workspace overrides that: an override is the developer's, kept in the
//! management database for the checkout, set through
//! `Workspaces.SetCronJobOverride` or the MCP server's `cron_set`. While a
//! session of the workspace is open and serving, [`schedule`] looks at each
//! minute's start, in UTC as the platform's schedules are, and runs every
//! job that runs locally and is due. Nothing runs while no session is open,
//! and what was due then is not made up for. A test session runs nothing on
//! schedule. A run on schedule is a request like any other: it starts the
//! service it is for if it is not running, and keeps it from being stopped
//! as idle, as a request from anything else would.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Weak};
use std::time::Duration;

use chrono::{DateTime, Datelike, TimeDelta, Timelike, Utc};
use encore_lib::metapb;
use encore_migrate::rusqlite;
use encore_parser::cron::Expression;
use encore_reqauth::platform;
use tonic::Status;

use super::call::{self, random_hex};
use super::{Registry, Workspace, WorkspaceId};
use crate::daemon::pb;
use crate::daemon::store::StoreError;

/// The header naming a call's caller.
const CALLER_HEADER: &str = "x-encore-meta-caller";

/// The header the platform sends a run's id in a second time.
const REQUEST_ID_HEADER: &str = "x-request-id";

/// Why the platform runs a job it was asked to run now.
const MANUAL: &str = "manual";

/// Why the platform runs a job that was due.
const SCHEDULED: &str = "scheduled";

/// The name a run on schedule attaches to the session as, while it runs.
const SCHEDULED_CLIENT: &str = "cron";

/// How long a run on schedule may take before it is given up on.
const SCHEDULED_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// How far ahead the next run of a job is looked for: a schedule that names
/// no day in a year (`0 0 31 2 *`) never runs.
const LOOKAHEAD: TimeDelta = TimeDelta::days(366);

/// What to trigger, and how.
pub struct Trigger {
    pub app_root: String,
    /// The job's name.
    pub job: String,
    /// The run's id. Empty makes a new one.
    pub execution_id: String,
    /// See `CallRequest.rebuild`.
    pub rebuild: bool,
    /// See `CallRequest.environ`.
    pub environ: Vec<String>,
    /// See `CallRequest.timeout_seconds`.
    pub timeout_seconds: u32,
    /// See `CallRequest.client`.
    pub client: String,
}

/// A job that was triggered, and what its endpoint answered.
pub struct Triggered {
    pub schedule: String,
    pub service: String,
    pub path: String,
    /// The id the run was sent with.
    pub execution_id: String,
    pub called: pb::CallResponse,
}

/// Runs the job `run` names now, as the platform does when it is due.
pub async fn trigger(registry: &Arc<Registry>, run: Trigger) -> Result<Triggered, Status> {
    let meta = crate::daemon::app_meta(registry, Path::new(&run.app_root)).await?;
    let job = find(&meta, &run.job)?;
    let execution_id = match run.execution_id.trim() {
        "" => random_hex::<8>(),
        id => id.to_string(),
    };
    let headers = platform_headers(MANUAL, &execution_id);
    let called = call::call(
        registry,
        pb::CallRequest {
            app_root: run.app_root,
            method: "POST".into(),
            path: job.target_path.clone(),
            service: job.target_service.clone(),
            gateway: String::new(),
            headers,
            body: Vec::new(),
            rebuild: run.rebuild,
            environ: run.environ,
            timeout_seconds: run.timeout_seconds,
            client: run.client,
        },
    )
    .await?;
    Ok(Triggered {
        schedule: job.schedule,
        service: job.target_service,
        path: job.target_path,
        execution_id,
        called,
    })
}

/// The headers the platform's gateway hands a job's service with a run:
/// why it runs (`trigger`), and its id.
fn platform_headers(trigger: &str, execution_id: &str) -> HashMap<String, String> {
    HashMap::from([
        (CALLER_HEADER.to_string(), platform::CALLER.to_string()),
        (
            platform::CRON_TRIGGER_HEADER.to_string(),
            trigger.to_string(),
        ),
        (
            platform::CRON_EXECUTION_HEADER.to_string(),
            execution_id.to_string(),
        ),
        (REQUEST_ID_HEADER.to_string(), execution_id.to_string()),
    ])
}

/// The definition of the job called `name` in `meta`.
fn find(meta: &encore_parser::AppProto, name: &str) -> Result<metapb::CronJobDef, Status> {
    let jobs = meta
        .data
        .resources
        .as_ref()
        .map(|resources| &resources.cron_jobs);
    let Some(job) = jobs.and_then(|jobs| jobs.get(name)) else {
        let mut names: Vec<&str> = jobs
            .into_iter()
            .flat_map(|jobs| jobs.keys().map(String::as_str))
            .collect();
        names.sort_unstable();
        return Err(Status::not_found(match names.as_slice() {
            [] => "this app declares no cron jobs".to_string(),
            names => format!(
                "cron job {name:?} not found; available cron jobs: {}",
                names.join(", ")
            ),
        }));
    };
    let def = job.def.clone().unwrap_or_default();
    if def.target_service.is_empty() || def.target_path.is_empty() {
        return Err(Status::failed_precondition(format!(
            "cron job {name:?} is missing a target service or path in app metadata"
        )));
    }
    Ok(def)
}

/// The app's cron jobs, by name.
fn jobs(meta: &encore_parser::AppProto) -> impl Iterator<Item = (&String, metapb::CronJobDef)> {
    meta.data
        .resources
        .iter()
        .flat_map(|resources| &resources.cron_jobs)
        .map(|(name, job)| (name, job.def.clone().unwrap_or_default()))
}

/// When a job runs, read from the metadata's `schedule`: `every:<minutes>`
/// or `schedule:<cron expression>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Schedule {
    /// Every so many minutes, laid out over the day from midnight UTC, as the
    /// platform lays them out: at the minutes of the day it divides.
    Every(u32),
    /// At the minutes the expression names, in UTC.
    Cron(Expression),
}

impl Schedule {
    /// Reads a schedule as the metadata has it. `None` for one it cannot
    /// read, which the parser would not have written.
    pub fn parse(schedule: &str) -> Option<Self> {
        match schedule.split_once(':')? {
            ("every", minutes) => match minutes.parse() {
                Ok(0) | Err(_) => None,
                Ok(minutes) => Some(Self::Every(minutes)),
            },
            ("schedule", expr) => Expression::parse(expr).ok().map(Self::Cron),
            _ => None,
        }
    }

    /// Whether a run is due in the minute `at` is in.
    pub fn is_due(&self, at: DateTime<Utc>) -> bool {
        match self {
            Self::Every(minutes) => (at.hour() * 60 + at.minute()).is_multiple_of(*minutes),
            Self::Cron(expr) => expr.matches(
                at.minute(),
                at.hour(),
                at.day(),
                at.month(),
                at.weekday().num_days_from_sunday(),
            ),
        }
    }

    /// The start of the first minute after the one `after` is in that a run
    /// is due in, if there is one within [`LOOKAHEAD`].
    pub fn next_after(&self, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let mut at = minute_of(after) + TimeDelta::minutes(1);
        let end = after + LOOKAHEAD;
        while at <= end {
            if self.is_due(at) {
                return Some(at);
            }
            at += TimeDelta::minutes(1);
        }
        None
    }
}

/// The start of the minute `at` is in.
fn minute_of(at: DateTime<Utc>) -> DateTime<Utc> {
    at.with_second(0)
        .and_then(|at| at.with_nanosecond(0))
        .unwrap_or(at)
}

/// Whether a job declared as `def` runs locally, given the workspace's
/// override of it.
fn runs_locally(def: &metapb::CronJobDef, override_local: Option<bool>) -> bool {
    override_local.unwrap_or_else(|| declared_local(def))
}

/// Whether a job's declaration has it run locally: `run_in.local`, false
/// when it does not say.
fn declared_local(def: &metapb::CronJobDef) -> bool {
    def.run_in.as_ref().and_then(|run_in| run_in.local) == Some(true)
}

/// A cron job of the app, and whether it runs on schedule in a workspace.
#[derive(Debug, Clone, PartialEq)]
pub struct JobState {
    pub name: String,
    pub title: String,
    /// As the metadata has it: `every:<minutes>` or `schedule:<expr>`.
    pub schedule: String,
    pub service: String,
    pub path: String,
    /// Whether its declaration has it run locally.
    pub declared_local: bool,
    /// The workspace's override of that, if it has one.
    pub override_local: Option<bool>,
    /// Whether it runs on schedule: the override, else the declaration.
    pub run_locally: bool,
    /// When it next runs on schedule, if it runs locally and a session of
    /// the workspace is serving.
    pub next_run: Option<DateTime<Utc>>,
}

impl JobState {
    fn of(
        name: &str,
        def: &metapb::CronJobDef,
        override_local: Option<bool>,
        serving: bool,
        now: DateTime<Utc>,
    ) -> Self {
        let run_locally = runs_locally(def, override_local);
        let next_run = match run_locally && serving {
            true => Schedule::parse(&def.schedule).and_then(|s| s.next_after(now)),
            false => None,
        };
        Self {
            name: name.to_string(),
            title: def.title.clone().unwrap_or_default(),
            schedule: def.schedule.clone(),
            service: def.target_service.clone(),
            path: def.target_path.clone(),
            declared_local: declared_local(def),
            override_local,
            run_locally,
            next_run,
        }
    }
}

/// The app's cron jobs, by name, and whether each runs on schedule in the
/// workspace at `app_root`.
pub async fn list(registry: &Arc<Registry>, app_root: &Path) -> Result<Vec<JobState>, Status> {
    let meta = crate::daemon::app_meta(registry, app_root).await?;
    let id = WorkspaceId::resolve(app_root);
    let overrides = overrides(registry, &id).map_err(store_status)?;
    let serving = registry.get(app_root).is_some_and(|ws| ws.is_serving());
    let now = Utc::now();
    Ok(jobs(&meta)
        .map(|(name, def)| JobState::of(name, &def, overrides.get(name).copied(), serving, now))
        .collect())
}

/// Sets whether the job `job` runs on schedule in the workspace at
/// `app_root`, whatever its declaration says, or with `None` clears that so
/// its declaration decides. Returns the job as it now is.
pub async fn set_override(
    registry: &Arc<Registry>,
    app_root: &Path,
    job: &str,
    run_locally: Option<bool>,
) -> Result<JobState, Status> {
    let meta = crate::daemon::app_meta(registry, app_root).await?;
    let def = find(&meta, job)?;
    let store = registry.store().ok_or_else(|| {
        Status::unavailable("daemon management database is unavailable; cannot save override")
    })?;
    let id = WorkspaceId::resolve(app_root);
    store
        .transaction(|tx| {
            match run_locally {
                Some(run_locally) => tx.execute(
                    "INSERT OR REPLACE INTO cron_job_override \
                     (app_id, workspace, job, run_locally, updated_at) \
                     VALUES (?1, ?2, ?3, ?4, datetime('now'))",
                    rusqlite::params![id.cluster.name, id.worktree, job, run_locally],
                )?,
                None => tx.execute(
                    "DELETE FROM cron_job_override \
                     WHERE app_id = ?1 AND workspace = ?2 AND job = ?3",
                    rusqlite::params![id.cluster.name, id.worktree, job],
                )?,
            };
            Ok(())
        })
        .map_err(store_status)?;
    let serving = registry.get(app_root).is_some_and(|ws| ws.is_serving());
    Ok(JobState::of(job, &def, run_locally, serving, Utc::now()))
}

/// The workspace's overrides, by job name. None without a store.
fn overrides(registry: &Registry, id: &WorkspaceId) -> Result<BTreeMap<String, bool>, StoreError> {
    let Some(store) = registry.store() else {
        return Ok(BTreeMap::new());
    };
    store.query(|conn| {
        let mut stmt = conn.prepare(
            "SELECT job, run_locally FROM cron_job_override \
             WHERE app_id = ?1 AND workspace = ?2",
        )?;
        let rows = stmt.query_map(rusqlite::params![id.cluster.name, id.worktree], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })
}

fn store_status(err: StoreError) -> Status {
    Status::internal(format!("the management database: {err}"))
}

/// Runs the jobs that run locally on schedule for as long as the session
/// `workspace` is open: at the start of each minute it is serving, every one
/// that is due. Ends with the session, or with the daemon's registry.
pub(super) fn schedule(registry: Weak<Registry>, workspace: Arc<Workspace>) {
    tokio::spawn(async move {
        let done = workspace.done();
        // The minute last looked at, so that a wake a moment early (the wall
        // clock and the timer's are not the same clock) does not run it twice.
        let mut last: Option<DateTime<Utc>> = None;
        loop {
            let now = Utc::now();
            let next = minute_of(now) + TimeDelta::minutes(1);
            let wait = (next - now).to_std().unwrap_or_default();
            tokio::select! {
                _ = done.cancelled() => return,
                _ = tokio::time::sleep(wait) => {}
            }
            // The minute it is now: one slept through, as a machine asleep
            // sleeps through it, is not made up for.
            let minute = minute_of(Utc::now());
            if last.is_some_and(|last| minute <= last) {
                continue;
            }
            last = Some(minute);
            let Some(registry) = registry.upgrade() else {
                return;
            };
            if workspace.is_closed() {
                return;
            }
            // On a task of its own: reading the metadata waits for the parse
            // to catch up, which can take longer than a minute, and the next
            // minute is to be looked at on time all the same.
            if workspace.is_serving() {
                let workspace = workspace.clone();
                tokio::spawn(async move { run_due(&registry, &workspace, minute).await });
            }
        }
    });
}

/// Starts a run of each job that runs locally in `workspace` and is due in
/// `minute`.
async fn run_due(registry: &Arc<Registry>, workspace: &Arc<Workspace>, minute: DateTime<Utc>) {
    let app_root = &workspace.id.app_root;
    let meta = match crate::daemon::app_meta(registry, app_root).await {
        Ok(meta) => meta,
        // A source that does not parse names no jobs to run; the session
        // says what is wrong with it.
        Err(status) => {
            tracing::debug!(app_root = %app_root.display(), error = status.message(), "no cron jobs run on schedule: no metadata");
            return;
        }
    };
    let overrides = match overrides(registry, &workspace.id) {
        Ok(overrides) => overrides,
        Err(err) => {
            tracing::warn!(app_root = %app_root.display(), %err, "no cron jobs run on schedule: reading the overrides failed");
            return;
        }
    };
    for (name, def) in jobs(&meta) {
        if !runs_locally(&def, overrides.get(name).copied())
            || def.target_service.is_empty()
            || def.target_path.is_empty()
        {
            continue;
        }
        if !Schedule::parse(&def.schedule).is_some_and(|s| s.is_due(minute)) {
            continue;
        }
        let (registry, workspace, name) = (registry.clone(), workspace.clone(), name.clone());
        tokio::spawn(async move { run_scheduled(&registry, &workspace, &name, def).await });
    }
}

/// Runs the job `name`, declared as `def`, as the platform does when it is
/// due, in the session `workspace` and only there: a session that closed
/// meanwhile runs nothing. Stale services are not rebuilt first: whether a
/// change is rebuilt is each client's call.
async fn run_scheduled(
    registry: &Registry,
    workspace: &Workspace,
    name: &str,
    def: metapb::CronJobDef,
) {
    let execution_id = random_hex::<8>();
    let req = pb::CallRequest {
        app_root: workspace.id.app_root.to_string_lossy().into_owned(),
        method: "POST".into(),
        path: def.target_path,
        service: def.target_service,
        gateway: String::new(),
        headers: platform_headers(SCHEDULED, &execution_id),
        body: Vec::new(),
        rebuild: false,
        environ: Vec::new(),
        timeout_seconds: SCHEDULED_TIMEOUT.as_secs() as u32,
        client: SCHEDULED_CLIENT.into(),
    };
    let app_root = workspace.id.app_root.display();
    match call::call_open(
        registry,
        workspace,
        req,
        reqwest::Method::POST,
        SCHEDULED_TIMEOUT,
    )
    .await
    {
        Ok(called) => {
            tracing::info!(%app_root, job = name, execution_id, status = called.status, "ran cron job on schedule")
        }
        Err(status) => {
            tracing::warn!(%app_root, job = name, execution_id, error = status.message(), "running cron job on schedule failed")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn reads_the_schedules_the_metadata_has() {
        assert_eq!(Schedule::parse("every:30"), Some(Schedule::Every(30)));
        assert!(matches!(
            Schedule::parse("schedule:0 4 * * *"),
            Some(Schedule::Cron(_))
        ));
        for unreadable in ["every:0", "every:x", "schedule:@daily", "30", ""] {
            assert_eq!(Schedule::parse(unreadable), None, "{unreadable}");
        }
    }

    /// `every` is laid out over the day from midnight UTC, as the platform
    /// lays it out.
    #[test]
    fn every_is_due_at_the_minutes_of_the_day_it_divides() {
        let every = Schedule::parse("every:90").unwrap();
        assert!(every.is_due(at("2026-11-24T00:00:00Z")));
        assert!(every.is_due(at("2026-11-24T01:30:42Z")));
        assert!(!every.is_due(at("2026-11-24T01:00:00Z")));
        assert_eq!(
            every.next_after(at("2026-11-24T01:30:00Z")),
            Some(at("2026-11-24T03:00:00Z"))
        );
    }

    #[test]
    fn a_cron_expression_is_due_in_utc() {
        // 24 November 2026 is a Tuesday.
        let mondays = Schedule::parse("schedule:0 9 * * MON").unwrap();
        assert!(!mondays.is_due(at("2026-11-24T09:00:00Z")));
        assert!(mondays.is_due(at("2026-11-30T09:00:00Z")));
        assert!(!mondays.is_due(at("2026-11-30T09:00:00+01:00")));
        assert_eq!(
            mondays.next_after(at("2026-11-24T12:00:00Z")),
            Some(at("2026-11-30T09:00:00Z"))
        );
        // Never: there is no 31 February.
        let never = Schedule::parse("schedule:0 0 31 2 *").unwrap();
        assert_eq!(never.next_after(at("2026-11-24T12:00:00Z")), None);
    }

    #[test]
    fn a_job_runs_locally_as_declared_unless_overridden() {
        let declared = |local: Option<bool>| metapb::CronJobDef {
            run_in: local.map(|local| metapb::CronJobRunIn { local: Some(local) }),
            ..Default::default()
        };
        assert!(!runs_locally(&declared(None), None));
        assert!(!runs_locally(&declared(Some(false)), None));
        assert!(runs_locally(&declared(Some(true)), None));
        assert!(runs_locally(&declared(None), Some(true)));
        assert!(!runs_locally(&declared(Some(true)), Some(false)));
    }

    /// An override is the workspace's: kept, read back, and cleared again.
    #[tokio::test]
    async fn an_override_is_kept_for_its_workspace() {
        let store = Arc::new(
            crate::daemon::store::DaemonStore::in_memory()
                .await
                .unwrap(),
        );
        let registry = Registry::new(super::super::Deps {
            dashboard: None,
            secrets: Arc::new(crate::daemon::secrets::SecretManager::offline()),
            store: Some(store),
            test_runs: Arc::default(),
            shutdown: tokio_util::sync::CancellationToken::new(),
        });
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path();
        std::fs::write(app.join("encore.app.json"), "{}").unwrap();
        let svc = app.join("reports");
        std::fs::create_dir_all(&svc).unwrap();
        std::fs::write(
            svc.join("encore.service.json"),
            r#"{ "name": "reports", "lang": "typescript", "dev": { "cmd": ["true"] } }"#,
        )
        .unwrap();
        std::fs::write(
            svc.join("jobs.ts"),
            "import { CronJob } from \"@encore.dev/sdk/cron\";\n\
             export const a = new CronJob(\"digest\", { path: \"/digest\", every: \"1h\", runIn: { local: true } });\n\
             export const b = new CronJob(\"cleanup\", { path: \"/cleanup\", schedule: \"0 4 * * *\" });\n",
        )
        .unwrap();

        let listed = |jobs: Vec<JobState>| -> Vec<(String, bool, Option<bool>, bool)> {
            jobs.into_iter()
                .map(|j| (j.name, j.declared_local, j.override_local, j.run_locally))
                .collect()
        };
        let s = |v: &str| v.to_string();
        assert_eq!(
            listed(list(&registry, app).await.unwrap()),
            [
                (s("cleanup"), false, None, false),
                (s("digest"), true, None, true)
            ]
        );

        let cleanup = set_override(&registry, app, "cleanup", Some(true))
            .await
            .unwrap();
        assert!(cleanup.run_locally && cleanup.override_local == Some(true));
        set_override(&registry, app, "digest", Some(false))
            .await
            .unwrap();
        assert_eq!(
            listed(list(&registry, app).await.unwrap()),
            [
                (s("cleanup"), false, Some(true), true),
                (s("digest"), true, Some(false), false)
            ]
        );

        set_override(&registry, app, "digest", None).await.unwrap();
        assert_eq!(
            listed(list(&registry, app).await.unwrap())[1],
            (s("digest"), true, None, true)
        );

        let missing = set_override(&registry, app, "nope", Some(true))
            .await
            .unwrap_err();
        assert_eq!(missing.code(), tonic::Code::NotFound, "{missing:?}");
    }
}
