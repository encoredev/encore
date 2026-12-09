//! Adapter between a run's messages (`RunMessage`) and the run event model
//! ([`encore_run_model`]), which is what every way of presenting a run consumes.
//!
//! The renderers are decoupled from the wire: they take [`Stamped`] events and
//! hand back [`Command`]s. Here each `RunMessage` becomes an event, and each
//! command becomes a `RunRequest` to send up the stream.

use encore_run_model::Stamped;
use encore_run_model::event as ev;
use encore_run_model::event::{Command, RunEvent};

use crate::daemon::pb::{
    RunCommand, RunMessage, RunRequest, RunResourceKind, run_command, run_message,
};

/// Translates one wire message into an event. Returns `None` for a message the
/// model has no use for.
pub fn to_event(msg: RunMessage) -> Option<Stamped> {
    let ts_ms = msg.ts_unix_ms;
    let event = match msg.msg? {
        run_message::Msg::Started(s) => RunEvent::Started(ev::RunInfo {
            app: s.app,
            namespace: s.namespace,
            watch: s.watch,
            proxy_url: s.proxy_url,
            dashboard_url: s.dashboard_url,
            external_databases: s
                .external_databases
                .into_iter()
                .map(|db| ev::ExternalDatabase {
                    name: db.name,
                    server: db.server,
                    by: db.by,
                })
                .collect(),
            external_topics: s
                .external_topics
                .into_iter()
                .map(|topic| ev::ExternalTopic {
                    name: topic.name,
                    broker: topic.broker,
                    by: topic.by,
                })
                .collect(),
        }),
        run_message::Msg::Gateways(g) => {
            // Sorted so the UI's ordering is stable across runs; the wire map
            // has no order of its own.
            let mut urls: Vec<(String, String)> = g.urls.into_iter().collect();
            urls.sort();
            RunEvent::Gateways(ev::Gateways {
                urls,
                default_gateway: g.default_gateway,
            })
        }
        run_message::Msg::ServiceState(s) => RunEvent::ServiceState(ev::ServiceState {
            kind: if s.frontend {
                ev::UnitKind::Frontend
            } else {
                ev::UnitKind::Service
            },
            state: unit_state(s.state),
            port: s.port.and_then(|p| u16::try_from(p).ok()),
            lang: s.lang,
            url: s.url,
            cause: s.cause.map(|c| ev::Cause {
                request_id: c.request_id,
                text: c.text,
            }),
            previous_build: s.previous_build,
            removed: s.removed,
            stopped: s.state == crate::daemon::pb::RunUnitState::Inactive as i32
                && s.last_exit
                    .as_ref()
                    .is_some_and(|e| e.reason == crate::daemon::pb::RunExitReason::Stopped as i32),
            name: s.name,
        }),
        run_message::Msg::InfraState(s) => RunEvent::InfraState(ev::InfraState {
            kind: infra_kind(s.kind),
            state: unit_state(s.state),
            endpoint: s.endpoint,
            // A bare lifecycle transition carries no children; that is "no
            // news", not "none".
            children: (!s.children.is_empty()).then(|| {
                s.children
                    .into_iter()
                    .map(|c| ev::InfraChild {
                        name: c.name,
                        status: c.status,
                    })
                    .collect()
            }),
        }),
        run_message::Msg::DatabaseState(d) => RunEvent::DatabaseState(database_state(d, false)),
        run_message::Msg::ClickhouseDatabaseState(d) => {
            RunEvent::DatabaseState(database_state(d, true))
        }
        run_message::Msg::Stats(s) => RunEvent::Stats(
            s.units
                .into_iter()
                .map(|u| ev::UnitStats {
                    name: u.name,
                    cpu_pct: u.cpu_pct,
                    mem_bytes: u.mem_bytes,
                })
                .collect(),
        ),
        run_message::Msg::RequestStarted(r) => RunEvent::RequestStarted(ev::RequestStart {
            id: r.id,
            source: req_source(r.source),
            method: r.method,
            path: r.path,
            service: r.service,
            trace_id: r.trace_id,
            span_id: r.span_id,
            parent_span_id: r.parent_span_id,
        }),
        run_message::Msg::RequestEnded(r) => RunEvent::RequestEnded(ev::RequestEnd {
            id: r.id,
            status: r.status,
            duration_ms: r.duration_ms,
            held_ms: r.held_ms,
            error: r.error,
        }),
        run_message::Msg::Log(l) => RunEvent::Log(ev::LogLine {
            service: l.service,
            level: log_level(l.level),
            message: l.message,
            fields: l.fields.into_iter().map(|f| (f.key, f.value)).collect(),
            trace_id: l.trace_id,
            span_id: l.span_id,
            logger: l.logger,
        }),
        run_message::Msg::Output(o) => {
            // The proto carries raw bytes (stdout xor stderr) tagged with the
            // unit. Decode lossily and hand on a trimmed line.
            let (bytes, is_stderr) = if o.stderr.is_empty() {
                (o.stdout, false)
            } else {
                (o.stderr, true)
            };
            let line = String::from_utf8_lossy(&bytes).trim_end().to_string();
            RunEvent::Output(ev::OutputChunk {
                unit: o.unit,
                line,
                is_stderr,
                build: o.build,
                notice: o.notice,
            })
        }
        run_message::Msg::Diagnostic(d) => RunEvent::Diagnostic(ev::Diagnostic {
            severity: if d.warning {
                ev::Severity::Warning
            } else {
                ev::Severity::Error
            },
            summary: d.summary,
            rendered: d.rendered,
            fatal: d.fatal,
        }),
        run_message::Msg::Reload(r) => RunEvent::Reload(ev::Reload {
            id: r.id,
            phase: if r.ended {
                ev::ReloadPhase::Ended {
                    affected: r.affected,
                    frontends: r.affected_frontends,
                    total: r.total,
                    errors: r.errors,
                    frontends_changed: r.frontends_changed,
                }
            } else {
                ev::ReloadPhase::Started { paths: r.paths }
            },
        }),
        run_message::Msg::Problem(p) => RunEvent::Problem(ev::Problem {
            kind: problem_kind(p.kind),
            resource: match p.unit.is_empty() {
                true => p.resource.as_ref().map(resource_label).unwrap_or_default(),
                false => String::new(),
            },
            unit_kind: match p.resource.as_ref().map(|r| r.kind()) {
                Some(RunResourceKind::Frontend) => ev::UnitKind::Frontend,
                _ => ev::UnitKind::Service,
            },
            id: p.id,
            unit: p.unit,
            summary: p.summary,
            detail: p.detail,
            command: p.command,
            exit_code: p.exit_code,
            attempts: p.attempts,
            previous_build: p.previous_build,
        }),
        run_message::Msg::ProblemResolved(p) => RunEvent::ProblemResolved(p.id),
        run_message::Msg::Trace(t) => RunEvent::Trace(ev::TraceView {
            trace_id: t.trace_id,
            error: t.error,
            complete: t.complete,
            spans: t
                .spans
                .into_iter()
                .map(|s| ev::SpanView {
                    kind: span_kind(s.kind),
                    depth: s.depth,
                    label: s.label,
                    start_ms: s.start_ms,
                    dur_ms: s.dur_ms,
                    error: s.error,
                    attrs: s.attrs.into_iter().map(|a| (a.key, a.value)).collect(),
                    orphan: s.orphan,
                    service: s.service,
                    span_kind: s.span_kind,
                    resource: s.resource.into_iter().map(|a| (a.key, a.value)).collect(),
                    scope: s.scope,
                    span_id: s.span_id,
                    events: (s.events.into_iter())
                        .map(|e| ev::SpanEvent {
                            offset_ms: e.offset_ms,
                            name: e.name,
                            attrs: e.attrs.into_iter().map(|a| (a.key, a.value)).collect(),
                        })
                        .collect(),
                    links: (s.links.into_iter())
                        .map(|l| ev::SpanLink {
                            trace_id: l.trace_id,
                            span_id: l.span_id,
                            attrs: l.attrs.into_iter().map(|a| (a.key, a.value)).collect(),
                        })
                        .collect(),
                })
                .collect(),
        }),
        run_message::Msg::MigrateFailed(f) => RunEvent::MigrateFailed {
            database: f.database,
            error: f.error,
            clickhouse: f.clickhouse,
        },
        run_message::Msg::Exit(e) => RunEvent::Exit(e.code),
        // Which services are stale is state, not something a feed shows; the
        // client acts on the reload that reported it (see `run_run`).
        run_message::Msg::Stale(_) => return None,
        // Its own event: policies never fail the run, so what they find is
        // no problem, and is shown, and written for agents, as itself.
        run_message::Msg::PolicyReport(report) => RunEvent::PolicyReport(policy_report(&report)),
        // The run warning about a service, as it warns of anything else of
        // its own: a line of narration on stderr, which every feed shows.
        run_message::Msg::Propagation(report) => RunEvent::Output(ev::OutputChunk {
            unit: String::new(),
            line: propagation_warning(&report),
            is_stderr: true,
            build: false,
            notice: false,
        }),
    };
    Some(Stamped { ts_ms, event })
}

