//! How a [`RunMessage`] is kept in the telemetry store: as an OTLP
//! `LogRecord`, and back.
//!
//! A line a service logged is a log record in the ordinary sense — its message
//! is the body, its level the severity, its fields the attributes. Everything
//! else the run reports is an *event*: a log record with an event name
//! (`encore.unit.state`), whose body is the message itself, encoded. That keeps
//! every event exactly as it was reported, so what a client reads back is what
//! a client attached at the time was sent.
//!
//! Two kinds of message are never stored: a resource sample ([`RunStats`]) and
//! a trace fetched on request. Neither is something that happened.
//!
//! [`RunStats`]: crate::daemon::pb::RunStats

use encore_telemetry::otlp::common::v1::{AnyValue, KeyValue, any_value::Value};
use encore_telemetry::otlp::logs::v1::LogRecord;
use encore_telemetry::semconv::{self, attr as semattr};
use prost::Message as _;

use crate::daemon::pb::{
    RunLog, RunLogField, RunLogLevel, RunMessage, RunOutput, RunProblemKind, RunPropagation,
    RunStale, RunStaleKind, RunUnitState, run_message::Msg,
};
use crate::daemon::trace::{LogRow, NewLog};

/// The event name of raw output: a line a unit wrote that isn't a structured
/// log, or the run's own narration.
pub const OUTPUT: &str = crate::daemon::trace::OUTPUT_EVENT;
pub const RUN_START: &str = semconv::event::ENCORE_RUN_START;
pub const RUN_EXIT: &str = semconv::event::ENCORE_RUN_EXIT;
pub const REQUEST_START: &str = semconv::event::ENCORE_REQUEST_START;
pub const REQUEST_END: &str = semconv::event::ENCORE_REQUEST_END;
/// Calls a service made that lost their request's context, as the run
/// proxy's propagation check reports them (`encore_gateway` ADR 0003). Its
/// record has, besides the message, the report's fields as attributes under
/// their semantic convention names, and the call's trace id, to be queried
/// by.
pub const PROPAGATION_BROKEN: &str = semconv::event::ENCORE_PROPAGATION_BROKEN;
/// A policy report: what the app's policies make of it, as the latest parse
/// found (see [`Msg::PolicyReport`]).
pub const POLICY_REPORT: &str = semconv::event::ENCORE_POLICY;

// OTLP severity numbers.
const SEV_TRACE: i32 = 1;
const SEV_DEBUG: i32 = 5;
const SEV_INFO: i32 = 9;
const SEV_WARN: i32 = 13;
const SEV_ERROR: i32 = 17;

// Attributes of an output record.
const ATTR_STREAM: &str = semattr::ENCORE_STREAM;
const ATTR_BUILD: &str = semattr::ENCORE_BUILD;
const ATTR_NOTICE: &str = semattr::ENCORE_NOTICE;

/// The event name `msg` is stored under: empty for a log line, `None` for a
/// message that is not stored at all.
pub fn event_name(msg: &Msg) -> Option<&'static str> {
    Some(match msg {
        Msg::Log(_) => "",
        Msg::Output(_) => OUTPUT,
        Msg::Started(_) => RUN_START,
        Msg::Exit(_) => RUN_EXIT,
        Msg::Gateways(_) => semconv::event::ENCORE_GATEWAYS,
        Msg::ServiceState(_) => semconv::event::ENCORE_UNIT_STATE,
        Msg::InfraState(_) => semconv::event::ENCORE_INFRA_STATE,
        Msg::DatabaseState(_) => semconv::event::ENCORE_DATABASE_STATE,
        Msg::ClickhouseDatabaseState(_) => semconv::event::ENCORE_CLICKHOUSE_STATE,
        Msg::RequestStarted(_) => REQUEST_START,
        Msg::RequestEnded(_) => REQUEST_END,
        Msg::Diagnostic(_) => semconv::event::ENCORE_DIAGNOSTIC,
        Msg::Reload(_) => semconv::event::ENCORE_RELOAD,
        Msg::Problem(_) => semconv::event::ENCORE_PROBLEM,
        Msg::ProblemResolved(_) => semconv::event::ENCORE_PROBLEM_RESOLVED,
        Msg::Stale(_) => semconv::event::ENCORE_STALE,
        Msg::Propagation(_) => PROPAGATION_BROKEN,
        Msg::PolicyReport(_) => POLICY_REPORT,
        Msg::Stats(_) | Msg::Trace(_) | Msg::MigrateFailed(_) => return None,
    })
}

