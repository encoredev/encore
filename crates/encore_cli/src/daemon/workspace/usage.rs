//! What a session's run tells product telemetry about how far someone got with
//! their app, read off the run's output in the [hub](super::hub), which sees
//! every message of a session:
//!
//! * `first_run_ok`, once per install: the first time one of the app's
//!   services started and ran.
//! * `first_request_served`, once per install: the first HTTP request one of
//!   the app's services answered without an error, not counting a cron job's
//!   or a test's. A call between services counts too: the gateway's forward
//!   of a request is one, so the two cannot be told apart by their spans, and
//!   a call between services is almost always made for a request that came
//!   first.
//! * `run.problem`: what stopped the run, by kind only (parse, build, startup,
//!   crash, a migration, config), once per kind and session so that a crash
//!   loop or a run of failing saves is one event. A session that could not
//!   start at all says so too, as kind `session`, from [`session_failed`] and
//!   [`app_port_taken`].
//!
//! None of them says what the app or its parts are called, what failed or how:
//! no names, paths, messages or output. Each says whether this install has
//! seen a service run before (`ran_before`), which is what tells someone
//! stuck on their first run from someone in the middle of their work, and
//! carries the app's Encore Cloud id as its PostHog group when it is linked.
//!
//! Test sessions report nothing: a test's services starting is not someone
//! running their app.

use std::collections::HashSet;

use serde_json::{Value, json};

use crate::daemon::pb::{
    RunMessage, RunProblemKind, RunRequestSource, RunResourceKind, RunUnitState, run_message::Msg,
};
use crate::telemetry::Properties;

/// The most requests tracked at once, waiting for their end. Past it, new ones
/// are not tracked: only one needs to be.
const MAX_TRACKED: usize = 256;

/// An event to send: its name, its properties and whether it is sent once per
/// install.
#[derive(Debug, PartialEq)]
pub(crate) struct Report {
    pub event: &'static str,
    pub properties: Properties,
    pub once: bool,
}

impl Report {
    pub(crate) fn send(self) {
        if self.once {
            crate::telemetry::send_once(self.event, self.properties);
        } else {
            crate::telemetry::send(self.event, self.properties);
        }
    }
}

/// What one session has reported, so that each thing is reported once.
#[derive(Debug, Default)]
pub(crate) struct Usage {
    /// The app's Encore Cloud id, when it is linked.
    cloud_id: Option<String>,
    ran: bool,
    served: bool,
    /// The kinds of problem reported.
    problems: HashSet<i32>,
    /// The HTTP requests that have started and not ended.
    requests: HashSet<u64>,
}

impl Usage {
    pub(crate) fn new(cloud_id: Option<String>) -> Self {
        Usage {
            cloud_id,
            ..Usage::default()
        }
    }

    /// What `msg` gives to report, if anything. `ran_before` says whether this
    /// install has had a service run before; it is only asked when there is a
    /// problem to report.
    pub(crate) fn observe(
        &mut self,
        msg: &RunMessage,
        ran_before: impl FnOnce() -> bool,
    ) -> Option<Report> {
        match msg.msg.as_ref()? {
            Msg::ServiceState(state)
                if !self.ran && !state.frontend && state.state() == RunUnitState::Active =>
            {
                self.ran = true;
                let mut properties = self.properties();
                properties.insert("lang".to_owned(), state.lang.clone().into());
                Some(Report {
                    event: "first_run_ok",
                    properties,
                    once: true,
                })
            }
            Msg::RequestStarted(started)
                if !self.served
                    && started.source() == RunRequestSource::Http
                    && started.test_id.is_empty()
                    && self.requests.len() < MAX_TRACKED =>
            {
                self.requests.insert(started.id);
                None
            }
            Msg::RequestEnded(ended) if self.requests.remove(&ended.id) => {
                let answered = (100..500).contains(&ended.status) && !ended.error;
                if self.served || !answered {
                    return None;
                }
                self.served = true;
                self.requests.clear();
                let mut properties = self.properties();
                properties.insert("status".to_owned(), ended.status.into());
                Some(Report {
                    event: "first_request_served",
                    properties,
                    once: true,
                })
            }
            Msg::Problem(problem) if self.problems.insert(problem.kind) => {
                let kind = match problem.kind() {
                    RunProblemKind::Parse => "parse",
                    RunProblemKind::Build => "build",
                    RunProblemKind::Startup | RunProblemKind::Unspecified => "startup",
                    RunProblemKind::Crash => "crash",
                    RunProblemKind::PostgresMigration => "postgres_migration",
                    RunProblemKind::ClickhouseMigration => "clickhouse_migration",
                    RunProblemKind::Config => "config",
                };
                let mut properties = self.properties();
                properties.insert("kind".to_owned(), kind.into());
                let resource = problem.resource.as_ref().map(|r| r.kind());
                properties.insert(
                    "resource".to_owned(),
                    resource.and_then(resource_kind).into(),
                );
                properties.insert("attempts".to_owned(), problem.attempts.into());
                properties.insert("previous_build".to_owned(), problem.previous_build.into());
                properties.insert("ran_before".to_owned(), ran_before().into());
                Some(Report {
                    event: "run.problem",
                    properties,
                    once: false,
                })
            }
            _ => None,
        }
    }