/// A propagation report as the feed warns of it: the call, what it lost, how
/// many there were, and the fix in a few words. The MCP server's
/// `propagation` tool has the rest.
fn propagation_warning(report: &crate::daemon::pb::RunPropagation) -> String {
    use encore_telemetry::semconv::value::encore_propagation as verdict;
    let (lost, fix) = match report.verdict.as_str() {
        verdict::UNTRACED => (
            "carried no trace context",
            "instrument the service's HTTP client for tracing (otelhttp)",
        ),
        verdict::DETACHED => (
            "started a separate trace",
            "pass the incoming request context to the outgoing call",
        ),
        verdict::CONTEXT_DROPPED => (
            "carried no Request Context",
            "send it through services.Transport, or inject the fields with reqctx.Inject",
        ),
        _ => ("lost its request context", ""),
    };
    let from = match report.caller.as_str() {
        "" => String::new(),
        caller => format!(" from {caller}"),
    };
    let times = match report.count {
        0 | 1 => String::new(),
        n => format!(", {n} times"),
    };
    let fix = match fix {
        "" => String::new(),
        fix => format!(": {fix}"),
    };
    format!(
        "call to {} {} {}{from} {lost} ({}{times}){fix}",
        report.callee, report.method, report.path, report.verdict
    )
}