/// The severity number of a log level.
pub fn severity(level: RunLogLevel) -> i32 {
    match level {
        RunLogLevel::Trace => SEV_TRACE,
        RunLogLevel::Debug => SEV_DEBUG,
        RunLogLevel::Info | RunLogLevel::Unspecified => SEV_INFO,
        RunLogLevel::Warn => SEV_WARN,
        RunLogLevel::Error => SEV_ERROR,
    }
}

fn level(severity: i32) -> RunLogLevel {
    match severity {
        s if s >= SEV_ERROR => RunLogLevel::Error,
        s if s >= SEV_WARN => RunLogLevel::Warn,
        s if s >= SEV_INFO => RunLogLevel::Info,
        s if s >= SEV_DEBUG => RunLogLevel::Debug,
        s if s >= SEV_TRACE => RunLogLevel::Trace,
        _ => RunLogLevel::Info,
    }
}

fn string(value: impl Into<String>) -> Option<AnyValue> {
    Some(AnyValue {
        value: Some(Value::StringValue(value.into())),
    })
}

/// The attribute `key`, valued `value`.
pub(super) fn attr(key: &str, value: Value) -> KeyValue {
    KeyValue {
        key: key.to_string(),
        value: Some(AnyValue { value: Some(value) }),
    }
}

/// Decodes a hex id of exactly `len` bytes; `None` for anything else, an
/// all-zero id included (OTLP's "no id").
fn id_bytes(hex: &str, len: usize) -> Option<Vec<u8>> {
    if hex.len() != len * 2 {
        return None;
    }
    let bytes: Vec<u8> = (0..len)
        .map(|i| u8::from_str_radix(hex.get(i * 2..i * 2 + 2)?, 16).ok())
        .collect::<Option<_>>()?;
    bytes.iter().any(|b| *b != 0).then_some(bytes)
}

