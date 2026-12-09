//! The propagation tool: the calls between the app's services that lost the
//! context of the request they were made for — its trace, its Request
//! Context — as the service proxy's check judged them (`encore_gateway` ADR
//! 0003).
//!
//! The proxy reports a caller's calls to a service's path with one verdict
//! when it first sees one, then at most every ten minutes with how many there
//! were since. Each report is an event in the telemetry store
//! ([`codec::PROPAGATION_BROKEN`]). The tool reads a session's and adds up
//! each call's reports, so an agent sees every broken call once, how often it
//! happened, a few of its traces, and what to change.

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use encore_telemetry::propagation::Verdict;
use serde_json::{Map, Value, json};

use super::{Tools, number, text};
use crate::daemon::pb::{self, RunPropagation, run_message::Msg};
use crate::daemon::workspace::codec;

/// How many of a call's traces are shown: enough to open one, and see that
/// they differ.
const TRACES_SHOWN: usize = 3;

/// The verdicts a call is reported with.
const BROKEN: [Verdict; 3] = [
    Verdict::Untraced,
    Verdict::Detached,
    Verdict::ContextDropped,
];

impl Tools {
    pub(super) async fn propagation(&self, args: &Map<String, Value>) -> Result<String, String> {
        let app_root = self.app_root()?;
        let verdict = match text(args, "verdict") {
            Some(name) => Some(verdict(&name).ok_or_else(|| {
                format!("unknown verdict {name:?}: use untraced, detached or context_dropped")
            })?),
            None => None,
        };
        let since_unix_ms = match text(args, "since") {
            Some(since) => {
                let since = crate::run_log::parse_since(&since)?;
                Some(now_ms().saturating_sub(since.as_millis() as u64))
            }
            None => None,
        };
        let filter = Filter {
            service: text(args, "service"),
            verdict,
            since_unix_ms,
        };
        let session = number(args, "session").unwrap_or(0) as u32;
        let test_session = super::flag(args, "test_session").unwrap_or(false);

        // Every report of the session, a page at a time. The filters are
        // applied here, not by the store, so that an answer can tell "none
        // match" from "none at all".
        let mut reports = Vec::new();
        let mut after = None;
        let cursor = loop {
            let page = crate::daemon::workspace::query::read_history(
                &pb::QueryLogsRequest {
                    app_root: app_root.clone(),
                    run: Some(session),
                    after,
                    filter: Some(pb::LogFilter {
                        events: vec![codec::PROPAGATION_BROKEN.to_string()],
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                test_session,
            )
            .await
            .map_err(|status| status.message().to_string())?;
            after = page.entries.last().map(|entry| entry.seq).or(after);
            reports.extend(page.entries.into_iter().filter_map(|entry| {
                let message = entry.message?;
                match message.msg? {
                    Msg::Propagation(report) => Some((message.ts_unix_ms, report)),
                    _ => None,
                }
            }));
            if !page.truncated {
                break page.cursor;
            }
        };

        let mut out = listing(&reports, &filter, session);
        out.push_str(&format!("\ncursor: {cursor}\n"));
        Ok(super::clip(&out, super::MAX_TEXT))
    }
}

/// What the reports listed are narrowed to.
#[derive(Default)]
struct Filter {
    /// Only calls to this service.
    service: Option<String>,
    verdict: Option<Verdict>,
    /// Only reports made at or after this time.
    since_unix_ms: Option<u64>,
}

impl Filter {
    fn admits(&self, ts_unix_ms: u64, report: &RunPropagation) -> bool {
        self.service.as_ref().is_none_or(|s| *s == report.callee)
            && self.verdict.is_none_or(|v| v.as_str() == report.verdict)
            && self.since_unix_ms.is_none_or(|since| ts_unix_ms >= since)
    }
}

/// One broken call: a caller's calls to a service's path, with one verdict,
/// over all of their reports.
struct Call<'a> {
    report: &'a RunPropagation,
    /// How many calls the reports count.
    times: u64,
    reports: usize,
    first_unix_ms: u64,
    last_unix_ms: u64,
    /// The latest of the traces the calls carried, newest first.
    traces: Vec<&'a str>,
}

/// The session's reports, `reports`, as the tool answers with them: each
/// broken call once, most frequent first, then what each verdict among them
/// means and how to fix it.
fn listing(reports: &[(u64, RunPropagation)], filter: &Filter, session: u32) -> String {
    let admitted: Vec<&(u64, RunPropagation)> = reports
        .iter()
        .filter(|(ts, report)| filter.admits(*ts, report))
        .collect();
    if admitted.is_empty() {
        return match reports.len() {
            0 => format!(
                "no call between the app's services lost its request's context in session \
                 {session}.\nThe check is on in every local session: each call a service makes \
                 to another through the service proxy is checked for the context of the request \
                 it is made for. Calls to anything outside the app are not checked.\n"
            ),
            n => format!(
                "nothing matches: session {session} has {n} propagation report(s), none for \
                 what `service`, `verdict` and `since` ask. Leave them out to see every one.\n"
            ),
        };
    }

    let mut calls: Vec<Call> = Vec::new();
    let mut index: HashMap<(&str, &str, &str, &str, &str), usize> = HashMap::new();
    for (ts, report) in admitted {
        let key = (
            report.callee.as_str(),
            report.method.as_str(),
            report.path.as_str(),
            report.verdict.as_str(),
            report.caller.as_str(),
        );
        let at = *index.entry(key).or_insert_with(|| {
            calls.push(Call {
                report,
                times: 0,
                reports: 0,
                first_unix_ms: *ts,
                last_unix_ms: *ts,
                traces: Vec::new(),
            });
            calls.len() - 1
        });
        let call = &mut calls[at];
        // A report counts the call it was made for, at least.
        call.times += report.count.max(1);
        call.reports += 1;
        call.first_unix_ms = call.first_unix_ms.min(*ts);
        call.last_unix_ms = call.last_unix_ms.max(*ts);
        if !report.trace_id.is_empty() && !call.traces.contains(&report.trace_id.as_str()) {
            call.traces.insert(0, &report.trace_id);
            call.traces.truncate(TRACES_SHOWN);
        }
    }
    calls.sort_by(|a, b| {
        (b.times, b.last_unix_ms)
            .cmp(&(a.times, a.last_unix_ms))
            .then_with(|| a.report.callee.cmp(&b.report.callee))
            .then_with(|| a.report.path.cmp(&b.report.path))
    });

    let total: u64 = calls.iter().map(|call| call.times).sum();
    let mut out = format!(
        "In session {session}, {} call(s) between services lost their request's context, {total} \
         time(s) in all:\n",
        calls.len()
    );
    for call in &calls {
        let r = call.report;
        let caller = match r.caller.as_str() {
            "" => "caller unknown".to_string(),
            caller => format!("from {caller}"),
        };
        out.push_str(&format!(
            "\n- {}: {} {} {}, {caller}\n",
            r.verdict, r.callee, r.method, r.path
        ));
        let first = time(call.first_unix_ms);
        out.push_str(&match call.reports {
            1 => format!("  {} time(s) · reported {first}\n", call.times),
            n => format!(
                "  {} time(s) · first reported {first} · last {} ({n} reports)\n",
                call.times,
                time(call.last_unix_ms)
            ),
        });
        out.push_str(&match call.traces.as_slice() {
            [] => "  no trace: the calls carried none\n".to_string(),
            traces => format!("  traces: {} (`trace` shows one)\n", traces.join(", ")),
        });
    }

    out.push_str("\nWhat each verdict means, and the fix:\n");
    for verdict in BROKEN {
        if calls
            .iter()
            .any(|call| call.report.verdict == verdict.as_str())
        {
            out.push_str(&format!(
                "\n- {verdict}: {}.\n  Fix: {}\n",
                verdict.explain(),
                fix(verdict)
            ));
        }
    }
    out.push_str(
        "\nA call is reported when it is first seen, then at most every 10 minutes with how many \
         there were since: the latest are not counted until the next report.\n",
    );
    out
}

/// The verdict `name` is, as `encore.propagation` has it. Only those a call
/// is reported with.
fn verdict(name: &str) -> Option<Verdict> {
    BROKEN.into_iter().find(|verdict| verdict.as_str() == name)
}

/// What to change in a service whose calls get `verdict`.
fn fix(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Untraced => {
            "instrument the HTTP client used for service-to-service calls so each request \
             carries the incoming trace context. In Go, wrap the transport with \
             services.Transport(otelhttp.NewTransport(http.DefaultTransport)), which also \
             propagates Request Context."
        }
        Verdict::Detached => {
            "pass the incoming request's context from a tracing-instrumented server (in Go, \
             otelhttp.NewHandler). Build outbound requests with \
             http.NewRequestWithContext(ctx, …) using r.Context() instead of \
             context.Background() or context.TODO(), and pass ctx to any goroutines making \
             calls. Calls made outside a request (such as at startup or in background loops) \
             are expected to appear here."
        }
        Verdict::ContextDropped => {
            "route service-to-service calls through services.Transport (Go) to forward \
             Request Context headers, or inject them manually with reqctx.Inject. In Go, \
             ensure Encore's propagator is installed during tracing setup with \
             otel.SetTextMapPropagator(tracing.Propagator())."
        }
        Verdict::Propagated => "no action needed: the call propagated its request context.",
    }
}

/// A Unix time in milliseconds, as UTC to the millisecond.
fn time(unix_ms: u64) -> String {
    chrono::DateTime::from_timestamp_millis(unix_ms as i64)
        .map(|at| at.format("%Y-%m-%d %H:%M:%S%.3f UTC").to_string())
        .unwrap_or_default()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

/// The propagation tool, as `tools/list` describes it.
pub(super) fn tools() -> Vec<Value> {
    vec![json!({
        "name": "propagation",
        "description": "List service-to-service calls that lost their incoming request context \
            (trace context or Request Context headers), as detected by the local service proxy. \
            Groups each broken call with the target service and path, verdict, caller, count, \
            timestamp, sample traces, and fix instructions. Use this when distributed traces \
            break apart or downstream services miss Request Context fields.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "service": { "type": "string", "description": "Only calls to this service." },
                "verdict": {
                    "type": "string",
                    "enum": ["untraced", "detached", "context_dropped"],
                    "description": "Only calls with this verdict: `untraced` (no trace context), `detached` (a trace of its own), `context_dropped` (the trace, without the Request Context)."
                },
                "since": { "type": "string", "description": "Only what was reported within this long of now: \"30s\", \"5m\", \"2h\"." },
                "session": { "type": "integer", "description": "Which session: 0 is the latest (the default), 1 the one before it." }
            }
        },
        "annotations": { "readOnlyHint": true, "openWorldHint": false },
    })]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(
        verdict: &str,
        callee: &str,
        caller: &str,
        trace: &str,
        count: u64,
    ) -> RunPropagation {
        RunPropagation {
            verdict: verdict.into(),
            callee: callee.into(),
            caller: caller.into(),
            method: "POST".into(),
            path: format!("/{callee}"),
            trace_id: trace.into(),
            count,
        }
    }