/// Wraps a command as the `RunRequest` that carries it up the stream.
pub fn to_request(command: Command) -> RunRequest {
    use crate::daemon::pb::{RunFetchTrace, RunMigrate, RunRetry, RunWarm};
    let cmd = match command {
        Command::Retry { unit } => run_command::Cmd::Retry(RunRetry { unit }),
        Command::Warm { service } => run_command::Cmd::Warm(RunWarm { service }),
        Command::FetchTrace { trace_id } => {
            run_command::Cmd::FetchTrace(RunFetchTrace { trace_id })
        }
        Command::Migrate {
            databases,
            clickhouse_databases,
        } => run_command::Cmd::Migrate(RunMigrate {
            databases,
            clickhouse_databases,
        }),
    };
    RunRequest {
        command: Some(RunCommand { cmd: Some(cmd) }),
        ..Default::default()
    }
}

/// Decides when a client that follows changes asks for a rebuild.
///
/// The daemon never rebuilds on its own: a change to the source marks the
/// running services it affects as stale and leaves them answering from the
/// build they have. A client that wants the app to keep up with the source —
/// `encore run`, unless told `--watch=false` — is what asks. This reads the
/// run's messages and says when to.
#[derive(Default)]
pub struct ChangeFollower {
    /// Whether this client follows changes, as the daemon resolved it from the
    /// `--watch` flag and the app's `run.watch` setting.
    watch: bool,
}

impl ChangeFollower {
    /// One that follows changes whatever the run says: the daemon's own,
    /// asking for a session that live-reloads.
    pub fn following() -> Self {
        Self { watch: true }
    }

    /// Takes a message from the run; returns the request to send up the
    /// stream if it calls for a rebuild.
    pub fn observe(&mut self, msg: &RunMessage) -> Option<RunRequest> {
        match msg.msg.as_ref()? {
            run_message::Msg::Started(started) => {
                self.watch = started.watch;
                None
            }
            // A change has been parsed and left something stale, or changed
            // the frontends. One that did not parse is not built: what is
            // running carries on as it was.
            run_message::Msg::Reload(reload)
                if self.watch
                    && reload.ended
                    && reload.errors == 0
                    && (!reload.affected.is_empty() || reload.frontends_changed) =>
            {
                Some(rebuild_request())
            }
            _ => None,
        }
    }
}

/// The request that asks the run to rebuild everything that is stale.
pub fn rebuild_request() -> RunRequest {
    RunRequest {
        command: Some(RunCommand {
            cmd: Some(run_command::Cmd::Rebuild(crate::daemon::pb::RunRebuild {
                services: Vec::new(),
            })),
        }),
        ..Default::default()
    }
}

/// Why a running service or frontend is stale, in words: "its source
/// changed; a secret it uses changed (ApiKey)", "its gateways changed".
pub(crate) fn stale_because(service: &crate::daemon::pb::RunStaleReasons) -> String {
    use crate::daemon::pb::RunStaleKind;
    let reasons: Vec<String> = service
        .reasons
        .iter()
        .flat_map(|reason| match RunStaleKind::try_from(reason.kind) {
            Ok(RunStaleKind::Source) => vec!["its source changed".to_string()],
            Ok(RunStaleKind::Config) if reason.changed.is_empty() => {
                vec!["its runtime configuration changed".to_string()]
            }
            Ok(RunStaleKind::Config) => reason
                .changed
                .iter()
                .map(|what| match what.as_str() {
                    "dev" => "its dev command or hooks changed".to_string(),
                    "root_dir" => "its root directory changed".to_string(),
                    "gateways" => "its gateways changed".to_string(),
                    "dotenv" => "the app's .env files changed".to_string(),
                    other => format!("its {other} changed"),
                })
                .collect(),
            Ok(RunStaleKind::Secrets) => vec![match reason.secrets.as_slice() {
                [one] => format!("a secret it uses changed ({one})"),
                many => format!("secrets it uses changed ({})", many.join(", ")),
            }],
            _ => vec!["something changed".to_string()],
        })
        .collect();
    reasons.join("; ")
}