/// `bytes` as lowercase hex.
pub(super) fn id_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Turns `msg` into the record to store, attributed to `entry` (which may be
/// empty) in the checkout `workspace`. `None` for a message that is not kept.
pub fn encode(msg: &RunMessage, workspace: &str, entry: &str) -> Option<NewLog> {
    let kind = msg.msg.as_ref()?;
    let event = event_name(kind)?;
    let time = msg.ts_unix_ms.saturating_mul(1_000_000);
    let mut record = LogRecord {
        time_unix_nano: time,
        observed_time_unix_nano: time,
        event_name: event.to_string(),
        ..Default::default()
    };
    let mut row = NewLog {
        workspace: workspace.to_string(),
        time_unix_nanos: time,
        event_name: event.to_string(),
        entry: entry.to_string(),
        ..Default::default()
    };

    match kind {
        Msg::Log(log) => {
            let level = RunLogLevel::try_from(log.level).unwrap_or(RunLogLevel::Info);
            record.severity_number = severity(level);
            record.severity_text = level_text(level).to_string();
            record.body = string(log.message.clone());
            record.attributes = log
                .fields
                .iter()
                .map(|f| attr(&f.key, Value::StringValue(f.value.clone())))
                .collect();
            record.trace_id = id_bytes(&log.trace_id, 16).unwrap_or_default();
            record.span_id = id_bytes(&log.span_id, 8).unwrap_or_default();
            row.service.clone_from(&log.service);
            row.body.clone_from(&log.message);
            row.scope.clone_from(&log.logger);
        }
        Msg::Output(out) => {
            let (bytes, stream) = if out.stderr.is_empty() {
                (&out.stdout, "stdout")
            } else {
                (&out.stderr, "stderr")
            };
            let text = String::from_utf8_lossy(bytes);
            let text = text.strip_suffix('\n').unwrap_or(&text).to_string();
            record.body = string(text.clone());
            record
                .attributes
                .push(attr(ATTR_STREAM, Value::StringValue(stream.to_string())));
            if out.build {
                record
                    .attributes
                    .push(attr(ATTR_BUILD, Value::BoolValue(true)));
            }
            if out.notice {
                record
                    .attributes
                    .push(attr(ATTR_NOTICE, Value::BoolValue(true)));
            }
            row.service.clone_from(&out.unit);
            row.body = text;
        }
        other => {
            let (severity, service, body) = describe(other);
            record.severity_number = severity;
            record.body = Some(AnyValue {
                value: Some(Value::BytesValue(msg.encode_to_vec())),
            });
            if let Msg::RequestStarted(req) = other {
                record.trace_id = id_bytes(&req.trace_id, 16).unwrap_or_default();
                record.span_id = id_bytes(&req.span_id, 8).unwrap_or_default();
            }
            if let Msg::Propagation(report) = other {
                record.trace_id = id_bytes(&report.trace_id, 16).unwrap_or_default();
                record.attributes = propagation_attrs(report);
            }
            row.service = service;
            row.body = body;
        }
    }

    row.severity = record.severity_number;
    row.trace_id = (!record.trace_id.is_empty()).then(|| record.trace_id.clone());
    row.span_id = (!record.span_id.is_empty()).then(|| record.span_id.clone());
    row.record = record.encode_to_vec();
    Some(row)
}

/// A propagation report's fields, as its record's attributes.
fn propagation_attrs(report: &RunPropagation) -> Vec<KeyValue> {
    let text = |key: &str, value: &str| attr(key, Value::StringValue(value.to_string()));
    let mut attrs = vec![
        text(semattr::ENCORE_PROPAGATION, &report.verdict),
        text(semattr::ENCORE_CALLEE, &report.callee),
        text(semattr::HTTP_REQUEST_METHOD, &report.method),
        text(semattr::URL_PATH, &report.path),
        attr(
            semattr::ENCORE_OCCURRENCES,
            Value::IntValue(i64::try_from(report.count).unwrap_or(i64::MAX)),
        ),
    ];
    if !report.caller.is_empty() {
        attrs.push(text(semattr::ENCORE_CALLER, &report.caller));
    }
    attrs
}

fn level_text(level: RunLogLevel) -> &'static str {
    match level {
        RunLogLevel::Trace => "TRACE",
        RunLogLevel::Debug => "DEBUG",
        RunLogLevel::Info | RunLogLevel::Unspecified => "INFO",
        RunLogLevel::Warn => "WARN",
        RunLogLevel::Error => "ERROR",
    }
}

fn unit_state(state: i32) -> &'static str {
    match RunUnitState::try_from(state).unwrap_or(RunUnitState::Unspecified) {
        RunUnitState::Inactive | RunUnitState::Unspecified => "cold",
        RunUnitState::Building => "building",
        RunUnitState::Starting => "starting",
        RunUnitState::Active => "active",
        RunUnitState::Reloading => "reloading",
        RunUnitState::Stopping => "stopping",
        RunUnitState::Failed => "failed",
    }
}

