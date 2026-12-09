//! What an app is doing right now, folded from what its run has reported.
//!
//! The run reports changes; a client that joins late needs the sum of them.
//! [`StateDoc`] is that sum, kept by the hub as messages pass through it, and
//! it is all of a run the daemon holds in memory — the messages themselves are
//! in the telemetry store.
//!
//! It can be read two ways: as a [`WorkspaceState`] document, for a client that
//! asks what the app is doing, and as the handful of [`RunMessage`]s that would
//! bring a fresh client to the same state ([`StateDoc::replay`]), for one that
//! is about to follow the stream and expects to be told everything by it.

use std::collections::{BTreeMap, VecDeque};

use crate::daemon::pb::{
    RunDatabaseState, RunGateways, RunInfraState, RunMessage, RunPolicyReport, RunProblem,
    RunReload, RunRequestStarted, RunResourceKind, RunServiceState, RunStale, RunStarted, RunStats,
    RunUnitState, WorkspaceState, run_message::Msg,
};

/// How far back usage samples are kept.
const STATS_HISTORY_MS: u64 = 5 * 60 * 1000;

/// How many usage samples are kept at most: five minutes of them, one every
/// two seconds.
const STATS_HISTORY: usize = 150;

/// A piece of state and when it was last reported.
#[derive(Clone, Debug)]
struct At<T> {
    ts_unix_ms: u64,
    value: T,
}

impl<T> At<T> {
    fn new(ts_unix_ms: u64, value: T) -> Self {
        Self { ts_unix_ms, value }
    }

    fn message(&self, wrap: impl FnOnce(T) -> Msg) -> RunMessage
    where
        T: Clone,
    {
        RunMessage {
            ts_unix_ms: self.ts_unix_ms,
            msg: Some(wrap(self.value.clone())),
        }
    }
}

/// The folded state of a run. See the module docs.
#[derive(Clone, Debug, Default)]
pub struct StateDoc {
    /// The last record committed that this state includes. Following from
    /// here misses nothing and repeats nothing.
    pub cursor: u64,
    started: Option<At<RunStarted>>,
    gateways: Option<At<RunGateways>>,
    /// By name; services and frontends share the namespace on the wire, and
    /// are told apart by the `frontend` flag.
    services: BTreeMap<(bool, String), At<RunServiceState>>,
    infra: BTreeMap<i32, At<RunInfraState>>,
    databases: BTreeMap<String, At<RunDatabaseState>>,
    /// The ClickHouse databases, by name: apart from the Postgres ones, as
    /// one of each may share a name.
    clickhouse_databases: BTreeMap<String, At<RunDatabaseState>>,
    problems: BTreeMap<String, At<RunProblem>>,
    stats: Option<At<RunStats>>,
    /// The latest usage samples, oldest first, the last of which is `stats`.
    stats_history: VecDeque<RunStats>,
    stale: Option<At<RunStale>>,
    /// Requests in flight, by proxy id.
    requests: BTreeMap<u64, At<RunRequestStarted>>,
    /// The reload being applied, if one is.
    reload: Option<At<RunReload>>,
    /// What the app's policies made of the latest parse, as last reported.
    /// It outlives a run's start and exit: it is the parse's, not the run's.
    policy: Option<At<RunPolicyReport>>,
    /// The run's exit code, once it has ended.
    pub exit: Option<i32>,
}

/// Folds a database's update into what is known of the databases of its
/// kind. An update that leaves the database in the state it was in keeps the
/// time it entered it.
fn upsert_database(
    databases: &mut BTreeMap<String, At<RunDatabaseState>>,
    db: &RunDatabaseState,
    ts_unix_ms: u64,
) {
    let since_unix_ms = match databases.get(&db.name) {
        Some(known) if known.value.state == db.state => known.value.since_unix_ms,
        Some(_) => ts_unix_ms,
        None => since_or(db.since_unix_ms, ts_unix_ms),
    };
    let db = RunDatabaseState {
        since_unix_ms,
        ..db.clone()
    };
    databases.insert(db.name.clone(), At::new(ts_unix_ms, db));
}