/// An app's state as `encore status` prints it. `mcp_url` is where an agent
/// reaches the app as an MCP server, when the daemon serves one; `session` is
/// the id of the app's session, while it is open.
pub fn state_text(
    state: &crate::daemon::pb::WorkspaceState,
    mcp_url: Option<&str>,
    session: Option<&str>,
) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} · namespace {} · {}",
        state.app_id,
        state.namespace,
        match (state.open, session) {
            (true, Some(session)) => format!("session {session}"),
            (true, None) => "open".to_string(),
            (false, _) => "not open".to_string(),
        }
    );
    let jobs = |out: &mut String| {
        if !state.jobs.is_empty() {
            let _ = writeln!(out, "\n  jobs");
            for job in &state.jobs {
                let _ = writeln!(out, "    {}  {:<9} {}", job.id, job.state, job.title);
            }
        }
    };
    // Whether or not the app is open: an agent's tools open it.
    let agents = |out: &mut String| {
        if let Some(url) = mcp_url {
            let _ = writeln!(out, "\n  mcp  {url}");
        }
    };
    if !state.open {
        let _ = writeln!(
            out,
            "\nNothing is running. Run `encore run` to start the app."
        );
        jobs(&mut out);
        agents(&mut out);
        return out;
    }

    // Where to reach it: the session's app port, which every client reaches
    // it at, and each gateway by name on it.
    let _ = writeln!(out);
    if let Some(started) = &state.started {
        let _ = writeln!(out, "  app port  {}", started.proxy_url);
    }
    if let Some(gateways) = &state.gateways {
        let mut urls: Vec<_> = gateways.urls.iter().collect();
        urls.sort();
        for (name, url) in urls {
            let _ = writeln!(out, "  gateway {name:<6} {url}");
        }
    }

    let label = |v: i32| unit_state(v).label();
    let width = state
        .services
        .iter()
        .map(|s| s.name.len())
        .chain(state.databases.iter().map(|d| d.name.len()))
        .max()
        .unwrap_or(0);
    for (title, frontend) in [("services", false), ("frontends", true)] {
        let units: Vec<_> = state
            .services
            .iter()
            .filter(|s| s.frontend == frontend)
            .collect();
        if units.is_empty() {
            continue;
        }
        let _ = writeln!(out, "\n  {title}");
        for unit in units {
            let mut notes = Vec::new();
            if state.stale.contains(&unit.name) {
                notes.push(
                    match state.stale_reasons.iter().find(|r| r.service == unit.name) {
                        Some(why) => format!("stale: {}", stale_because(why)),
                        None => "stale: running a build older than the current source".to_string(),
                    },
                );
            }
            if unit.previous_build {
                notes.push("the new build failed".to_string());
            }
            if let Some(url) = &unit.url {
                notes.push(url.clone());
            }
            // Where `*.localhost` does not resolve.
            if let Some(url) = &unit.fallback_url {
                notes.push(format!("or {url}"));
            }
            let _ = writeln!(
                out,
                "    {:<width$}  {:<9} {}",
                unit.name,
                label(unit.state),
                notes.join(" · ")
            );
        }
    }
    if !state.databases.is_empty() {
        let _ = writeln!(out, "\n  databases");
        for db in &state.databases {
            let _ = writeln!(out, "    {:<width$}  {}", db.name, label(db.state));
        }
    }
    if !state.problems.is_empty() {
        let _ = writeln!(out, "\n  problems");
        for problem in &state.problems {
            let unit = match problem.unit.as_str() {
                "" => "app",
                unit => unit,
            };
            let _ = writeln!(out, "    {unit}: {}", problem.summary);
        }
    }
    if let Some(report) = state
        .policy_report
        .as_ref()
        .filter(|r| !r.findings.is_empty())
    {
        let report = policy_report(report);
        let _ = writeln!(
            out,
            "\n  policies  {}",
            encore_run_model::policy_summary(report.findings.len(), report.blocking() as u32)
                .trim_start_matches("▲ policies: ")
        );
        for f in &report.findings {
            let what = match (f.policy.as_str(), f.subject.as_str()) {
                ("", _) => "unreadable policy".to_string(),
                (policy, "") => policy.to_string(),
                (policy, subject) => format!("{policy} on {subject}"),
            };
            let blocking = if f.blocking { " (blocking)" } else { "" };
            let _ = writeln!(out, "    {what}: {}{blocking}", f.message);
        }
    }
    jobs(&mut out);
    if !state.clients.is_empty() {
        let _ = writeln!(out, "\n  attached");
        for client in &state.clients {
            let mut keeps = client.services.clone();
            if client.frontends {
                keeps.push("frontends".to_string());
            }
            let keeps = match keeps.is_empty() {
                true => String::new(),
                false => format!("  keeps running: {}", keeps.join(", ")),
            };
            let _ = writeln!(out, "    {}{keeps}", client.name);
        }
    }
    agents(&mut out);
    out
}