/// An event's severity, the service it concerns, and a line that says what it
/// is: the columns a query filters and searches on.
fn describe(msg: &Msg) -> (i32, String, String) {
    match msg {
        Msg::Started(s) => (SEV_INFO, String::new(), format!("run started: {}", s.app)),
        Msg::Exit(e) => (
            if e.code == 0 { SEV_INFO } else { SEV_ERROR },
            String::new(),
            format!("run exited with code {}", e.code),
        ),
        Msg::Gateways(g) => {
            let mut urls: Vec<String> = g
                .urls
                .iter()
                .map(|(name, url)| format!("{name} {url}"))
                .collect();
            urls.sort();
            (SEV_INFO, String::new(), urls.join(", "))
        }
        Msg::ServiceState(s) => (
            if s.state == RunUnitState::Failed as i32 {
                SEV_ERROR
            } else {
                SEV_INFO
            },
            s.name.clone(),
            format!("{} {}", s.name, unit_state(s.state)),
        ),
        Msg::InfraState(s) => (SEV_INFO, String::new(), unit_state(s.state).to_string()),
        Msg::DatabaseState(d) => (
            if d.state == RunUnitState::Failed as i32 {
                SEV_ERROR
            } else {
                SEV_INFO
            },
            String::new(),
            format!("database {} {} {}", d.name, unit_state(d.state), d.detail)
                .trim_end()
                .to_string(),
        ),
        Msg::ClickhouseDatabaseState(d) => (
            if d.state == RunUnitState::Failed as i32 {
                SEV_ERROR
            } else {
                SEV_INFO
            },
            String::new(),
            format!(
                "clickhouse database {} {} {}",
                d.name,
                unit_state(d.state),
                d.detail
            )
            .trim_end()
            .to_string(),
        ),
        Msg::RequestStarted(r) => (
            SEV_INFO,
            r.service.clone(),
            format!("{} {}", r.method, r.path).trim_start().to_string(),
        ),
        Msg::RequestEnded(r) => (
            match r.status {
                0 => SEV_ERROR,
                s if s >= 500 => SEV_ERROR,
                _ if r.error => SEV_ERROR,
                s if s >= 400 => SEV_WARN,
                _ => SEV_INFO,
            },
            String::new(),
            format!("{} in {} ms", r.status, r.duration_ms),
        ),
        Msg::Diagnostic(d) => (
            if d.warning { SEV_WARN } else { SEV_ERROR },
            String::new(),
            d.summary.clone(),
        ),
        Msg::Reload(r) if r.ended => (
            if r.errors > 0 { SEV_ERROR } else { SEV_INFO },
            String::new(),
            match r.errors {
                0 => format!("reloaded: {} stale", r.affected.join(", ")),
                n => format!("reload failed: {n} error(s)"),
            },
        ),
        Msg::Reload(r) => (
            SEV_INFO,
            String::new(),
            format!("changed: {}", r.paths.join(", ")),
        ),
        Msg::Problem(p) => {
            let kind = match RunProblemKind::try_from(p.kind).unwrap_or(RunProblemKind::Unspecified)
            {
                RunProblemKind::Parse => "parse",
                RunProblemKind::Build => "build",
                RunProblemKind::Crash => "crash",
                RunProblemKind::PostgresMigration | RunProblemKind::ClickhouseMigration => {
                    "migration"
                }
                RunProblemKind::Config => "config",
                RunProblemKind::Startup | RunProblemKind::Unspecified => "startup",
            };
            (
                SEV_ERROR,
                p.unit.clone(),
                format!("{kind} problem: {}", p.summary),
            )
        }
        Msg::ProblemResolved(p) => (SEV_INFO, String::new(), format!("resolved: {}", p.id)),
        Msg::Stale(s) => (
            SEV_INFO,
            String::new(),
            format!("stale: {}", stale_summary(s)),
        ),
        Msg::PolicyReport(r) => {
            let blocking = r.findings.iter().filter(|f| f.blocking).count();
            let severity = if blocking > 0 {
                SEV_ERROR
            } else if r.findings.is_empty() {
                SEV_INFO
            } else {
                SEV_WARN
            };
            let line = if r.findings.is_empty() {
                format!("policies: all {} hold", r.policies)
            } else {
                format!(
                    "policies: {} finding(s), {blocking} blocking",
                    r.findings.len()
                )
            };
            (severity, String::new(), line)
        }
        Msg::Propagation(p) => (
            SEV_WARN,
            p.callee.clone(),
            format!(
                "{} call to {} {} {}{}{}",
                p.verdict,
                p.callee,
                p.method,
                p.path,
                match p.caller.is_empty() {
                    true => String::new(),
                    false => format!(" from {}", p.caller),
                },
                match p.count {
                    0 | 1 => String::new(),
                    n => format!(" ({n} times)"),
                },
            ),
        ),
        // Handled by the caller, or never stored.
        Msg::Log(_) | Msg::Output(_) | Msg::Stats(_) | Msg::Trace(_) | Msg::MigrateFailed(_) => {
            (0, String::new(), String::new())
        }
    }
}