impl StateDoc {
    /// Whether `msg` only refreshes figures the state already has — a resource
    /// sample, an infra resource's live counts — rather than reporting
    /// something that happened. Such a message is folded in and passed to
    /// whoever is watching, but is not worth a place in the history.
    pub fn is_refresh(&self, msg: &RunMessage) -> bool {
        match &msg.msg {
            Some(Msg::Stats(_)) | Some(Msg::Trace(_)) | Some(Msg::MigrateFailed(_)) => true,
            Some(Msg::InfraState(infra)) => self.infra.get(&infra.kind).is_some_and(|known| {
                known.value.state == infra.state
                    && (infra.endpoint.is_none() || infra.endpoint == known.value.endpoint)
            }),
            _ => false,
        }
    }

    /// Folds one message into the state.
    pub fn apply(&mut self, msg: &RunMessage) {
        let ts_unix_ms = msg.ts_unix_ms;
        match &msg.msg {
            Some(Msg::Started(started)) => {
                self.started = Some(At::new(ts_unix_ms, started.clone()));
                self.exit = None;
            }
            Some(Msg::Gateways(gateways)) => {
                self.gateways = Some(At::new(ts_unix_ms, gateways.clone()))
            }
            Some(Msg::ServiceState(update)) if update.removed => {
                self.services
                    .remove(&(update.frontend, update.name.clone()));
                // What was wrong with it is not wrong with the app any more;
                // what is wrong with a frontend or service of the same name
                // still is.
                let kind = match update.frontend {
                    true => RunResourceKind::Frontend,
                    false => RunResourceKind::Service,
                };
                self.problems.retain(|_, problem| {
                    let problem = &problem.value;
                    let its = problem.unit == update.name
                        && problem
                            .resource
                            .as_ref()
                            .is_none_or(|r| r.kind == kind as i32);
                    !its
                });
            }
            Some(Msg::DatabaseState(db)) if db.removed => {
                self.databases.remove(&db.name);
            }
            Some(Msg::ClickhouseDatabaseState(db)) if db.removed => {
                self.clickhouse_databases.remove(&db.name);
            }
            Some(Msg::ServiceState(update)) => {
                let key = (update.frontend, update.name.clone());
                let merged = match self.services.get(&key) {
                    Some(known) => merge_service(&known.value, update, ts_unix_ms),
                    None => RunServiceState {
                        since_unix_ms: since_or(update.since_unix_ms, ts_unix_ms),
                        starts: match update.starts {
                            0 => starting(update.state) as u32,
                            starts => starts,
                        },
                        ..update.clone()
                    },
                };
                self.services.insert(key, At::new(ts_unix_ms, merged));
            }
            Some(Msg::InfraState(update)) => {
                let merged = match self.infra.get(&update.kind) {
                    Some(known) => merge_infra(&known.value, update),
                    None => update.clone(),
                };
                self.infra.insert(update.kind, At::new(ts_unix_ms, merged));
            }
            Some(Msg::DatabaseState(db)) => upsert_database(&mut self.databases, db, ts_unix_ms),
            Some(Msg::ClickhouseDatabaseState(db)) => {
                upsert_database(&mut self.clickhouse_databases, db, ts_unix_ms)
            }
            Some(Msg::Stats(stats)) => {
                // A sample is taken when it is sent, unless it says otherwise.
                let mut stats = stats.clone();
                if stats.at_unix_ms == 0 {
                    stats.at_unix_ms = ts_unix_ms;
                }
                // Nothing is sampled while nothing runs, so the count alone
                // could keep samples from long before a gap.
                let since = stats.at_unix_ms.saturating_sub(STATS_HISTORY_MS);
                while self
                    .stats_history
                    .front()
                    .is_some_and(|s| s.at_unix_ms < since)
                    || self.stats_history.len() >= STATS_HISTORY
                {
                    self.stats_history.pop_front();
                }
                self.stats_history.push_back(stats.clone());
                self.stats = Some(At::new(ts_unix_ms, stats));
            }
            Some(Msg::Stale(stale)) => self.stale = Some(At::new(ts_unix_ms, stale.clone())),
            Some(Msg::RequestStarted(req)) => {
                self.requests
                    .insert(req.id, At::new(ts_unix_ms, req.clone()));
            }
            Some(Msg::RequestEnded(req)) => {
                self.requests.remove(&req.id);
            }
            Some(Msg::Reload(reload)) => {
                self.reload = (!reload.ended).then(|| At::new(ts_unix_ms, reload.clone()));
            }
            Some(Msg::Problem(problem)) => {
                self.problems
                    .insert(problem.id.clone(), At::new(ts_unix_ms, problem.clone()));
            }
            Some(Msg::ProblemResolved(resolved)) => {
                self.problems.remove(&resolved.id);
            }
            Some(Msg::Exit(exit)) => {
                self.exit = Some(exit.code);
                // Nothing of a run that has ended is in flight.
                self.requests.clear();
                self.reload = None;
            }
            Some(Msg::Log(_))
            | Some(Msg::Output(_))
            | Some(Msg::Diagnostic(_))
            | Some(Msg::Trace(_))
            | Some(Msg::MigrateFailed(_))
            | Some(Msg::Propagation(_))
            | None => {}
            Some(Msg::PolicyReport(report)) => {
                self.policy = Some(At::new(ts_unix_ms, report.clone()));
            }
        }
    }