    /// 2026-10-19 12:00:00 UTC, and `s` seconds after it.
    fn at(s: u64) -> u64 {
        1_792_411_200_000 + s * 1000
    }

    fn reports() -> Vec<(u64, RunPropagation)> {
        vec![
            (
                at(0),
                report("context_dropped", "billing", "api:orders.Pay", "t1", 1),
            ),
            (at(10), report("untraced", "users", "", "", 1)),
            (
                at(600),
                report("context_dropped", "billing", "api:orders.Pay", "t2", 4),
            ),
            (
                at(1200),
                report("context_dropped", "billing", "api:orders.Pay", "t3", 2),
            ),
            (
                at(1800),
                report("context_dropped", "billing", "api:orders.Pay", "t4", 1),
            ),
            // Another caller of the same path is another broken call.
            (at(30), report("context_dropped", "billing", "", "t5", 1)),
        ]
    }

    #[test]
    fn each_broken_call_is_listed_once_with_its_reports_added_up() {
        let out = listing(&reports(), &Filter::default(), 0);
        assert_eq!(
            out,
            "In session 0, 3 call(s) between services lost their request's context, 10 time(s) \
             in all:\n\
             \n\
             - context_dropped: billing POST /billing, from api:orders.Pay\n\
             \x20 8 time(s) · first reported 2026-10-19 12:00:00.000 UTC · last 2026-10-19 \
             12:30:00.000 UTC (4 reports)\n\
             \x20 traces: t4, t3, t2 (`trace` shows one)\n\
             \n\
             - context_dropped: billing POST /billing, caller unknown\n\
             \x20 1 time(s) · reported 2026-10-19 12:00:30.000 UTC\n\
             \x20 traces: t5 (`trace` shows one)\n\
             \n\
             - untraced: users POST /users, caller unknown\n\
             \x20 1 time(s) · reported 2026-10-19 12:00:10.000 UTC\n\
             \x20 no trace: the calls carried none\n\
             \n\
             What each verdict means, and the fix:\n\
             \n\
             - untraced: a service called another without trace context: its HTTP client is \
             not instrumented, so the call's trace and Request Context are lost.\n\
             \x20 Fix: instrument the HTTP client used for service-to-service calls so each \
             request carries the incoming trace context. In Go, wrap the transport with \
             services.Transport(otelhttp.NewTransport(http.DefaultTransport)), which also \
             propagates Request Context.\n\
             \n\
             - context_dropped: a service called another without its request's Request \
             Context: the trace propagates and the fields do not, as its HTTP client does not \
             inject them.\n\
             \x20 Fix: route service-to-service calls through services.Transport (Go) to forward \
             Request Context headers, or inject them manually with reqctx.Inject. In Go, ensure \
             Encore's propagator is installed during tracing setup with \
             otel.SetTextMapPropagator(tracing.Propagator()).\n\
             \n\
             A call is reported when it is first seen, then at most every 10 minutes with how \
             many there were since: the latest are not counted until the next report.\n"
        );
    }