/// Turns a stored record back into the message it was. `None` if the record
/// does not decode — one written by a newer daemon, say.
pub fn decode(row: &LogRow) -> Option<RunMessage> {
    let record = LogRecord::decode(row.record.as_slice()).ok()?;
    let ts_unix_ms = row.time_unix_nanos / 1_000_000;
    let text = |record: &LogRecord| match record.body.as_ref()?.value.as_ref()? {
        Value::StringValue(text) => Some(text.clone()),
        _ => None,
    };
    let flag = |record: &LogRecord, key: &str| {
        record.attributes.iter().any(|kv| {
            kv.key == key
                && matches!(
                    kv.value.as_ref().and_then(|v| v.value.as_ref()),
                    Some(Value::BoolValue(true))
                )
        })
    };

    let msg = match row.event_name.as_str() {
        "" => Msg::Log(RunLog {
            service: row.service.clone(),
            level: level(record.severity_number) as i32,
            message: text(&record).unwrap_or_default(),
            fields: record
                .attributes
                .iter()
                .map(|kv| RunLogField {
                    key: kv.key.clone(),
                    value: match kv.value.as_ref().and_then(|v| v.value.as_ref()) {
                        Some(Value::StringValue(s)) => s.clone(),
                        Some(Value::BoolValue(b)) => b.to_string(),
                        Some(Value::IntValue(i)) => i.to_string(),
                        Some(Value::DoubleValue(d)) => d.to_string(),
                        _ => String::new(),
                    },
                })
                .collect(),
            ts: String::new(),
            trace_id: id_hex(&record.trace_id),
            span_id: id_hex(&record.span_id),
            logger: row.scope.clone(),
        }),
        OUTPUT => {
            let mut bytes = text(&record).unwrap_or_default().into_bytes();
            bytes.push(b'\n');
            let stderr = record.attributes.iter().any(|kv| {
                kv.key == ATTR_STREAM
                    && matches!(
                        kv.value.as_ref().and_then(|v| v.value.as_ref()),
                        Some(Value::StringValue(s)) if s == "stderr"
                    )
            });
            let (stdout, stderr) = if stderr {
                (Vec::new(), bytes)
            } else {
                (bytes, Vec::new())
            };
            Msg::Output(RunOutput {
                stdout,
                stderr,
                unit: row.service.clone(),
                build: flag(&record, ATTR_BUILD),
                notice: flag(&record, ATTR_NOTICE),
            })
        }
        _ => {
            let Some(Value::BytesValue(bytes)) = record.body.as_ref()?.value.as_ref() else {
                return None;
            };
            return RunMessage::decode(bytes.as_slice()).ok();
        }
    };
    Some(RunMessage {
        ts_unix_ms,
        msg: Some(msg),
    })
}