    /// The messages that bring a client that has seen nothing to this state,
    /// in the order a run would have sent them: its identity, where to reach
    /// it, then what each unit is doing and what is wrong.
    ///
    /// A unit that is settled replays as one message and makes no noise in a
    /// feed; one that is on its way up replays as a start that is still going,
    /// which is what it is.
    pub fn replay(&self) -> Vec<RunMessage> {
        let mut out = Vec::new();
        out.extend(self.started.as_ref().map(|s| s.message(Msg::Started)));
        out.extend(self.gateways.as_ref().map(|g| g.message(Msg::Gateways)));
        out.extend(self.infra.values().map(|i| i.message(Msg::InfraState)));
        // In-flight requests before units: a start being held for a request
        // names it, and belongs under it.
        out.extend(
            self.requests
                .values()
                .map(|r| r.message(Msg::RequestStarted)),
        );
        out.extend(self.services.values().map(|s| s.message(Msg::ServiceState)));
        out.extend(
            self.databases
                .values()
                .map(|d| d.message(Msg::DatabaseState)),
        );
        out.extend(
            self.clickhouse_databases
                .values()
                .map(|d| d.message(Msg::ClickhouseDatabaseState)),
        );
        out.extend(self.problems.values().map(|p| p.message(Msg::Problem)));
        // Clean or not: a client learns from it how many policies there are,
        // and that they hold. A feed says nothing of a clean one.
        out.extend(self.policy.as_ref().map(|p| p.message(Msg::PolicyReport)));
        out.extend(self.reload.as_ref().map(|r| r.message(Msg::Reload)));
        out.extend(self.stale.as_ref().map(|s| s.message(Msg::Stale)));
        out.extend(self.stats.as_ref().map(|s| s.message(Msg::Stats)));
        out
    }

    /// Fills in the parts of a [`WorkspaceState`] that come from the run.
    pub fn fill(&self, state: &mut WorkspaceState) {
        state.cursor = self.cursor;
        state.started = self.started.as_ref().map(|s| s.value.clone());
        state.gateways = self.gateways.as_ref().map(|g| g.value.clone());
        state.services = self.services.values().map(|s| s.value.clone()).collect();
        state.infra = self.infra.values().map(|i| i.value.clone()).collect();
        state.databases = self.databases.values().map(|d| d.value.clone()).collect();
        state.clickhouse_databases = self
            .clickhouse_databases
            .values()
            .map(|d| d.value.clone())
            .collect();
        state.problems = self.problems.values().map(|p| p.value.clone()).collect();
        state.stats = self.stats.as_ref().map(|s| s.value.clone());
        state.stale = self.stale_services().to_vec();
        state.stale_reasons = self.stale_reasons().to_vec();
        state.requests = self.requests.values().map(|r| r.value.clone()).collect();
        state.policy_report = self.policy.as_ref().map(|p| p.value.clone());
    }

    /// What the app's policies made of the latest parse, as last reported:
    /// `None` before any report.
    pub fn policy_report(&self) -> Option<&RunPolicyReport> {
        self.policy.as_ref().map(|p| &p.value)
    }

    /// The usage samples of the last few minutes, oldest first.
    pub fn stats_history(&self) -> impl Iterator<Item = &RunStats> {
        self.stats_history.iter()
    }

    /// The running services on a build older than the source.
    pub fn stale_services(&self) -> &[String] {
        self.stale.as_ref().map_or(&[], |s| &s.value.services)
    }

    /// Why each stale service is.
    pub fn stale_reasons(&self) -> &[crate::daemon::pb::RunStaleReasons] {
        self.stale.as_ref().map_or(&[], |s| &s.value.reasons)
    }

    /// The problems that are open.
    pub fn problems(&self) -> impl Iterator<Item = &RunProblem> {
        self.problems.values().map(|p| &p.value)
    }