    #[test]
    fn filters_narrow_to_a_service_a_verdict_and_a_time() {
        let reports = reports();
        let listed = |filter: Filter| listing(&reports, &filter, 0);

        let users = listed(Filter {
            service: Some("users".into()),
            ..Default::default()
        });
        assert!(users.starts_with("In session 0, 1 call(s)"), "{users}");
        assert!(users.contains("- untraced: users POST /users"), "{users}");
        assert!(!users.contains("billing"), "{users}");
        // Only the verdicts listed are explained.
        assert!(users.contains("- untraced: a service called"), "{users}");
        assert!(!users.contains("- context_dropped: a service"), "{users}");

        let dropped = listed(Filter {
            verdict: Some(Verdict::ContextDropped),
            ..Default::default()
        });
        assert!(dropped.contains("2 call(s)"), "{dropped}");
        assert!(!dropped.contains("untraced"), "{dropped}");

        // Since 12:15: the last two reports of the call from orders.Pay.
        let recent = listed(Filter {
            since_unix_ms: Some(at(900)),
            ..Default::default()
        });
        assert!(recent.contains("1 call(s)"), "{recent}");
        assert!(
            recent.contains("3 time(s) · first reported 2026-10-19 12:20:00"),
            "{recent}"
        );

        let none = listed(Filter {
            service: Some("orders".into()),
            ..Default::default()
        });
        assert!(none.starts_with("nothing matches: session 0 has 6 propagation report(s)"));
    }

    #[test]
    fn a_session_without_reports_says_the_check_found_nothing() {
        let out = listing(&[], &Filter::default(), 1);
        assert!(
            out.starts_with(
                "no call between the app's services lost its request's context in session 1."
            ),
            "{out}"
        );
        assert!(
            out.contains("The check is on in every local session"),
            "{out}"
        );
    }

    #[test]
    fn a_call_keeps_its_latest_traces() {
        let reports: Vec<_> = (0..5)
            .map(|i| (at(i), report("detached", "users", "", &format!("t{i}"), 1)))
            .chain([(at(9), report("detached", "users", "", "t4", 1))])
            .collect();
        let out = listing(&reports, &Filter::default(), 0);
        assert!(out.contains("traces: t4, t3, t2 (`trace`"), "{out}");
        assert!(out.contains("6 time(s)"), "{out}");
        assert!(
            out.contains("Fix: pass the incoming request's context"),
            "{out}"
        );
    }

    #[test]
    fn only_the_verdicts_a_call_is_reported_with_are_known() {
        assert_eq!(verdict("detached"), Some(Verdict::Detached));
        assert_eq!(verdict("context_dropped"), Some(Verdict::ContextDropped));
        assert_eq!(verdict("propagated"), None);
    }
}