/// The stale services, each with why: "orders (source), users (secrets
/// StripeKey), web (config gateways)". A service reported with no reasons is
/// named alone.
fn stale_summary(stale: &RunStale) -> String {
    stale
        .services
        .iter()
        .map(|service| {
            let why: Vec<String> = stale
                .reasons
                .iter()
                .filter(|r| &r.service == service)
                .flat_map(|r| &r.reasons)
                .map(|reason| match RunStaleKind::try_from(reason.kind) {
                    Ok(RunStaleKind::Source) => "source".to_string(),
                    Ok(RunStaleKind::Config) if reason.changed.is_empty() => "config".to_string(),
                    Ok(RunStaleKind::Config) => format!("config {}", reason.changed.join(", ")),
                    Ok(RunStaleKind::Secrets) => {
                        format!("secrets {}", reason.secrets.join(", "))
                    }
                    _ => "unknown".to_string(),
                })
                .collect();
            match why.as_slice() {
                [] => service.clone(),
                why => format!("{service} ({})", why.join("; ")),
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::pb;

    fn stored(msg: &RunMessage, entry: &str) -> LogRow {
        let new = encode(msg, "default", entry).expect("stored");
        LogRow {
            seq: 1,
            workspace: new.workspace,
            time_unix_nanos: new.time_unix_nanos,
            severity: new.severity,
            event_name: new.event_name,
            service: new.service,
            trace_id: new.trace_id,
            span_id: new.span_id,
            entry: new.entry,
            body: new.body,
            scope: new.scope,
            record: new.record,
        }
    }

    fn at(msg: Msg) -> RunMessage {
        RunMessage {
            ts_unix_ms: 1_790_769_871_204,
            msg: Some(msg),
        }
    }

    #[test]
    fn a_log_line_is_an_ordinary_log_record() {
        let msg = at(Msg::Log(RunLog {
            service: "orders".into(),
            level: RunLogLevel::Error as i32,
            message: "charge failed".into(),
            fields: vec![RunLogField {
                key: "order".into(),
                value: "42".into(),
            }],
            ts: String::new(),
            trace_id: "4f2a91c0000000000000000000000001".into(),
            span_id: "00000000000000a1".into(),
            logger: "billing".into(),
        }));
        let row = stored(&msg, "req/4f2a91c0");
        // What a query filters on is beside the record…
        assert_eq!(row.event_name, "");
        assert_eq!(row.service, "orders");
        assert_eq!(row.severity, SEV_ERROR);
        assert_eq!(row.body, "charge failed");
        assert_eq!(row.entry, "req/4f2a91c0");
        assert_eq!(row.trace_id.as_ref().map(Vec::len), Some(16));
        // Its logger is its instrumentation scope.
        assert_eq!(row.scope, "billing");
        // …and the record is one any OTLP reader understands.
        let record = LogRecord::decode(row.record.as_slice()).unwrap();
        assert_eq!(record.severity_text, "ERROR");
        assert_eq!(record.body, string("charge failed"));
        assert_eq!(record.attributes.len(), 1);
        assert_eq!(decode(&row), Some(msg));
    }

    #[test]
    fn a_log_line_without_a_trace_stays_without_one() {
        let msg = at(Msg::Log(RunLog {
            service: "orders".into(),
            level: RunLogLevel::Info as i32,
            message: "up".into(),
            ..Default::default()
        }));
        let row = stored(&msg, "");
        assert_eq!(row.trace_id, None);
        assert_eq!(decode(&row), Some(msg));
    }

    #[test]
    fn output_keeps_its_stream_and_its_flags() {
        for (stdout, stderr, build, notice) in [
            (b"listening\n".to_vec(), Vec::new(), false, false),
            (Vec::new(), b"warning: x\n".to_vec(), true, false),
            (b"frontend up\n".to_vec(), Vec::new(), false, true),
        ] {
            let msg = at(Msg::Output(RunOutput {
                stdout,
                stderr,
                unit: "web".into(),
                build,
                notice,
            }));
            let row = stored(&msg, "");
            assert_eq!(row.event_name, OUTPUT);
            assert_eq!(row.service, "web");
            assert!(!row.body.ends_with('\n'));
            assert_eq!(decode(&row), Some(msg));
        }
    }

    #[test]
    fn an_event_comes_back_exactly_as_it_was_reported() {
        let events = [
            Msg::Started(pb::RunStarted {
                app: "shop".into(),
                namespace: "default".into(),
                watch: true,
                proxy_url: "http://127.0.0.1:4000".into(),
                dashboard_url: String::new(),
                service_idle_ms: 600_000,
                external_databases: Vec::new(),
                external_topics: Vec::new(),
            }),
            Msg::ServiceState(pb::RunServiceState {
                name: "orders".into(),
                state: RunUnitState::Starting as i32,
                port: Some(4123),
                lang: "go".into(),
                cause: Some(pb::RunCause {
                    request_id: Some(7),
                    text: String::new(),
                }),
                ..Default::default()
            }),
            Msg::RequestStarted(pb::RunRequestStarted {
                id: 7,
                trace_id: "4f2a91c0000000000000000000000001".into(),
                span_id: "00000000000000a1".into(),
                method: "POST".into(),
                path: "/orders".into(),
                service: "orders".into(),
                ..Default::default()
            }),
            Msg::RequestEnded(pb::RunRequestEnded {
                id: 7,
                status: 500,
                duration_ms: 12,
                error: true,
                held_ms: 3,
            }),
            Msg::Problem(pb::RunProblem {
                id: "build/orders".into(),
                unit: "orders".into(),
                kind: RunProblemKind::Build as i32,
                summary: "build failed · exit code 1".into(),
                ..Default::default()
            }),
            Msg::Stale(pb::RunStale {
                services: vec!["orders".into()],
                ..Default::default()
            }),
            Msg::Exit(pb::RunExit { code: 0 }),
        ];
        for event in events {
            let msg = at(event);
            let row = stored(&msg, "");
            assert!(row.event_name.starts_with("encore."), "{row:?}");
            assert_eq!(decode(&row), Some(msg));
        }
    }

    #[test]
    fn an_events_columns_say_what_it_is() {
        let start = stored(
            &at(Msg::RequestStarted(pb::RunRequestStarted {
                id: 7,
                trace_id: "4f2a91c0000000000000000000000001".into(),
                method: "POST".into(),
                path: "/orders".into(),
                service: "orders".into(),
                ..Default::default()
            })),
            "req/4f2a91c0",
        );
        assert_eq!(start.service, "orders");
        assert_eq!(start.body, "POST /orders");
        assert!(start.trace_id.is_some());

        let end = stored(
            &at(Msg::RequestEnded(pb::RunRequestEnded {
                id: 7,
                status: 404,
                ..Default::default()
            })),
            "req/4f2a91c0",
        );
        assert_eq!(end.severity, SEV_WARN);

        let problem = stored(
            &at(Msg::Problem(pb::RunProblem {
                unit: "orders".into(),
                kind: RunProblemKind::Crash as i32,
                summary: "exited".into(),
                ..Default::default()
            })),
            "",
        );
        assert_eq!(problem.severity, SEV_ERROR);
        assert_eq!(problem.service, "orders");
    }

    /// A propagation report is queried by its event name, its attributes and
    /// its trace, and comes back as it was reported.
    #[test]
    fn a_propagation_report_is_an_event_with_its_fields_as_attributes() {
        let report = |caller: &str| {
            at(Msg::Propagation(pb::RunPropagation {
                verdict: "context_dropped".into(),
                callee: "billing".into(),
                caller: caller.into(),
                method: "POST".into(),
                path: "/charge".into(),
                trace_id: "4f2a91c0000000000000000000000001".into(),
                count: 3,
            }))
        };
        let msg = report("api:orders.Pay");
        let row = stored(&msg, "");
        assert_eq!(row.event_name, "encore.propagation.broken");
        assert_eq!(row.severity, SEV_WARN);
        assert_eq!(row.service, "billing");
        assert_eq!(
            row.body,
            "context_dropped call to billing POST /charge from api:orders.Pay (3 times)"
        );
        assert_eq!(row.trace_id.as_ref().map(Vec::len), Some(16));
        let record = LogRecord::decode(row.record.as_slice()).unwrap();
        let attrs: Vec<(String, Option<Value>)> = record
            .attributes
            .into_iter()
            .map(|kv| (kv.key, kv.value.and_then(|v| v.value)))
            .collect();
        let text = |k: &str, v: &str| (k.to_string(), Some(Value::StringValue(v.into())));
        assert_eq!(
            attrs,
            vec![
                text("encore.propagation", "context_dropped"),
                text("encore.callee", "billing"),
                text("http.request.method", "POST"),
                text("url.path", "/charge"),
                ("encore.occurrences".to_string(), Some(Value::IntValue(3))),
                text("encore.caller", "api:orders.Pay"),
            ]
        );
        assert_eq!(decode(&row), Some(msg));

        // A call that named no caller has no caller attribute.
        let record = LogRecord::decode(stored(&report(""), "").record.as_slice()).unwrap();
        assert!(record.attributes.iter().all(|kv| kv.key != "encore.caller"));
    }

    #[test]
    fn samples_and_fetched_traces_are_not_stored() {
        assert!(encode(&at(Msg::Stats(pb::RunStats::default())), "default", "").is_none());
        assert!(encode(&at(Msg::Trace(pb::RunTrace::default())), "default", "").is_none());
    }
}