    /// Whether the run serves the app: it says so when it starts serving
    /// ([`RunStarted`]), which a workspace that is only open has not.
    pub fn serving(&self) -> bool {
        self.started.is_some()
    }

    /// Where the service proxy is reachable, once the run has said.
    pub fn proxy_url(&self) -> Option<&str> {
        self.started
            .as_ref()
            .map(|s| s.value.proxy_url.as_str())
            .filter(|url| !url.is_empty())
    }

    /// Where each gateway is reachable, and which is the default, once the
    /// app has been parsed.
    pub fn gateways(&self) -> Option<&RunGateways> {
        self.gateways.as_ref().map(|g| &g.value)
    }

    /// Whether any service or frontend is up or on its way.
    pub fn anything_running(&self) -> bool {
        self.services.values().any(|s| {
            !matches!(
                RunUnitState::try_from(s.value.state),
                Ok(RunUnitState::Inactive | RunUnitState::Failed | RunUnitState::Unspecified)
            )
        })
    }

    /// The requests in flight: taken by the service proxy or a gateway, or a
    /// message a subscription is being delivered, and not answered yet.
    pub fn requests_in_flight(&self) -> impl Iterator<Item = &RunRequestStarted> {
        self.requests.values().map(|request| &request.value)
    }

    /// The URL a browser reaches each of the app's frontends at, by name: a
    /// file-declared frontend's, and that of a service hosting one.
    pub fn frontend_urls(&self) -> std::collections::HashMap<String, String> {
        self.services
            .iter()
            .filter_map(|((_, name), state)| {
                let url = state.value.url.as_deref().filter(|url| !url.is_empty())?;
                Some((name.clone(), url.to_string()))
            })
            .collect()
    }

    /// Each of the app's frontends by name — a file-declared frontend, or a
    /// service hosting one — with its URL and its fallback URL, if it has
    /// one: its front's (workspace ADR 0008).
    pub fn frontend_fallbacks(
        &self,
    ) -> std::collections::HashMap<String, (String, Option<String>)> {
        self.services
            .iter()
            .filter_map(|((_, name), state)| {
                let url = state.value.url.as_deref().filter(|url| !url.is_empty())?;
                let fallback = state
                    .value
                    .fallback_url
                    .clone()
                    .filter(|url| !url.is_empty());
                Some((name.clone(), (url.to_string(), fallback)))
            })
            .collect()
    }

    /// The state of the service (not frontend) called `name`, if it is known.
    pub fn service(&self, name: &str) -> Option<&RunServiceState> {
        self.services
            .get(&(false, name.to_string()))
            .map(|s| &s.value)
    }
}

/// Whether a unit in `state` is on its way up.
fn starting(state: i32) -> bool {
    matches!(
        RunUnitState::try_from(state),
        Ok(RunUnitState::Building | RunUnitState::Starting)
    )
}

/// When a unit first seen entered its state: as the update says, when it is
/// a replay that knows, or else at the update.
fn since_or(supplied: u64, ts_unix_ms: u64) -> u64 {
    if supplied != 0 { supplied } else { ts_unix_ms }
}

/// An update laid over what was known: a field the update leaves out keeps its
/// value, so a bare transition never wipes what an earlier update reported.
fn merge_service(
    known: &RunServiceState,
    update: &RunServiceState,
    ts_unix_ms: u64,
) -> RunServiceState {
    RunServiceState {
        name: update.name.clone(),
        frontend: update.frontend,
        state: update.state,
        port: update.port.or(known.port),
        // Empty says there is none any more; absent is no news.
        url: match update.url.as_deref() {
            Some("") => None,
            Some(_) => update.url.clone(),
            None => known.url.clone(),
        },
        fallback_url: match update.fallback_url.as_deref() {
            Some("") => None,
            Some(_) => update.fallback_url.clone(),
            None => known.fallback_url.clone(),
        },
        reqs: update.reqs.or(known.reqs),
        errs: update.errs.or(known.errs),
        p95_ms: update.p95_ms.or(known.p95_ms),
        lang: if update.lang.is_empty() {
            known.lang.clone()
        } else {
            update.lang.clone()
        },
        // Why it started is news once: a later transition of the same start
        // does not repeat it, and a new start brings its own.
        cause: update.cause.clone().or_else(|| {
            matches!(
                RunUnitState::try_from(update.state),
                Ok(RunUnitState::Building | RunUnitState::Starting)
            )
            .then(|| known.cause.clone())
            .flatten()
        }),
        previous_build: update.previous_build,
        // How it is run is said when it is set up, and holds.
        command: if update.command.is_empty() {
            known.command.clone()
        } else {
            update.command.clone()
        },
        env: if update.env.is_empty() {
            known.env.clone()
        } else {
            update.env.clone()
        },
        // An update that leaves the unit in the state it was in keeps the
        // time it entered it.
        since_unix_ms: if update.state == known.state {
            known.since_unix_ms
        } else {
            ts_unix_ms
        },
        // A start is the unit setting out to come up, from down or beside
        // its running build: building and then starting is one.
        starts: match update.starts {
            0 => known.starts + (starting(update.state) && !starting(known.state)) as u32,
            starts => starts,
        },
        last_exit: update.last_exit.or(known.last_exit),
        removed: update.removed,
    }
}