/// An app's state as JSON, for `encore status --json`.
pub fn state_json(
    state: &crate::daemon::pb::WorkspaceState,
    mcp_url: Option<&str>,
    session: Option<&str>,
) -> String {
    use serde_json::json;
    let label = |v: i32| unit_state(v).label();
    let value = json!({
        "app": state.app_id,
        "app_root": state.app_root,
        "namespace": state.namespace,
        "open": state.open,
        "session": session,
        "cursor": state.cursor,
        "app_port": state.started.as_ref().map(|s| s.proxy_url.clone()),
        "gateways": state.gateways.as_ref().map(|g| g
            .urls
            .iter()
            .map(|(name, url)| (name.clone(), url.clone()))
            .collect::<std::collections::BTreeMap<_, _>>()),
        "default_gateway": state.gateways.as_ref().map(|g| g.default_gateway.clone()),
        "services": state.services.iter().filter(|s| !s.frontend).map(|s| json!({
            "name": s.name,
            "state": label(s.state),
            "stale": state.stale.contains(&s.name),
            "stale_because": state
                .stale_reasons
                .iter()
                .find(|r| r.service == s.name)
                .map(stale_because),
            "previous_build": s.previous_build,
            "port": s.port,
            // A service hosting a frontend's.
            "url": s.url,
            "fallback_url": s.fallback_url,
        })).collect::<Vec<_>>(),
        "frontends": state.services.iter().filter(|s| s.frontend).map(|s| json!({
            "name": s.name,
            "state": label(s.state),
            "stale": state.stale.contains(&s.name),
            "stale_because": state
                .stale_reasons
                .iter()
                .find(|r| r.service == s.name)
                .map(stale_because),
            "url": s.url,
            "fallback_url": s.fallback_url,
        })).collect::<Vec<_>>(),
        "databases": state.databases.iter().map(|d| json!({
            "name": d.name,
            "state": label(d.state),
        })).collect::<Vec<_>>(),
        "problems": state.problems.iter().map(|p| json!({
            "id": p.id,
            "unit": p.unit,
            "summary": p.summary,
            "detail": p.detail,
            "previous_build": p.previous_build,
        })).collect::<Vec<_>>(),
        // What the app's policies make of it: null until the app is parsed.
        "policies": state.policy_report.as_ref().map(|r| {
            let report = policy_report(r);
            json!({
                "policies": report.policies,
                "blocking": report.blocking(),
                "findings": report.findings.iter().map(|f| json!({
                    "kind": f.kind,
                    "blocking": f.blocking,
                    "policy": f.policy,
                    "domain": f.domain,
                    "subject": f.subject,
                    "message": f.message,
                    "file": f.file,
                    "line": f.line,
                    // What `file`:`line` shows: the use or value that
                    // decided it.
                    "label": f.label,
                })).collect::<Vec<_>>(),
            })
        }),
        "clients": state.clients.iter().map(|c| json!({
            "id": c.id,
            "name": c.name,
            "services": c.services,
            "frontends": c.frontends,
            "environment": c.environment,
        })).collect::<Vec<_>>(),
        "mcp_url": mcp_url,
    });
    serde_json::to_string_pretty(&value).unwrap_or_default()
}

/// A policy report, as every presentation of a run reads it.
pub(crate) fn policy_report(report: &crate::daemon::pb::RunPolicyReport) -> ev::PolicyReport {
    use crate::daemon::pb::run_policy_finding::Kind;
    ev::PolicyReport {
        findings: report
            .findings
            .iter()
            .map(|f| ev::PolicyFinding {
                kind: match Kind::try_from(f.kind).unwrap_or(Kind::Violation) {
                    Kind::Invalid => ev::PolicyFindingKind::Invalid,
                    Kind::Violation | Kind::Unspecified => ev::PolicyFindingKind::Violation,
                },
                blocking: f.blocking,
                policy: f.policy.clone(),
                domain: f.domain.clone(),
                subject: f.subject.clone(),
                message: f.message.clone(),
                rendered: f.rendered.clone(),
                file: f.file.clone(),
                line: f.line,
                label: f.label.clone(),
                related: f
                    .related
                    .iter()
                    .map(|r| ev::PolicyRelated {
                        message: r.message.clone(),
                        file: r.file.clone(),
                        line: r.line,
                    })
                    .collect(),
            })
            .collect(),
        policies: report.policies,
    }
}

fn unit_state(v: i32) -> ev::UnitState {
    use crate::daemon::pb::RunUnitState as S;
    match S::try_from(v).unwrap_or(S::Unspecified) {
        S::Inactive | S::Unspecified => ev::UnitState::Inactive,
        S::Building => ev::UnitState::Building,
        S::Starting => ev::UnitState::Starting,
        S::Active => ev::UnitState::Active,
        S::Reloading => ev::UnitState::Reloading,
        S::Stopping => ev::UnitState::Stopping,
        S::Failed => ev::UnitState::Failed,
    }
}

/// A database's state, a ClickHouse one's if `clickhouse`.
fn database_state(d: crate::daemon::pb::RunDatabaseState, clickhouse: bool) -> ev::DatabaseState {
    ev::DatabaseState {
        state: unit_state(d.state),
        removed: d.removed,
        name: d.name,
        services: d.services,
        detail: d.detail,
        duration_ms: d.duration_ms,
        pending_migrations: d
            .pending_migrations
            .into_iter()
            .map(|m| ev::Migration {
                number: m.number,
                filename: m.filename,
                description: m.description,
            })
            .collect(),
        clickhouse,
    }
}

fn infra_kind(v: i32) -> ev::InfraKind {
    use crate::daemon::pb::RunInfraKind as K;
    match K::try_from(v).unwrap_or(K::Unspecified) {
        K::Sql | K::Unspecified => ev::InfraKind::Sql,
        K::Objects => ev::InfraKind::Objects,
        K::Pubsub => ev::InfraKind::PubSub,
        K::Cache => ev::InfraKind::Cache,
        K::Traces => ev::InfraKind::Traces,
        K::Clickhouse => ev::InfraKind::ClickHouse,
    }
}