    /// What every event of the session says.
    fn properties(&self) -> Properties {
        groups(self.cloud_id.as_deref())
    }
}

/// The `$groups` property that puts an event in the app's PostHog group, as
/// the platform's own events about the app are: empty for an app not linked.
fn groups(cloud_id: Option<&str>) -> Properties {
    let mut properties = Properties::new();
    if let Some(id) = cloud_id {
        properties.insert("$groups".to_owned(), json!({ "app": id }));
    }
    properties
}

fn resource_kind(kind: RunResourceKind) -> Option<&'static str> {
    Some(match kind {
        RunResourceKind::Unspecified => return None,
        RunResourceKind::Service => "service",
        RunResourceKind::Frontend => "frontend",
        RunResourceKind::PostgresDatabase => "postgres_database",
        RunResourceKind::Topic => "topic",
        RunResourceKind::Subscription => "subscription",
        RunResourceKind::Bucket => "bucket",
        RunResourceKind::RedisDatabase => "redis_database",
        RunResourceKind::CronJob => "cron_job",
        RunResourceKind::Secret => "secret",
        RunResourceKind::Gateway => "gateway",
        RunResourceKind::ClickhouseDatabase => "clickhouse_database",
    })
}

/// Whether this install has had a service run before.
pub(crate) fn ran_before() -> bool {
    crate::telemetry::sent("first_run_ok")
}

/// Reports a run that ended before it could do anything: what
/// [`Usage::observe`] reports as a problem, for the errors that end the run
/// instead of being one of its problems. Only whether it was a port already in
/// use is told apart; nothing of the error is sent.
pub(crate) fn session_failed(err: &anyhow::Error) {
    let port_in_use = err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::AddrInUse)
    });
    session_problem(if port_in_use { "port_in_use" } else { "other" });
}

/// Reports a session that could not open because the app port asked for is
/// taken: the commonest way a first `encore run` ends before it starts.
pub(crate) fn app_port_taken() {
    session_problem("port_in_use");
}