fn merge_infra(known: &RunInfraState, update: &RunInfraState) -> RunInfraState {
    RunInfraState {
        kind: update.kind,
        state: update.state,
        endpoint: update.endpoint.clone().or_else(|| known.endpoint.clone()),
        summary: if update.summary.is_empty() {
            known.summary.clone()
        } else {
            update.summary.clone()
        },
        uri: update.uri.clone().or_else(|| known.uri.clone()),
        // No children is "no news", not "none".
        children: if update.children.is_empty() {
            known.children.clone()
        } else {
            update.children.clone()
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::pb::{self, RunInfraChild, RunInfraKind};

    fn at(ts_unix_ms: u64, msg: Msg) -> RunMessage {
        RunMessage {
            ts_unix_ms,
            msg: Some(msg),
        }
    }

    fn service(name: &str, state: RunUnitState) -> RunServiceState {
        RunServiceState {
            name: name.into(),
            state: state as i32,
            ..Default::default()
        }
    }

    fn folded(msgs: &[RunMessage]) -> StateDoc {
        let mut doc = StateDoc::default();
        for msg in msgs {
            doc.apply(msg);
        }
        doc
    }

    #[test]
    fn each_start_is_counted_and_the_last_exit_kept() {
        let exit = pb::RunUnitExit {
            code: Some(1),
            reason: pb::RunExitReason::Exited as i32,
            at_unix_ms: 3,
        };
        let doc = folded(&[
            at(
                1,
                Msg::ServiceState(service("orders", RunUnitState::Inactive)),
            ),
            // Building then starting is one start.
            at(
                2,
                Msg::ServiceState(service("orders", RunUnitState::Building)),
            ),
            at(
                3,
                Msg::ServiceState(service("orders", RunUnitState::Starting)),
            ),
            at(
                4,
                Msg::ServiceState(service("orders", RunUnitState::Active)),
            ),
            at(
                5,
                Msg::ServiceState(RunServiceState {
                    last_exit: Some(exit),
                    ..service("orders", RunUnitState::Failed)
                }),
            ),
            at(
                6,
                Msg::ServiceState(service("orders", RunUnitState::Starting)),
            ),
            at(
                7,
                Msg::ServiceState(service("orders", RunUnitState::Active)),
            ),
        ]);
        let orders = doc.service("orders").unwrap();
        assert_eq!(orders.starts, 2);
        assert_eq!(orders.last_exit, Some(exit));

        // A unit first seen on its way up has started once.
        let doc = folded(&[at(
            1,
            Msg::ServiceState(service("users", RunUnitState::Starting)),
        )]);
        assert_eq!(doc.service("users").unwrap().starts, 1);
    }

    #[test]
    fn the_latest_policy_report_is_kept_and_replayed() {
        let report = |n: usize| pb::RunPolicyReport {
            findings: (0..n)
                .map(|i| pb::RunPolicyFinding {
                    policy: format!("p{i}"),
                    blocking: true,
                    ..Default::default()
                })
                .collect(),
            policies: 2,
        };
        let mut doc = folded(&[
            at(1, Msg::PolicyReport(report(2))),
            at(2, Msg::Started(RunStarted::default())),
        ]);
        // A run starting is no new parse: the report stands.
        assert_eq!(doc.policy_report(), Some(&report(2)));
        let replayed: Vec<_> = doc
            .replay()
            .into_iter()
            .filter(|m| matches!(m.msg, Some(Msg::PolicyReport(_))))
            .collect();
        assert_eq!(replayed.len(), 1);
        let mut state = WorkspaceState::default();
        doc.fill(&mut state);
        assert_eq!(state.policy_report, Some(report(2)));
        assert!(!doc.is_refresh(&at(3, Msg::PolicyReport(report(0)))));

        // Once the findings go away, a client attaching is still told the
        // policies hold, and how many there are.
        doc.apply(&at(3, Msg::PolicyReport(report(0))));
        let replayed: Vec<_> = doc
            .replay()
            .into_iter()
            .filter_map(|m| match m.msg {
                Some(Msg::PolicyReport(r)) => Some(r),
                _ => None,
            })
            .collect();
        assert_eq!(replayed, [report(0)]);
        doc.fill(&mut state);
        assert_eq!(state.policy_report, Some(report(0)));
    }

    #[test]
    fn the_last_few_minutes_of_usage_are_kept() {
        let sample = |cpu_pct: f32| {
            Msg::Stats(RunStats {
                units: vec![pb::RunUnitStats {
                    name: "orders".into(),
                    cpu_pct,
                    ..Default::default()
                }],
                ..Default::default()
            })
        };
        let msgs: Vec<_> = (0..STATS_HISTORY as u64 + 10)
            .map(|i| at(i + 1, sample(i as f32)))
            .collect();
        let doc = folded(&msgs);
        let history: Vec<_> = doc.stats_history().collect();
        assert_eq!(history.len(), STATS_HISTORY);
        // Oldest first, and each stamped with when it was sent.
        assert_eq!(history[0].at_unix_ms, 11);
        assert_eq!(history[0].units[0].cpu_pct, 10.0);
        assert_eq!(
            history.last().unwrap().at_unix_ms,
            STATS_HISTORY as u64 + 10
        );
    }

    #[test]
    fn usage_from_before_the_last_few_minutes_is_dropped() {
        let sample = |at_unix_ms| {
            Msg::Stats(RunStats {
                at_unix_ms,
                ..Default::default()
            })
        };
        // Two samples, then nothing sampled for longer than is kept.
        let doc = folded(&[
            at(1, sample(1_000)),
            at(2, sample(3_000)),
            at(3, sample(3_000 + STATS_HISTORY_MS)),
        ]);
        let history: Vec<_> = doc.stats_history().map(|s| s.at_unix_ms).collect();
        assert_eq!(history, [3_000, 3_000 + STATS_HISTORY_MS]);
    }

    #[test]
    fn a_bare_transition_keeps_what_an_earlier_update_said() {
        let doc = folded(&[
            at(
                1,
                Msg::ServiceState(RunServiceState {
                    port: Some(4123),
                    lang: "go".into(),
                    ..service("orders", RunUnitState::Starting)
                }),
            ),
            at(
                2,
                Msg::ServiceState(service("orders", RunUnitState::Active)),
            ),
        ]);
        let orders = doc.service("orders").unwrap();
        assert_eq!(orders.state, RunUnitState::Active as i32);
        assert_eq!(orders.port, Some(4123));
        assert_eq!(orders.lang, "go");
    }

    #[test]
    fn a_unit_keeps_how_it_is_run_across_its_transitions() {
        let doc = folded(&[
            at(
                1,
                Msg::ServiceState(RunServiceState {
                    frontend: true,
                    command: "vite dev --port ${port}".into(),
                    env: [("PORT".to_string(), "5173".to_string())].into(),
                    ..service("web", RunUnitState::Starting)
                }),
            ),
            at(
                2,
                Msg::ServiceState(RunServiceState {
                    frontend: true,
                    ..service("web", RunUnitState::Active)
                }),
            ),
        ]);
        let mut state = WorkspaceState::default();
        doc.fill(&mut state);
        let web = &state.services[0];
        assert_eq!(web.command, "vite dev --port ${port}");
        assert_eq!(web.env["PORT"], "5173");
    }

    #[test]
    fn a_unit_says_since_when_it_is_in_its_state() {
        let doc = folded(&[
            at(
                1,
                Msg::ServiceState(service("orders", RunUnitState::Starting)),
            ),
            at(
                5,
                Msg::ServiceState(service("orders", RunUnitState::Active)),
            ),
            // A sample of its figures leaves it active, and since when.
            at(
                9,
                Msg::ServiceState(RunServiceState {
                    reqs: Some(3),
                    ..service("orders", RunUnitState::Active)
                }),
            ),
        ]);
        assert_eq!(doc.service("orders").unwrap().since_unix_ms, 5);
    }

    #[test]
    fn a_database_says_since_when_it_is_in_its_state() {
        let db = |state: RunUnitState, detail: &str| {
            Msg::DatabaseState(RunDatabaseState {
                name: "users".into(),
                state: state as i32,
                detail: detail.into(),
                ..Default::default()
            })
        };
        let mut doc = folded(&[
            at(1, db(RunUnitState::Starting, "")),
            at(4, db(RunUnitState::Active, "")),
            at(8, db(RunUnitState::Active, "migrated")),
        ]);
        let mut state = WorkspaceState::default();
        doc.fill(&mut state);
        assert_eq!(state.databases[0].since_unix_ms, 4);

        // Stopped and started again, it is up since the second start.
        doc.apply(&at(12, db(RunUnitState::Inactive, "")));
        doc.apply(&at(15, db(RunUnitState::Active, "")));
        doc.fill(&mut state);
        assert_eq!(state.databases[0].since_unix_ms, 15);
    }

    #[test]
    fn a_service_and_a_frontend_of_one_name_are_two_units() {
        let doc = folded(&[
            at(1, Msg::ServiceState(service("web", RunUnitState::Active))),
            at(
                2,
                Msg::ServiceState(RunServiceState {
                    frontend: true,
                    ..service("web", RunUnitState::Starting)
                }),
            ),
        ]);
        let mut state = WorkspaceState::default();
        doc.fill(&mut state);
        assert_eq!(state.services.len(), 2);
    }

    #[test]
    fn an_empty_url_says_a_unit_has_none_any_more() {
        let with_url = |url: Option<&str>| {
            Msg::ServiceState(RunServiceState {
                url: url.map(str::to_string),
                ..service("shop", RunUnitState::Active)
            })
        };
        let doc = folded(&[
            at(1, with_url(Some("http://localhost:5173"))),
            // No news keeps it.
            at(2, with_url(None)),
        ]);
        let mut state = WorkspaceState::default();
        doc.fill(&mut state);
        assert_eq!(
            state.services[0].url.as_deref(),
            Some("http://localhost:5173")
        );

        let doc = folded(&[
            at(1, with_url(Some("http://localhost:5173"))),
            at(2, with_url(Some(""))),
            at(3, with_url(None)),
        ]);
        let mut state = WorkspaceState::default();
        doc.fill(&mut state);
        assert_eq!(state.services[0].url, None);
    }

    #[test]
    fn a_unit_the_app_no_longer_has_is_forgotten_with_its_problems() {
        let problem = |id: &str, kind: RunResourceKind| {
            Msg::Problem(RunProblem {
                id: id.into(),
                unit: "web".into(),
                resource: Some(pb::RunResourceRef {
                    kind: kind as i32,
                    name: "web".into(),
                    ..Default::default()
                }),
                ..Default::default()
            })
        };
        let removed = |frontend| {
            Msg::ServiceState(RunServiceState {
                frontend,
                removed: true,
                ..service("web", RunUnitState::Inactive)
            })
        };
        let doc = folded(&[
            at(1, Msg::ServiceState(service("web", RunUnitState::Active))),
            at(2, Msg::ServiceState(service("users", RunUnitState::Active))),
            at(3, problem("crash/web", RunResourceKind::Service)),
            // The frontend of the same name is another unit, with problems of
            // its own.
            at(3, problem("startup/web", RunResourceKind::Frontend)),
            at(4, removed(false)),
            at(
                5,
                Msg::DatabaseState(pb::RunDatabaseState {
                    name: "orders".into(),
                    ..Default::default()
                }),
            ),
            at(
                6,
                Msg::DatabaseState(pb::RunDatabaseState {
                    name: "orders".into(),
                    removed: true,
                    ..Default::default()
                }),
            ),
        ]);
        let mut state = WorkspaceState::default();
        doc.fill(&mut state);
        let names: Vec<&str> = state.services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["users"]);
        let problems: Vec<&str> = state.problems.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(problems, ["startup/web"]);
        assert!(state.databases.is_empty());
    }

    #[test]
    fn requests_are_in_flight_until_they_end() {
        let start = |id| {
            Msg::RequestStarted(RunRequestStarted {
                id,
                ..Default::default()
            })
        };
        let end = |id| {
            Msg::RequestEnded(pb::RunRequestEnded {
                id,
                ..Default::default()
            })
        };
        let doc = folded(&[at(1, start(1)), at(2, start(2)), at(3, end(1))]);
        let mut state = WorkspaceState::default();
        doc.fill(&mut state);
        assert_eq!(state.requests.iter().map(|r| r.id).collect::<Vec<_>>(), [2]);
    }

    #[test]
    fn a_problem_is_open_until_it_is_resolved() {
        let problem = |id: &str| {
            Msg::Problem(RunProblem {
                id: id.into(),
                ..Default::default()
            })
        };
        let resolved = |id: &str| Msg::ProblemResolved(pb::RunProblemResolved { id: id.into() });
        let doc = folded(&[
            at(1, problem("build/orders")),
            at(2, problem("parse")),
            at(3, resolved("build/orders")),
        ]);
        let open: Vec<&str> = doc.problems().map(|p| p.id.as_str()).collect();
        assert_eq!(open, ["parse"]);
    }

    #[test]
    fn a_refresh_of_infra_figures_is_not_news() {
        let objects = |status: &str| {
            at(
                1,
                Msg::InfraState(RunInfraState {
                    kind: RunInfraKind::Objects as i32,
                    state: RunUnitState::Active as i32,
                    children: vec![RunInfraChild {
                        name: "receipts".into(),
                        status: status.into(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
            )
        };
        let mut doc = StateDoc::default();
        // The first report is the resource coming up…
        assert!(!doc.is_refresh(&objects("0 objs")));
        doc.apply(&objects("0 objs"));
        // …what follows only updates its counts, which the state still takes.
        assert!(doc.is_refresh(&objects("3 objs")));
        doc.apply(&objects("3 objs"));
        let mut state = WorkspaceState::default();
        doc.fill(&mut state);
        assert_eq!(state.infra[0].children[0].status, "3 objs");
        // A change of state is news again.
        let down = at(
            2,
            Msg::InfraState(RunInfraState {
                kind: RunInfraKind::Objects as i32,
                state: RunUnitState::Failed as i32,
                ..Default::default()
            }),
        );
        assert!(!doc.is_refresh(&down));
        // And it keeps the children it was last told of.
        doc.apply(&down);
        doc.fill(&mut state);
        assert_eq!(state.infra[0].children.len(), 1);
    }

    #[test]
    fn replaying_the_state_brings_a_fresh_client_to_it() {
        let doc = folded(&[
            at(
                1,
                Msg::Started(RunStarted {
                    app: "shop".into(),
                    ..Default::default()
                }),
            ),
            at(
                2,
                Msg::ServiceState(RunServiceState {
                    port: Some(4123),
                    ..service("orders", RunUnitState::Starting)
                }),
            ),
            at(
                3,
                Msg::ServiceState(service("orders", RunUnitState::Active)),
            ),
            at(
                4,
                Msg::ServiceState(service("users", RunUnitState::Inactive)),
            ),
            // Updates that leave a unit in its state: a replay stamps it with
            // the last, and must still say since when it is in it.
            at(
                4,
                Msg::DatabaseState(RunDatabaseState {
                    name: "orders".into(),
                    state: RunUnitState::Active as i32,
                    ..Default::default()
                }),
            ),
            at(
                5,
                Msg::ServiceState(RunServiceState {
                    reqs: Some(3),
                    ..service("orders", RunUnitState::Active)
                }),
            ),
            at(
                5,
                Msg::DatabaseState(RunDatabaseState {
                    name: "orders".into(),
                    state: RunUnitState::Active as i32,
                    detail: "migrated".into(),
                    ..Default::default()
                }),
            ),
            at(
                5,
                Msg::Problem(RunProblem {
                    id: "parse".into(),
                    ..Default::default()
                }),
            ),
            at(
                6,
                Msg::Stale(RunStale {
                    services: vec!["orders".into()],
                    ..Default::default()
                }),
            ),
        ]);
        let replayed = folded(&doc.replay());
        let (mut a, mut b) = (WorkspaceState::default(), WorkspaceState::default());
        doc.fill(&mut a);
        replayed.fill(&mut b);
        assert_eq!(a, b);
        assert!(a.started.is_some());
        assert_eq!(a.stale, ["orders"]);
        assert!(doc.anything_running());
        // Each piece keeps the time it was reported at.
        assert_eq!(doc.replay()[0].ts_unix_ms, 1);
    }
}