fn req_source(v: i32) -> ev::ReqSource {
    use crate::daemon::pb::RunRequestSource as R;
    match R::try_from(v).unwrap_or(R::Unspecified) {
        R::Http | R::Unspecified => ev::ReqSource::Http,
        R::Pubsub => ev::ReqSource::PubSub,
        R::Cron => ev::ReqSource::Cron,
    }
}

fn log_level(v: i32) -> ev::LogLevel {
    use crate::daemon::pb::RunLogLevel as L;
    match L::try_from(v).unwrap_or(L::Unspecified) {
        L::Trace => ev::LogLevel::Trace,
        L::Debug => ev::LogLevel::Debug,
        L::Info | L::Unspecified => ev::LogLevel::Info,
        L::Warn => ev::LogLevel::Warn,
        L::Error => ev::LogLevel::Error,
    }
}

fn problem_kind(v: i32) -> ev::ProblemKind {
    use crate::daemon::pb::RunProblemKind as K;
    match K::try_from(v).unwrap_or(K::Unspecified) {
        K::Parse => ev::ProblemKind::Parse,
        K::Build => ev::ProblemKind::Build,
        K::Startup | K::Unspecified => ev::ProblemKind::Startup,
        K::Crash => ev::ProblemKind::Crash,
        K::PostgresMigration | K::ClickhouseMigration => ev::ProblemKind::Migration,
        K::Config => ev::ProblemKind::Config,
    }
}

/// A resource as people name it: "postgres database orders".
pub(crate) fn resource_label(resource: &crate::daemon::pb::RunResourceRef) -> String {
    use crate::daemon::pb::RunResourceKind as K;
    let kind = match K::try_from(resource.kind).unwrap_or(K::Unspecified) {
        K::Service => "service",
        K::Frontend => "frontend",
        K::PostgresDatabase => "postgres database",
        K::Topic => "topic",
        K::Subscription => "subscription",
        K::Bucket => "bucket",
        K::RedisDatabase => "redis database",
        K::CronJob => "cron job",
        K::Secret => "secret",
        K::Gateway => "gateway",
        K::ClickhouseDatabase => "clickhouse database",
        K::Unspecified => return resource.name.clone(),
    };
    match resource.parent.as_str() {
        "" => format!("{kind} {}", resource.name),
        parent => format!("{kind} {parent}/{}", resource.name),
    }
}