fn session_problem(reason: &str) {
    let mut properties = Properties::new();
    properties.insert("kind".to_owned(), "session".into());
    properties.insert("reason".to_owned(), Value::from(reason));
    properties.insert("ran_before".to_owned(), ran_before().into());
    crate::telemetry::send("run.problem", properties);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::pb::{
        RunProblem, RunRequestEnded, RunRequestStarted, RunResourceRef, RunServiceState,
    };

    fn msg(msg: Msg) -> RunMessage {
        RunMessage {
            msg: Some(msg),
            ..Default::default()
        }
    }

    fn service(state: RunUnitState, frontend: bool) -> RunMessage {
        msg(Msg::ServiceState(RunServiceState {
            name: "orders".to_owned(),
            frontend,
            state: state as i32,
            lang: "typescript".to_owned(),
            ..Default::default()
        }))
    }

    fn started(id: u64, source: RunRequestSource, test: &str) -> RunMessage {
        msg(Msg::RequestStarted(RunRequestStarted {
            id,
            source: source as i32,
            test_id: test.to_owned(),
            ..Default::default()
        }))
    }

    fn ended(id: u64, status: u32) -> RunMessage {
        msg(Msg::RequestEnded(RunRequestEnded {
            id,
            status,
            ..Default::default()
        }))
    }

    fn problem(kind: RunProblemKind) -> RunMessage {
        msg(Msg::Problem(RunProblem {
            kind: kind as i32,
            summary: "secret text".to_owned(),
            detail: "more secret text".to_owned(),
            unit: "orders".to_owned(),
            resource: Some(RunResourceRef {
                kind: RunResourceKind::Service as i32,
                name: "orders".to_owned(),
                ..Default::default()
            }),
            attempts: 2,
            ..Default::default()
        }))
    }

    fn event(report: Option<Report>) -> Option<&'static str> {
        report.map(|r| r.event)
    }

    #[test]
    fn the_first_backend_service_up_is_the_first_run() {
        let mut usage = Usage::new(None);
        let never = || unreachable!("only asked for a problem");
        assert_eq!(
            event(usage.observe(&service(RunUnitState::Starting, false), never)),
            None
        );
        assert_eq!(
            event(usage.observe(&service(RunUnitState::Active, true), never)),
            None
        );
        let report = usage
            .observe(&service(RunUnitState::Active, false), never)
            .unwrap();
        assert_eq!(report.event, "first_run_ok");
        assert!(report.once);
        assert_eq!(report.properties["lang"], "typescript");
        // Once a session, not on every restart.
        assert_eq!(
            event(usage.observe(&service(RunUnitState::Active, false), never)),
            None
        );
    }

    #[test]
    fn only_an_http_request_answered_well_is_served() {
        use RunRequestSource::{Cron, Http};
        let mut usage = Usage::new(None);
        let never = || unreachable!("only asked for a problem");
        // A cron job's run, and a test's request.
        usage.observe(&started(1, Cron, ""), never);
        usage.observe(&started(2, Http, "test-1"), never);
        assert_eq!(event(usage.observe(&ended(1, 200), never)), None);
        assert_eq!(event(usage.observe(&ended(2, 200), never)), None);
        // Failed.
        usage.observe(&started(3, Http, ""), never);
        assert_eq!(event(usage.observe(&ended(3, 500), never)), None);
        usage.observe(&started(4, Http, ""), never);
        let report = usage.observe(&ended(4, 404), never).unwrap();
        assert_eq!(report.event, "first_request_served");
        assert_eq!(report.properties["status"], 404);
        usage.observe(&started(5, Http, ""), never);
        assert_eq!(event(usage.observe(&ended(5, 200), never)), None);
    }

    #[test]
    fn a_problem_says_its_kind_once_a_session_and_nothing_of_its_text() {
        let mut usage = Usage::new(Some("app_123".to_owned()));
        let report = usage
            .observe(&problem(RunProblemKind::Build), || true)
            .unwrap();
        assert_eq!(report.event, "run.problem");
        assert!(!report.once);
        assert_eq!(report.properties["kind"], "build");
        assert_eq!(report.properties["resource"], "service");
        assert_eq!(report.properties["ran_before"], true);
        assert_eq!(report.properties["$groups"], json!({ "app": "app_123" }));
        let sent = serde_json::to_string(&report.properties).unwrap();
        assert!(
            !sent.contains("secret") && !sent.contains("orders"),
            "{sent}"
        );

        assert_eq!(
            event(usage.observe(&problem(RunProblemKind::Build), || true)),
            None
        );
        assert_eq!(
            event(usage.observe(&problem(RunProblemKind::PostgresMigration), || false)),
            Some("run.problem")
        );
    }

    #[test]
    fn an_app_not_linked_has_no_group() {
        let mut usage = Usage::new(None);
        let report = usage
            .observe(&problem(RunProblemKind::Parse), || false)
            .unwrap();
        assert!(!report.properties.contains_key("$groups"));
    }
}