fn span_kind(v: i32) -> ev::SpanKind {
    use crate::daemon::pb::RunSpanKind as K;
    match K::try_from(v).unwrap_or(K::Unspecified) {
        K::Request => ev::SpanKind::Request,
        K::Db => ev::SpanKind::Db,
        K::Rpc => ev::SpanKind::Rpc,
        K::Http => ev::SpanKind::Http,
        K::Pubsub => ev::SpanKind::PubSub,
        K::Log => ev::SpanKind::Log,
        K::Other | K::Unspecified => ev::SpanKind::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::pb;

    fn policy_report() -> pb::RunPolicyReport {
        pb::RunPolicyReport {
            findings: vec![pb::RunPolicyFinding {
                related: Vec::new(),
                kind: pb::run_policy_finding::Kind::Violation as i32,
                blocking: true,
                policy: "pci-writes".into(),
                domain: String::new(),
                subject: "resource_link:reports->postgres_database:ledger".into(),
                message: "reports writes PCI data".into(),
                rendered: "error[ENC0061]: reports writes PCI data".into(),
                file: "reports/api.ts".into(),
                line: 6,
                label: "reports writes ledger here".into(),
            }],
            policies: 2,
        }
    }

    #[test]
    fn a_policy_report_is_an_event_of_its_own() {
        let msg = RunMessage {
            ts_unix_ms: 1,
            msg: Some(run_message::Msg::PolicyReport(policy_report())),
        };
        let RunEvent::PolicyReport(report) = to_event(msg).unwrap().event else {
            panic!("expected a policy report");
        };
        assert_eq!(report.policies, 2);
        assert_eq!(report.blocking(), 1);
        let f = &report.findings[0];
        assert_eq!(f.kind, ev::PolicyFindingKind::Violation);
        assert_eq!(f.subject, "resource_link:reports->postgres_database:ledger");
        assert_eq!((f.file.as_str(), f.line), ("reports/api.ts", 6));
        assert_eq!(f.label, "reports writes ledger here");
    }

    #[test]
    fn status_shows_the_sessions_own_urls() {
        let state = pb::WorkspaceState {
            app_id: "shop".into(),
            namespace: "default".into(),
            open: true,
            started: Some(pb::RunStarted {
                proxy_url: "http://127.0.0.1:4000".into(),
                ..Default::default()
            }),
            gateways: Some(pb::RunGateways {
                urls: [("api".to_string(), "http://api.localhost:4000".to_string())].into(),
                default_gateway: "api".into(),
            }),
            services: vec![pb::RunServiceState {
                name: "web".into(),
                frontend: true,
                url: Some("http://web.localhost:4000".into()),
                fallback_url: Some("http://localhost:4001".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        let text = state_text(&state, None, None);
        assert!(
            text.contains("  app port  http://127.0.0.1:4000\n"),
            "{text}"
        );
        assert!(
            text.contains("  gateway api    http://api.localhost:4000\n"),
            "{text}"
        );
        assert!(
            text.contains("http://web.localhost:4000 · or http://localhost:4001"),
            "{text}"
        );
        let json: serde_json::Value =
            serde_json::from_str(&state_json(&state, None, None)).unwrap();
        assert_eq!(json["app_port"], "http://127.0.0.1:4000");
        assert_eq!(json["gateways"]["api"], "http://api.localhost:4000");
        assert_eq!(json["frontends"][0]["url"], "http://web.localhost:4000");
        assert_eq!(
            json["frontends"][0]["fallback_url"],
            "http://localhost:4001"
        );
        assert!(json.get("mappings").is_none());
    }

    /// A frontend launched otherwise than the source declares it now is
    /// stale, saying how, in the text and the JSON alike.
    #[test]
    fn status_says_why_a_frontend_is_stale() {
        let state = pb::WorkspaceState {
            app_id: "shop".into(),
            namespace: "default".into(),
            open: true,
            services: vec![pb::RunServiceState {
                name: "web".into(),
                frontend: true,
                state: pb::RunUnitState::Active as i32,
                ..Default::default()
            }],
            stale: vec!["web".into()],
            stale_reasons: vec![pb::RunStaleReasons {
                service: "web".into(),
                reasons: vec![pb::RunStaleReason {
                    kind: pb::RunStaleKind::Config as i32,
                    secrets: vec![],
                    changed: vec!["dev".into(), "gateways".into(), "dotenv".into()],
                }],
            }],
            ..Default::default()
        };
        let why =
            "its dev command or hooks changed; its gateways changed; the app's .env files changed";
        let text = state_text(&state, None, None);
        assert!(text.contains(&format!("stale: {why}")), "{text}");
        let json: serde_json::Value =
            serde_json::from_str(&state_json(&state, None, None)).unwrap();
        assert_eq!(json["frontends"][0]["stale"], true);
        assert_eq!(json["frontends"][0]["stale_because"], why);

        // A service's config, which says nothing more, as before.
        let service = pb::RunStaleReasons {
            service: "orders".into(),
            reasons: vec![pb::RunStaleReason {
                kind: pb::RunStaleKind::Config as i32,
                ..Default::default()
            }],
        };
        assert_eq!(stale_because(&service), "its runtime configuration changed");
    }

    #[test]
    fn status_says_what_the_policies_found() {
        let state = pb::WorkspaceState {
            app_id: "shop".into(),
            namespace: "default".into(),
            open: true,
            policy_report: Some(policy_report()),
            ..Default::default()
        };
        let text = state_text(&state, None, None);
        assert!(
            text.contains(
                "\n  policies  1 finding, 1 blocking\n    pci-writes on resource_link:reports->postgres_database:ledger: reports writes PCI data (blocking)\n"
            ),
            "{text}"
        );
        let json: serde_json::Value =
            serde_json::from_str(&state_json(&state, None, None)).unwrap();
        assert_eq!(json["policies"]["blocking"], 1);
        assert_eq!(json["policies"]["findings"][0]["kind"], "violation");
        assert_eq!(json["policies"]["findings"][0]["policy"], "pci-writes");
        assert_eq!(
            json["policies"]["findings"][0]["label"],
            "reports writes ledger here"
        );

        // Before the app is parsed there is no report; with nothing found,
        // the text says nothing of policies.
        let none = pb::WorkspaceState {
            policy_report: None,
            ..state.clone()
        };
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&state_json(&none, None, None)).unwrap()["policies"],
            serde_json::Value::Null
        );
        let held = pb::WorkspaceState {
            policy_report: Some(pb::RunPolicyReport {
                findings: vec![],
                policies: 2,
            }),
            ..state
        };
        assert!(!state_text(&held, None, None).contains("policies"));
    }

    #[test]
    fn every_event_carries_the_daemons_timestamp() {
        let msg = RunMessage {
            ts_unix_ms: 1_790_769_871_204,
            msg: Some(run_message::Msg::Exit(pb::RunExit { code: 3 })),
        };
        let stamped = to_event(msg).unwrap();
        assert_eq!(stamped.ts_ms, 1_790_769_871_204);
        assert!(matches!(stamped.event, RunEvent::Exit(3)));
    }

    #[test]
    fn an_infra_transition_without_children_leaves_them_alone() {
        let state = |children: Vec<pb::RunInfraChild>| {
            let msg = RunMessage {
                ts_unix_ms: 1,
                msg: Some(run_message::Msg::InfraState(pb::RunInfraState {
                    kind: pb::RunInfraKind::Objects as i32,
                    state: pb::RunUnitState::Active as i32,
                    children,
                    ..Default::default()
                })),
            };
            match to_event(msg).unwrap().event {
                RunEvent::InfraState(s) => s.children,
                other => panic!("expected an infra state, got {other:?}"),
            }
        };
        assert_eq!(state(Vec::new()), None);
        let reported = state(vec![pb::RunInfraChild {
            name: "receipts".into(),
            status: "128 objs".into(),
            ..Default::default()
        }]);
        assert_eq!(reported.map(|c| c.len()), Some(1));
    }

    #[test]
    fn a_client_that_follows_changes_asks_for_a_rebuild_when_one_leaves_something_stale() {
        let started = |watch| RunMessage {
            ts_unix_ms: 1,
            msg: Some(run_message::Msg::Started(pb::RunStarted {
                watch,
                ..Default::default()
            })),
        };
        let reloaded = |affected: &[&str], errors| RunMessage {
            ts_unix_ms: 2,
            msg: Some(run_message::Msg::Reload(pb::RunReload {
                id: 1,
                ended: true,
                affected: affected.iter().map(|s| s.to_string()).collect(),
                errors,
                ..Default::default()
            })),
        };
        let mut follower = ChangeFollower::default();
        // Not until the run has said this client follows changes.
        assert!(follower.observe(&reloaded(&["orders"], 0)).is_none());
        assert!(follower.observe(&started(true)).is_none());

        let request = follower
            .observe(&reloaded(&["orders"], 0))
            .expect("a rebuild");
        assert!(matches!(
            request.command.and_then(|c| c.cmd),
            Some(run_command::Cmd::Rebuild(r)) if r.services.is_empty()
        ));
        // A change that touched nothing running, or did not parse, asks for
        // nothing.
        assert!(follower.observe(&reloaded(&[], 0)).is_none());
        assert!(follower.observe(&reloaded(&["orders"], 2)).is_none());
        // One that changed the frontends asks for the rebuild that applies it.
        let frontends_changed = RunMessage {
            ts_unix_ms: 2,
            msg: Some(run_message::Msg::Reload(pb::RunReload {
                id: 1,
                ended: true,
                frontends_changed: true,
                ..Default::default()
            })),
        };
        assert!(follower.observe(&frontends_changed).is_some());
        // Nor does the start of a reload.
        let began = RunMessage {
            ts_unix_ms: 3,
            msg: Some(run_message::Msg::Reload(pb::RunReload {
                id: 2,
                paths: vec!["orders/api.go".into()],
                ..Default::default()
            })),
        };
        assert!(follower.observe(&began).is_none());

        // A client told not to watch never asks.
        let mut follower = ChangeFollower::default();
        follower.observe(&started(false));
        assert!(follower.observe(&reloaded(&["orders"], 0)).is_none());
    }

    /// A propagation report is the run warning of the call that lost its
    /// context, which every feed shows, with what to do about it.
    #[test]
    fn a_propagation_report_is_a_warning_in_the_feed() {
        let report = |verdict: &str, caller: &str, count| RunMessage {
            ts_unix_ms: 5,
            msg: Some(run_message::Msg::Propagation(pb::RunPropagation {
                verdict: verdict.into(),
                callee: "billing".into(),
                caller: caller.into(),
                method: "POST".into(),
                path: "/charge".into(),
                trace_id: String::new(),
                count,
            })),
        };
        let line = |msg| match to_event(msg).unwrap().event {
            RunEvent::Output(out) => {
                // The run's own, on stderr: a warning, not a service's line.
                assert!(out.unit.is_empty() && out.is_stderr && !out.notice);
                out.line
            }
            other => panic!("expected output, got {other:?}"),
        };
        assert_eq!(
            line(report("context_dropped", "api:orders.Pay", 3)),
            "call to billing POST /charge from api:orders.Pay carried no Request Context \
             (context_dropped, 3 times): send it through services.Transport, or inject the \
             fields with reqctx.Inject"
        );
        assert_eq!(
            line(report("untraced", "", 1)),
            "call to billing POST /charge carried no trace context (untraced): instrument the \
             service's HTTP client for tracing (otelhttp)"
        );
        assert_eq!(
            line(report("detached", "", 0)),
            "call to billing POST /charge started a separate trace (detached): pass the incoming \
             request context to the outgoing call"
        );
        // A verdict from a newer daemon still warns, without a fix.
        assert_eq!(
            line(report("sideways", "", 2)),
            "call to billing POST /charge lost its request context (sideways, 2 times)"
        );

        // As `encore logs` and the `logs` tool print it: a warning of the
        // run's.
        let events = vec![to_event(report("untraced", "", 1)).unwrap()];
        let mut out = Vec::new();
        crate::run_log::print(&events, &crate::run_log::Query::default(), &mut out, false).unwrap();
        let printed = String::from_utf8(out).unwrap();
        assert!(
            printed.contains("call to billing POST /charge carried no trace context"),
            "{printed}"
        );
    }

    #[test]
    fn a_command_goes_up_the_stream_on_its_own() {
        let req = to_request(Command::Warm {
            service: "billing".into(),
        });
        // Nothing of the initial request rides along.
        assert_eq!(req.app_root, "");
        let Some(RunCommand {
            cmd: Some(run_command::Cmd::Warm(warm)),
        }) = req.command
        else {
            panic!("expected a warm command");
        };
        assert_eq!(warm.service, "billing");
    }
}
