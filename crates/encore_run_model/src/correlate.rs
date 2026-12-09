//! Attributing run events to entries.
//!
//! The [`Correlator`] reads the flat event stream and decides, for each event,
//! which entry it belongs to and how deep: a log line under the request that
//! logged it, a service-to-service call under the request that made it, a
//! compiler's output under the startup it is part of.
//!
//! Trace data makes this exact, and it is optional. A line logged under a span
//! the service made for itself names only its trace; it goes under the request
//! of that trace to its service that was in flight when it was logged. Without
//! a trace id on a line the correlator falls back to what it can see: if
//! exactly one request of the line's service was running when the line was
//! written, the line goes under that request, marked `inferred`; otherwise it
//! stays a line of its own, in arrival order.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, VecDeque};

use crate::event::*;
use crate::record::{
    Ev, LogRec, OutputRec, PolicyRec, Record, ReqEnd, ReqStart, StartRec, StartupEnd, StartupStart,
    startup_key,
};

/// How many finished requests are remembered, so that a line arriving after its
/// request ended (output pipes lag the proxy) still lands under it.
const RECENT_REQUESTS: usize = 2048;

/// How many finished requests a line with no trace is still placed against.
const RECENT_UNTRACED: usize = 256;

/// The entry the run's own announcements go in.
const RUN_ENTRY: &str = "run";

/// Where a record goes: its entry, its depth, and the key of the row it sits
/// under (empty when that is the entry's start).
#[derive(Clone, Debug, Default)]
struct Slot {
    entry: String,
    depth: u32,
    parent: String,
}

impl Slot {
    /// An entry's own start or end.
    fn head(entry: String) -> Slot {
        Slot {
            entry,
            ..Default::default()
        }
    }

    /// Where the records go that sit under the row in this slot, which `key`
    /// names.
    fn under(&self, key: &str) -> Slot {
        Slot {
            entry: self.entry.clone(),
            depth: self.depth + 1,
            parent: if self.depth == 0 {
                String::new()
            } else {
                key.to_string()
            },
        }
    }

    fn record(self, ts: u64, ev: Ev) -> Record {
        Record {
            ts,
            entry: self.entry,
            depth: self.depth,
            parent: self.parent,
            continued: false,
            ev,
        }
    }
}

struct OpenRequest {
    slot: Slot,
    /// Where what the request causes goes.
    inside: Slot,
    span: String,
    trace: String,
    service: String,
    root: bool,
    started: u64,
    /// The databases the request has waited for, and since when. A database
    /// that fails to start is retried, and the request waits through every
    /// attempt in one row.
    waited_for: Vec<(String, u64)>,
}

/// A request of a trace, as a line of the trace is placed by.
struct Member {
    id: u64,
    service: String,
    inside: Slot,
    started: u64,
    ended: Option<u64>,
}

struct OpenStartup {
    slot: Slot,
    /// Where what the startup writes goes.
    inside: Slot,
    started: u64,
    build_started: Option<u64>,
    build_ms: Option<u64>,
    lines: u32,
    port: Option<u16>,
}

#[derive(Clone)]
struct OpenDatabase {
    entry: String,
    /// Where the wait of the request held up by the start goes, if one was,
    /// and since when that request has been waiting.
    waiter: Option<(Slot, u64)>,
    started: u64,
}

/// Turns [`RunEvent`]s into [`Record`]s. See the module docs.
#[derive(Default)]
pub struct Correlator {
    /// Requests in flight, by proxy id.
    open: HashMap<u64, OpenRequest>,
    /// Where what each known span causes goes. Outlives the request by a while.
    spans: HashMap<String, Slot>,
    /// Where a line goes that names a trace but no span we know: the trace's
    /// first root request.
    traces: HashMap<String, Slot>,
    /// The requests of each trace, in the order they began. A line that names
    /// a trace but a span nobody has seen — the service's own, inside the hop
    /// the proxy made — goes under the request of its trace to its service
    /// that was in flight when it was logged (see [`Correlator::member`]).
    members: HashMap<String, Vec<Member>>,
    /// Finished requests, oldest first, as `(span, trace, entry)`.
    recent: VecDeque<(String, String, String)>,
    /// Finished requests, oldest first, as what a line with no trace that
    /// was written while one ran is placed against.
    finished: VecDeque<Member>,
    /// Startups in progress, by unit name.
    startups: HashMap<String, OpenStartup>,
    /// Databases starting, by name.
    databases: HashMap<String, OpenDatabase>,
    /// The reload being applied, if one is.
    reload: Option<String>,
    /// Request entry ids in use, so two roots of one trace get distinct ones.
    request_entries: HashMap<String, u32>,
    startup_seq: HashMap<String, u32>,
    seq: u32,
    /// The stretch of uncaused lines being written: `(service, entry)`.
    background: Option<(String, String)>,
    /// The entry of the last record emitted.
    last_entry: String,
    /// Whether the last policy report had findings.
    policy_findings: bool,
}

impl Correlator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Attributes one event, returning the records it becomes. Some events
    /// (infrastructure state, stats) become none.
    pub fn push(&mut self, ev: &Stamped) -> Vec<Record> {
        let ts = ev.ts_ms;
        let records = match &ev.event {
            RunEvent::Started(info) => {
                let mut records = vec![self.run_record(
                    ts,
                    Ev::RunStart {
                        app: info.app.clone(),
                        namespace: info.namespace.clone(),
                        watch: info.watch,
                    },
                )];
                // Said here as well as drawn: off a terminal, this is the
                // only place the dashboard's URL, app name and all, appears.
                if !info.dashboard_url.is_empty() {
                    records.push(self.run_record(
                        ts,
                        Ev::Dashboard {
                            url: info.dashboard_url.clone(),
                        },
                    ));
                }
                for db in &info.external_databases {
                    records.push(self.run_record(
                        ts,
                        Ev::ExternalDatabase {
                            name: db.name.clone(),
                            server: db.server.clone(),
                            by: db.by.clone(),
                        },
                    ));
                }
                for topic in &info.external_topics {
                    records.push(self.run_record(
                        ts,
                        Ev::ExternalTopic {
                            name: topic.name.clone(),
                            broker: topic.broker.clone(),
                            by: topic.by.clone(),
                        },
                    ));
                }
                records
            }
            RunEvent::Gateways(g) => g
                .urls
                .iter()
                .map(|(name, url)| {
                    self.run_record(
                        ts,
                        Ev::Gateway {
                            name: name.clone(),
                            url: url.clone(),
                            default: g.urls.len() > 1 && *name == g.default_gateway,
                        },
                    )
                })
                .collect(),
            RunEvent::Exit(code) => vec![self.run_record(ts, Ev::RunExit { code: *code })],
            RunEvent::ServiceState(s) => self.service_state(ts, s).into_iter().collect(),
            RunEvent::DatabaseState(d) => self.database_state(ts, d),
            RunEvent::RequestStarted(r) => vec![self.request_started(ts, r)],
            RunEvent::RequestEnded(r) => self.request_ended(ts, r).into_iter().collect(),
            RunEvent::Log(l) => vec![self.log(ts, l)],
            RunEvent::Output(o) => vec![self.output(ts, o)],
            RunEvent::Diagnostic(d) => vec![self.diagnostic(ts, d)],
            RunEvent::Reload(r) => vec![self.reload(ts, r)],
            RunEvent::Problem(p) => vec![self.problem(ts, p)],
            RunEvent::ProblemResolved(id) => vec![
                Slot::head(format!("problem/{id}"))
                    .record(ts, Ev::ProblemResolved { id: id.clone() }),
            ],
            RunEvent::PolicyReport(r) => self.policy(ts, r).into_iter().collect(),
            // Not the feed's business.
            // Not the feed's business. Infrastructure is started with the run,
            // not on demand: its starting is not news.
            RunEvent::InfraState(_)
            | RunEvent::Stats(_)
            | RunEvent::Trace(_)
            | RunEvent::MigrateFailed { .. } => Vec::new(),
        };
        if let Some(last) = records.last() {
            self.last_entry.clone_from(&last.entry);
        }
        records
    }

    fn run_record(&self, ts: u64, ev: Ev) -> Record {
        Slot::head(RUN_ENTRY.to_string()).record(ts, ev)
    }

    // ---- requests ---------------------------------------------------------

    fn request_started(&mut self, ts: u64, r: &RequestStart) -> Record {
        let start = ReqStart {
            method: r.method.clone(),
            path: r.path.clone(),
            svc: r.service.clone(),
            source: r.source,
            trace: r.trace_id.clone(),
            span: r.span_id.clone(),
        };
        // A request made by a span we know is a call inside that span's entry.
        // A pubsub delivery or cron run is always an entry of its own, whatever
        // trace it continues: it is work the publisher didn't wait for.
        //
        // The caller's span is usually one the service made for itself, which
        // nothing here has seen. The trace still says which request it is part
        // of, so while that request is in flight the call goes directly under
        // it.
        let parent = (r.source == ReqSource::Http && !r.parent_span_id.is_empty())
            .then(|| {
                self.spans
                    .get(&r.parent_span_id)
                    .or_else(|| self.open_root(&r.trace_id))
            })
            .flatten()
            .cloned();
        let (slot, root) = match parent {
            Some(slot) => (slot, false),
            None => (Slot::head(self.request_entry(r)), true),
        };
        let inside = slot.under(&r.span_id);
        if root && !r.trace_id.is_empty() {
            self.traces
                .entry(r.trace_id.clone())
                .or_insert_with(|| inside.clone());
        }
        if !r.span_id.is_empty() {
            self.spans.insert(r.span_id.clone(), inside.clone());
        }
        if !r.trace_id.is_empty() {
            self.members
                .entry(r.trace_id.clone())
                .or_default()
                .push(Member {
                    id: r.id,
                    service: r.service.clone(),
                    inside: inside.clone(),
                    started: ts,
                    ended: None,
                });
        }
        self.open.insert(
            r.id,
            OpenRequest {
                slot: slot.clone(),
                inside,
                span: r.span_id.clone(),
                trace: r.trace_id.clone(),
                service: r.service.clone(),
                root,
                started: ts,
                waited_for: Vec::new(),
            },
        );
        slot.record(
            ts,
            if root {
                Ev::RequestStart(start)
            } else {
                Ev::CallStart(start)
            },
        )
    }

    /// Where what the trace's root request causes goes, if it is still in
    /// flight.
    fn open_root(&self, trace_id: &str) -> Option<&Slot> {
        let root = self.traces.get(trace_id)?;
        self.open
            .values()
            .any(|r| r.root && r.inside.entry == root.entry)
            .then_some(root)
    }

    /// A fresh entry id for a root request: `req/` and the first eight hex
    /// digits of its trace id, or its proxy id when it has no trace.
    fn request_entry(&mut self, r: &RequestStart) -> String {
        let base = match r.trace_id.get(..8) {
            Some(prefix) => format!("req/{prefix}"),
            None => format!("req/{}", r.id),
        };
        let uses = self.request_entries.entry(base.clone()).or_insert(0);
        *uses += 1;
        match *uses {
            1 => base,
            n => format!("{base}.{n}"),
        }
    }

    fn request_ended(&mut self, ts: u64, r: &RequestEnd) -> Option<Record> {
        // An end with no start on hand has nothing to attach to.
        let req = self.open.remove(&r.id)?;
        if let Some(member) = self
            .members
            .get_mut(&req.trace)
            .and_then(|members| members.iter_mut().rfind(|m| m.id == r.id))
        {
            member.ended = Some(ts);
        }
        self.finished.push_back(Member {
            id: r.id,
            service: req.service.clone(),
            inside: req.inside.clone(),
            started: req.started,
            ended: Some(ts),
        });
        if self.finished.len() > RECENT_UNTRACED {
            self.finished.pop_front();
        }
        let end = ReqEnd {
            status: r.status,
            dur_ms: r.duration_ms,
            held_ms: r.held_ms,
            error: r.error,
        };
        self.remember(&req);
        Some(req.slot.record(
            ts,
            if req.root {
                Ev::RequestEnd(end)
            } else {
                Ev::CallEnd {
                    span: req.span,
                    end,
                }
            },
        ))
    }

    /// Keeps a finished request's span reachable for a while, and forgets the
    /// oldest once there are too many.
    fn remember(&mut self, req: &OpenRequest) {
        // Only a root owns its trace's slot and its entry id.
        let trace = if req.root {
            req.trace.clone()
        } else {
            String::new()
        };
        self.recent
            .push_back((req.span.clone(), trace, req.slot.entry.clone()));
        while self.recent.len() > RECENT_REQUESTS {
            let Some((span, trace, entry)) = self.recent.pop_front() else {
                break;
            };
            self.spans.remove(&span);
            if !trace.is_empty() {
                self.traces.remove(&trace);
                self.members.remove(&trace);
                self.request_entries.remove(&entry);
            }
        }
    }

    // ---- lines ------------------------------------------------------------

    fn log(&mut self, ts: u64, l: &LogLine) -> Record {
        let mut rec = LogRec {
            svc: l.service.clone(),
            level: l.level,
            msg: l.message.clone(),
            fields: l.fields.iter().cloned().collect::<BTreeMap<_, _>>(),
            trace: l.trace_id.clone(),
            logger: l.logger.clone(),
            inferred: false,
            folded: false,
        };
        let traced = self
            .spans
            .get(&l.span_id)
            .or_else(|| self.member(&l.trace_id, &l.service, ts))
            .or_else(|| self.traces.get(&l.trace_id))
            .cloned();
        let slot = match traced {
            Some(slot) => slot,
            None => match self.place_line(&l.service, ts) {
                Placed::Startup(slot) => {
                    // Warnings and errors are what a startup's output is read
                    // for; they stay visible.
                    rec.folded = l.level < LogLevel::Warn;
                    self.count_folded(&l.service, rec.folded);
                    slot
                }
                Placed::Inferred(slot) => {
                    rec.inferred = true;
                    slot
                }
                Placed::Background(slot) => slot,
            },
        };
        slot.record(ts, Ev::Log(rec))
    }

    fn output(&mut self, ts: u64, o: &OutputChunk) -> Record {
        // Untagged output is the run narrating itself. Most of what it says on
        // stdout repeats what the structured events already report; stderr, and
        // the lines it marks as notices, are what the developer has to read.
        if o.unit.is_empty() {
            let level = match (o.is_stderr, o.notice) {
                (true, _) => LogLevel::Warn,
                (false, true) => LogLevel::Info,
                (false, false) => LogLevel::Trace,
            };
            return self.run_record(
                ts,
                Ev::Note {
                    level,
                    text: o.line.clone(),
                },
            );
        }
        let service = unit_service(&o.unit);
        let mut rec = OutputRec {
            svc: service.to_string(),
            line: o.line.clone(),
            stderr: o.is_stderr,
            build: o.build,
            inferred: false,
            folded: false,
        };
        let slot = match self.place_line(service, ts) {
            Placed::Startup(slot) => {
                rec.folded = true;
                self.count_folded(service, true);
                slot
            }
            Placed::Inferred(slot) => {
                rec.inferred = true;
                slot
            }
            Placed::Background(slot) => slot,
        };
        slot.record(ts, Ev::Output(rec))
    }

    /// Where a line `service` logged at `ts` in `trace` goes: under the
    /// trace's request to `service` that was in flight at `ts`, the latest to
    /// begin if several were and the latest to end of those; failing that, the
    /// one nearest `ts`, since a service's clock and the proxy's need not agree
    /// to the millisecond.
    fn member(&self, trace: &str, service: &str, ts: u64) -> Option<&Slot> {
        let away = |m: &Member| match m.ended {
            _ if ts < m.started => m.started - ts,
            Some(ended) if ts > ended => ts - ended,
            _ => 0,
        };
        self.members
            .get(trace)?
            .iter()
            .filter(|m| m.service == service)
            .min_by_key(|m| {
                (
                    away(m),
                    Reverse(m.started),
                    Reverse(m.ended.unwrap_or(u64::MAX)),
                )
            })
            .map(|m| &m.inside)
    }

    /// Decides where a line that names no trace goes, written at `ts`.
    fn place_line(&mut self, service: &str, ts: u64) -> Placed {
        // A service that is still starting is writing its startup output — also
        // when a request is being held for it.
        if let Some(startup) = self.startups.get(service) {
            return Placed::Startup(startup.inside.clone());
        }
        // The line is a request's only if it was written while that request,
        // and no other of its service, ran: one that ended before the line was
        // read counts, one that began after it was written does not. A line
        // held in a buffer is stamped when it was flushed, so it can still be
        // put under a request it predates.
        let open = self
            .open
            .values()
            .filter(|r| r.service == service && r.started <= ts)
            .map(|r| &r.inside);
        let finished = self
            .finished
            .iter()
            .filter(|m| m.service == service && m.started <= ts && m.ended >= Some(ts))
            .map(|m| &m.inside);
        let mut ran = open.chain(finished);
        if let (Some(only), None) = (ran.next(), ran.next()) {
            return Placed::Inferred(only.clone());
        }
        Placed::Background(self.background_slot(service))
    }

    /// Counts a line a startup folded away, for its end to report.
    fn count_folded(&mut self, service: &str, folded: bool) {
        if let (true, Some(startup)) = (folded, self.startups.get_mut(service)) {
            startup.lines += 1;
        }
    }

    /// The entry for a line nothing in particular caused: the stretch its
    /// service is already writing, or a new one if anything else came between.
    fn background_slot(&mut self, service: &str) -> Slot {
        let entry = match &self.background {
            Some((svc, entry)) if svc == service && *entry == self.last_entry => entry.clone(),
            _ => {
                self.seq += 1;
                let entry = format!("bg/{service}/{}", self.seq);
                self.background = Some((service.to_string(), entry.clone()));
                entry
            }
        };
        Slot::head(entry)
    }

    // ---- startups ---------------------------------------------------------

    fn service_state(&mut self, ts: u64, s: &ServiceState) -> Option<Record> {
        // One taken out of the app did not fail to start: a startup it had
        // open ends as stopped, as one the daemon stopped does. Its stop's
        // own state change may come after this, or not end it first.
        if s.removed {
            let open = self.startups.remove(&s.name)?;
            return Some(open.slot.record(
                ts,
                Ev::StartupEnd {
                    svc: s.name.clone(),
                    end: StartupEnd {
                        ok: false,
                        stopped: true,
                        build_ms: open.build_ms,
                        dur_ms: ts.saturating_sub(open.started),
                        lines: open.lines,
                        port: open.port,
                    },
                },
            ));
        }
        if s.state.is_coming_up() {
            if let Some(open) = self.startups.get_mut(&s.name) {
                // Building → starting: the build is done.
                if s.state == UnitState::Starting
                    && let (Some(began), None) = (open.build_started, open.build_ms)
                {
                    open.build_ms = Some(ts.saturating_sub(began));
                }
                open.port = s.port.or(open.port);
                return None;
            }
            // A start made for a held request belongs to that request.
            let cause = s.cause.clone().unwrap_or_default();
            let held_for = cause
                .request_id
                .and_then(|id| self.open.get(&id))
                .map(|req| req.inside.clone());
            let slot = held_for.unwrap_or_else(|| {
                let n = self.startup_seq.entry(s.name.clone()).or_insert(0);
                *n += 1;
                Slot::head(format!("startup/{}/{n}", s.name))
            });
            self.startups.insert(
                s.name.clone(),
                OpenStartup {
                    slot: slot.clone(),
                    inside: slot.under(&startup_key(&s.name)),
                    started: ts,
                    build_started: (s.state == UnitState::Building).then_some(ts),
                    build_ms: None,
                    lines: 0,
                    port: s.port,
                },
            );
            return Some(slot.record(
                ts,
                Ev::StartupStart(StartupStart {
                    svc: s.name.clone(),
                    kind: s.kind,
                    cause: cause.text,
                }),
            ));
        }

        // Any other state ends a startup in progress: up if it is active, not
        // up otherwise.
        let open = self.startups.remove(&s.name)?;
        // Active on the *previous* build means the new one, whose startup
        // this was, didn't make it.
        let ok = s.state == UnitState::Active && !s.previous_build;
        Some(open.slot.record(
            ts,
            Ev::StartupEnd {
                svc: s.name.clone(),
                end: StartupEnd {
                    ok,
                    stopped: !ok && s.stopped,
                    build_ms: open.build_ms,
                    dur_ms: ts.saturating_sub(open.started),
                    lines: open.lines,
                    port: s.port.or(open.port),
                },
            },
        ))
    }

    /// A database starting is an entry of its own, like a service's startup.
    /// The request that had to wait for it gets a `wait` row, completed when
    /// the database is up.
    fn database_state(&mut self, ts: u64, d: &DatabaseState) -> Vec<Record> {
        let mut rec = StartRec {
            what: if d.clickhouse { "clickhouse" } else { "db" }.to_string(),
            name: d.name.clone(),
            ..Default::default()
        };
        // A ClickHouse database may share a Postgres one's name.
        let key = match d.clickhouse {
            true => format!("clickhouse:{}", d.name),
            false => d.name.clone(),
        };
        let open = match d.state {
            // One taken out of the app did not fail to start: a start it had
            // open ends as stopped, and one declared again under its name
            // starts afresh.
            _ if d.removed => {
                let Some(open) = self.databases.remove(&key) else {
                    return Vec::new();
                };
                rec.state = "stopped".to_string();
                rec.dur_ms = ts.saturating_sub(open.started);
                open
            }
            UnitState::Starting | UnitState::Building => {
                if self.databases.contains_key(&key) {
                    return Vec::new();
                }
                // A database starts when a service first connects, and the
                // connection doesn't say for which request. The oldest request
                // in flight to a service that uses it is the likeliest.
                let waiter = self
                    .open
                    .values_mut()
                    .filter(|r| d.services.contains(&r.service))
                    .min_by_key(|r| r.started)
                    .map(|r| {
                        let since = match r.waited_for.iter().find(|(db, _)| *db == d.name) {
                            Some((_, since)) => *since,
                            None => {
                                r.waited_for.push((d.name.clone(), ts));
                                ts
                            }
                        };
                        (r.inside.clone(), since)
                    });
                let n = self.startup_seq.entry(format!("db/{key}")).or_insert(0);
                *n += 1;
                let open = OpenDatabase {
                    entry: format!("db/{key}/{n}"),
                    waiter,
                    started: ts,
                };
                self.databases.insert(key.clone(), open.clone());
                rec.state = "starting".to_string();
                open
            }
            UnitState::Active | UnitState::Failed => {
                let Some(open) = self.databases.remove(&key) else {
                    return Vec::new();
                };
                rec.state = if d.state == UnitState::Active {
                    "ready"
                } else {
                    "failed"
                }
                .to_string();
                rec.dur_ms = match d.duration_ms {
                    0 => ts.saturating_sub(open.started),
                    given => given,
                };
                rec.detail.clone_from(&d.detail);
                open
            }
            _ => return Vec::new(),
        };

        let mut records = vec![Slot::head(open.entry).record(ts, Ev::Start(rec.clone()))];
        if let Some((slot, since)) = open.waiter {
            let dur_ms = match rec.starting() {
                true => 0,
                false => ts.saturating_sub(since),
            };
            records.push(slot.record(
                ts,
                Ev::Wait(StartRec {
                    dur_ms,
                    inferred: true,
                    ..rec
                }),
            ));
        }
        records
    }

    // ---- reloads and problems ---------------------------------------------

    fn reload(&mut self, ts: u64, r: &Reload) -> Record {
        let entry = format!("reload/{}", r.id);
        let ev = match &r.phase {
            ReloadPhase::Started { paths } => {
                self.reload = Some(entry.clone());
                Ev::ReloadStart {
                    paths: paths.clone(),
                }
            }
            ReloadPhase::Ended {
                affected,
                frontends,
                total,
                errors,
                frontends_changed,
            } => {
                self.reload = None;
                Ev::ReloadEnd {
                    affected: affected.clone(),
                    frontends: *frontends,
                    total: *total,
                    errors: *errors,
                    frontends_changed: *frontends_changed,
                }
            }
        };
        Slot::head(entry).record(ts, ev)
    }

    /// Where something a reload turned up goes: inside the reload while it is
    /// being applied, or in an entry of its own.
    fn reload_slot(&mut self, own: impl FnOnce(u32) -> String) -> Slot {
        match &self.reload {
            Some(entry) => Slot::head(entry.clone()).under(""),
            None => {
                self.seq += 1;
                Slot::head(own(self.seq))
            }
        }
    }

    fn diagnostic(&mut self, ts: u64, d: &Diagnostic) -> Record {
        let slot = self.reload_slot(|n| format!("diag/{n}"));
        slot.record(
            ts,
            Ev::Diagnostic {
                level: match d.severity {
                    Severity::Error => LogLevel::Error,
                    Severity::Warning => LogLevel::Warn,
                },
                summary: d.summary.clone(),
                rendered: d.rendered.clone(),
                fatal: d.fatal,
            },
        )
    }

    /// A policy report, when it says something: there are findings, or
    /// there were and there are none now. A run whose policies all hold, and
    /// always have, writes none.
    fn policy(&mut self, ts: u64, r: &PolicyReport) -> Option<Record> {
        let had = std::mem::replace(&mut self.policy_findings, !r.findings.is_empty());
        if r.findings.is_empty() && !had {
            return None;
        }
        let slot = self.reload_slot(|n| format!("policy/{n}"));
        Some(
            slot.record(
                ts,
                Ev::Policy {
                    policies: r.policies,
                    blocking: r.blocking() as u32,
                    findings: r
                        .findings
                        .iter()
                        .map(|f| PolicyRec {
                            kind: f.kind,
                            blocking: f.blocking,
                            policy: f.policy.clone(),
                            domain: f.domain.clone(),
                            subject: f.subject.clone(),
                            message: f.message.clone(),
                            file: f.file.clone(),
                            line: f.line,
                            label: f.label.clone(),
                            rendered: f.rendered.clone(),
                            related: f.related.clone(),
                        })
                        .collect(),
                },
            ),
        )
    }

    fn problem(&mut self, ts: u64, p: &Problem) -> Record {
        let id = p.id.clone();
        let slot = self.reload_slot(|_| format!("problem/{id}"));
        slot.record(
            ts,
            Ev::Problem {
                id: p.id.clone(),
                svc: p.unit.clone(),
                resource: p.resource.clone(),
                kind: p.kind,
                summary: p.summary.clone(),
                detail: p.detail.clone(),
                command: p.command.clone(),
                exit_code: p.exit_code,
                attempts: p.attempts,
                previous_build: p.previous_build,
            },
        )
    }
}

/// Where [`Correlator::place_line`] put a line.
enum Placed {
    Startup(Slot),
    Inferred(Slot),
    Background(Slot),
}

/// The startup identity of a supervised unit, without its type prefix.
fn unit_service(unit: &str) -> &str {
    unit.strip_prefix("frontend:")
        .or_else(|| unit.strip_prefix("worker:"))
        .unwrap_or(unit)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(ts_ms: u64, event: RunEvent) -> Stamped {
        Stamped { ts_ms, event }
    }

    fn start(id: u64, service: &str, span: &str, parent: &str) -> RunEvent {
        RunEvent::RequestStarted(RequestStart {
            id,
            source: ReqSource::Http,
            method: "POST".into(),
            path: format!("/{service}"),
            service: service.into(),
            trace_id: "4f2a91c0e7d3b118".into(),
            span_id: span.into(),
            parent_span_id: parent.into(),
        })
    }

    fn end(id: u64, status: u32) -> RunEvent {
        RunEvent::RequestEnded(RequestEnd {
            id,
            status,
            duration_ms: 10,
            held_ms: 0,
            error: status >= 400,
        })
    }

    fn log(service: &str, level: LogLevel, trace: &str, span: &str) -> RunEvent {
        RunEvent::Log(LogLine {
            service: service.into(),
            level,
            message: "hello".into(),
            fields: vec![],
            trace_id: trace.into(),
            span_id: span.into(),
            logger: String::new(),
        })
    }

    /// A report of one policy something breaks, or of none when `found` is
    /// false.
    fn policy_report(found: bool) -> RunEvent {
        RunEvent::PolicyReport(PolicyReport {
            findings: found
                .then(|| PolicyFinding { related: Vec::new(), label: String::new(),
                    kind: PolicyFindingKind::Violation,
                    blocking: true,
                    policy: "pci-writes".into(),
                    domain: String::new(),
                    subject: "resource_link:reports->postgres_database:ledger".into(),
                    message: "reports writes PCI data".into(),
                    rendered: "error[ENC0061]: policy violation in `pci-writes`: reports writes PCI data\n --> reports/api.ts:6:9".into(),
                    file: "reports/api.ts".into(),
                    line: 6,
                })
                .into_iter()
                .collect(),
            policies: 2,
        })
    }

    #[test]
    fn a_policy_report_is_recorded_when_it_says_something() {
        let mut c = Correlator::new();
        // Policies that all hold, and always have, say nothing.
        assert!(c.push(&at(0, policy_report(false))).is_empty());
        for ts in [1, 2] {
            let recs = c.push(&at(ts, policy_report(true)));
            assert_eq!(recs.len(), 1);
            let Ev::Policy {
                blocking,
                findings,
                policies,
            } = &recs[0].ev
            else {
                panic!("a policy record: {recs:#?}");
            };
            assert_eq!((*policies, *blocking, findings.len()), (2, 1, 1));
            assert_eq!(
                findings[0].subject,
                "resource_link:reports->postgres_database:ledger"
            );
        }
        // Once, when the findings go away.
        let recs = c.push(&at(3, policy_report(false)));
        assert!(
            matches!(&recs[..], [r] if matches!(&r.ev, Ev::Policy { findings, .. } if findings.is_empty()))
        );
        assert!(c.push(&at(4, policy_report(false))).is_empty());
    }

    fn state(name: &str, state: UnitState) -> RunEvent {
        RunEvent::ServiceState(ServiceState::new(name, UnitKind::Service, state))
    }

    /// `entry depth ev` for each record, which is what attribution decides.
    fn shape(records: &[Record]) -> Vec<String> {
        records
            .iter()
            .map(|r| {
                let json = serde_json::to_value(r).unwrap();
                format!("{} {} {}", r.entry, r.depth, json["ev"].as_str().unwrap())
            })
            .collect()
    }

    fn run(events: Vec<RunEvent>) -> Vec<Record> {
        let mut c = Correlator::new();
        events
            .into_iter()
            .enumerate()
            .flat_map(|(i, ev)| c.push(&at(1000 + i as u64, ev)))
            .collect()
    }

    #[test]
    fn a_call_and_its_logs_nest_under_the_request_that_made_it() {
        let records = run(vec![
            start(1, "orders", "aa", ""),
            log("orders", LogLevel::Info, "4f2a91c0e7d3b118", "aa"),
            start(2, "billing", "bb", "aa"),
            log("billing", LogLevel::Error, "4f2a91c0e7d3b118", "bb"),
            end(2, 402),
            end(1, 500),
        ]);
        assert_eq!(
            shape(&records),
            [
                "req/4f2a91c0 0 request.start",
                "req/4f2a91c0 1 log",
                "req/4f2a91c0 1 call.start",
                "req/4f2a91c0 2 log",
                "req/4f2a91c0 1 call.end",
                "req/4f2a91c0 0 request.end",
            ]
        );
    }

    #[test]
    fn a_call_from_a_span_nobody_saw_goes_under_its_traces_request_while_that_runs() {
        // The caller names a span its own tracer made; all we know is the trace.
        let records = run(vec![
            start(1, "orders", "aa", ""),
            start(2, "billing", "bb", "unseen"),
            end(2, 200),
            end(1, 200),
            // Once the request is over, the same trace id is a new arrival.
            start(3, "billing", "cc", "unseen"),
        ]);
        assert_eq!(
            shape(&records),
            [
                "req/4f2a91c0 0 request.start",
                "req/4f2a91c0 1 call.start",
                "req/4f2a91c0 1 call.end",
                "req/4f2a91c0 0 request.end",
                "req/4f2a91c0.2 0 request.start",
            ]
        );
    }

    #[test]
    fn a_line_under_a_services_own_span_goes_with_that_services_request() {
        // Each service logs under a span it made itself, inside the hop the
        // proxy gave it; only the trace id is one we know.
        let trace = "4f2a91c0e7d3b118";
        let records = run(vec![
            start(1, "orders", "aa", ""),
            start(2, "billing", "bb", "aa"),
            log("billing", LogLevel::Error, trace, "billings-own"),
            log("orders", LogLevel::Info, trace, "orders-own"),
            // A service the trace never called: the best that can be said is
            // that it belongs to the request.
            log("audit", LogLevel::Info, trace, "audits-own"),
        ]);
        assert_eq!(
            shape(&records)[2..],
            [
                "req/4f2a91c0 2 log",
                "req/4f2a91c0 1 log",
                "req/4f2a91c0 1 log",
            ]
        );
    }

    #[test]
    fn a_line_under_a_services_own_span_goes_with_its_call_in_flight_at_the_time() {
        // The trace calls `go` twice; the second call is the later one, but the
        // line was logged while only the first was in flight.
        let trace = "4f2a91c0e7d3b118";
        let mut c = Correlator::new();
        let mut records = Vec::new();
        for (ts, ev) in [
            (1000, start(1, "typescript", "aa", "")),
            (1005, start(2, "go", "bb", "aa")),
            (1006, start(3, "go", "cc", "aa")),
            (1008, end(3, 200)),
            (1100, log("go", LogLevel::Info, trace, "gos-own")),
            (1200, end(2, 200)),
            // Logged inside the second call, read only after both ended.
            (1007, log("go", LogLevel::Info, trace, "gos-own")),
        ] {
            records.extend(c.push(&at(ts, ev)));
        }
        let placed: Vec<(u32, &str)> = records
            .iter()
            .filter(|r| matches!(r.ev, Ev::Log(_)))
            .map(|r| (r.depth, r.parent.as_str()))
            .collect();
        assert_eq!(placed, [(2, "bb"), (2, "cc")]);
    }

    #[test]
    fn of_two_calls_begun_together_a_line_goes_with_the_one_still_running() {
        // Both held for the service's start; one is answered the moment it is
        // let through, in the millisecond the other logs.
        let trace = "4f2a91c0e7d3b118";
        let mut c = Correlator::new();
        let mut records = Vec::new();
        for (ts, ev) in [
            (1000, start(1, "typescript", "aa", "")),
            (1005, start(2, "go", "whoami", "aa")),
            (1005, start(3, "go", "greeting", "aa")),
            (2000, end(2, 200)),
            (2000, log("go", LogLevel::Info, trace, "gos-own")),
            (2200, end(3, 200)),
        ] {
            records.extend(c.push(&at(ts, ev)));
        }
        let log = records.iter().find(|r| matches!(r.ev, Ev::Log(_))).unwrap();
        assert_eq!(log.parent, "greeting");
    }

    #[test]
    fn a_line_that_arrives_after_its_request_ended_still_lands_under_it() {
        let records = run(vec![
            start(1, "orders", "aa", ""),
            end(1, 200),
            log("orders", LogLevel::Info, "4f2a91c0e7d3b118", "aa"),
        ]);
        assert_eq!(shape(&records)[2], "req/4f2a91c0 1 log");
    }

    #[test]
    fn an_untraced_line_goes_under_the_only_request_its_service_has_in_flight() {
        let records = run(vec![
            start(1, "orders", "aa", ""),
            log("orders", LogLevel::Info, "", ""),
        ]);
        assert_eq!(shape(&records)[1], "req/4f2a91c0 1 log");
        let Ev::Log(l) = &records[1].ev else {
            panic!("expected a log");
        };
        assert!(l.inferred);
    }

    fn raw(service: &str, line: &str) -> RunEvent {
        RunEvent::Output(OutputChunk {
            unit: service.into(),
            line: line.into(),
            is_stderr: false,
            build: false,
            notice: false,
        })
    }

    /// Where each output line went: `entry depth parent`.
    fn outputs(events: Vec<(u64, RunEvent)>) -> Vec<String> {
        let mut c = Correlator::new();
        events
            .into_iter()
            .flat_map(|(ts, ev)| c.push(&at(ts, ev)))
            .filter(|r| matches!(r.ev, Ev::Output(_)))
            .map(|r| format!("{} {} {}", r.entry, r.depth, r.parent))
            .collect()
    }

    #[test]
    fn an_untraced_line_stays_flat_when_two_calls_of_its_service_were_in_flight_when_it_was_written()
     {
        // Written while both calls ran; read once one of them had ended.
        let placed = outputs(vec![
            (1000, start(1, "typescript", "aa", "")),
            (1005, start(2, "python", "bb", "aa")),
            (1005, start(3, "python", "cc", "aa")),
            (1010, end(3, 200)),
            (1010, raw("python", "starting FastAPI on 127.0.0.1 49971")),
        ]);
        assert_eq!(placed, ["bg/python/1 0 "]);
    }

    #[test]
    fn an_untraced_line_written_before_the_request_began_is_not_the_requests() {
        let placed = outputs(vec![
            (1000, start(1, "python", "aa", "")),
            (990, raw("python", "starting FastAPI on 127.0.0.1 49971")),
        ]);
        assert_eq!(placed, ["bg/python/1 0 "]);
    }

    #[test]
    fn an_untraced_line_read_after_its_call_ended_still_lands_under_it() {
        let placed = outputs(vec![
            (1000, start(1, "typescript", "aa", "")),
            (1005, start(2, "python", "bb", "aa")),
            (1005, start(3, "python", "cc", "aa")),
            (1010, end(3, 200)),
            (1400, end(2, 200)),
            (1400, raw("python", "GET / HTTP/1.1 200 OK")),
        ]);
        assert_eq!(placed, ["req/4f2a91c0 2 bb"]);
    }

    #[test]
    fn an_untraced_line_stays_flat_when_the_guess_would_be_ambiguous() {
        let mut second = start(2, "orders", "bb", "");
        if let RunEvent::RequestStarted(r) = &mut second {
            r.trace_id = "9c01d2aa00000000".into();
        }
        let records = run(vec![
            start(1, "orders", "aa", ""),
            second,
            log("orders", LogLevel::Info, "", ""),
            log("orders", LogLevel::Info, "", ""),
            log("users", LogLevel::Info, "", ""),
            log("orders", LogLevel::Info, "", ""),
        ]);
        // Two lines in a row from one service are one stretch; another
        // service's line breaks it.
        assert_eq!(
            shape(&records)[2..],
            [
                "bg/orders/1 0 log",
                "bg/orders/1 0 log",
                "bg/users/2 0 log",
                "bg/orders/3 0 log",
            ]
        );
    }

    #[test]
    fn a_pubsub_delivery_is_its_own_entry_even_inside_the_publishers_trace() {
        let mut delivery = start(2, "email", "bb", "aa");
        if let RunEvent::RequestStarted(r) = &mut delivery {
            r.source = ReqSource::PubSub;
        }
        let records = run(vec![start(1, "orders", "aa", ""), delivery]);
        assert_eq!(
            shape(&records),
            [
                "req/4f2a91c0 0 request.start",
                "req/4f2a91c0.2 0 request.start"
            ]
        );
    }

    #[test]
    fn a_startup_folds_its_output_and_keeps_its_warnings_visible() {
        let mut c = Correlator::new();
        let mut records = Vec::new();
        let build_line = RunEvent::Output(OutputChunk {
            unit: "billing".into(),
            line: "Compiling billing".into(),
            is_stderr: true,
            build: true,
            notice: false,
        });
        for (ts, ev) in [
            (1000, state("billing", UnitState::Building)),
            (1100, build_line),
            (2200, state("billing", UnitState::Starting)),
            (2300, log("billing", LogLevel::Info, "", "")),
            (2400, log("billing", LogLevel::Warn, "", "")),
            (2600, state("billing", UnitState::Active)),
            (2700, log("billing", LogLevel::Info, "", "")),
        ] {
            records.extend(c.push(&at(ts, ev)));
        }
        assert_eq!(
            shape(&records),
            [
                "startup/billing/1 0 startup.start",
                "startup/billing/1 1 output",
                "startup/billing/1 1 log",
                "startup/billing/1 1 log",
                "startup/billing/1 0 startup.end",
                // Once it is up, its lines are no longer startup output.
                "bg/billing/1 0 log",
            ]
        );
        let folded: Vec<bool> = records[1..4].iter().map(Record::folded).collect();
        assert_eq!(folded, [true, true, false]);
        assert_eq!(
            records[4].ev,
            Ev::StartupEnd {
                svc: "billing".into(),
                end: StartupEnd {
                    ok: true,
                    stopped: false,
                    build_ms: Some(1200),
                    dur_ms: 1600,
                    // The warning stayed visible, so it isn't counted.
                    lines: 2,
                    port: None,
                },
            }
        );
    }

    #[test]
    fn worker_build_output_belongs_to_its_startup() {
        let output = |worker| {
            RunEvent::Output(OutputChunk {
                unit: format!("worker:{worker}"),
                line: "Compiling worker".into(),
                is_stderr: true,
                build: true,
                notice: false,
            })
        };
        let records = run(vec![
            state("telemetry.first", UnitState::Building),
            state("telemetry.second", UnitState::Building),
            output("telemetry.first"),
            output("telemetry.second"),
            state("telemetry.first", UnitState::Starting),
            state("telemetry.second", UnitState::Starting),
            state("telemetry.first", UnitState::Active),
            state("telemetry.second", UnitState::Active),
        ]);
        assert_eq!(records.len(), 6);
        assert_ne!(records[0].entry, records[1].entry);
        for (head, worker) in [(0, "telemetry.first"), (1, "telemetry.second")] {
            assert!(
                records[head]
                    .entry
                    .starts_with(&format!("startup/{worker}/"))
            );
            let record = &records[head + 2];
            assert_eq!(record.entry, records[head].entry);
            assert_eq!(record.depth, 1);
            assert!(record.folded());
            let Ev::Output(output) = &record.ev else {
                panic!("expected worker build output");
            };
            assert_eq!(output.svc, worker);
            assert!(matches!(&records[head + 4].ev, Ev::StartupEnd { end, .. } if end.lines == 1));
        }
    }

    #[test]
    fn a_rebuild_that_fails_ends_its_startup_as_failed_though_the_service_is_up() {
        let rebuild = |state, previous_build| {
            RunEvent::ServiceState(ServiceState {
                previous_build,
                ..ServiceState::new("email", UnitKind::Service, state)
            })
        };
        let records = run(vec![
            rebuild(UnitState::Building, true),
            // The service is active — on the build from before.
            rebuild(UnitState::Active, true),
        ]);
        let Ev::StartupEnd { end, .. } = &records[1].ev else {
            panic!("expected the startup to end");
        };
        assert!(!end.ok);
    }

    #[test]
    fn a_startup_the_daemon_stopped_did_not_fail() {
        let records = run(vec![
            state("billing", UnitState::Starting),
            RunEvent::ServiceState(ServiceState {
                stopped: true,
                ..ServiceState::new("billing", UnitKind::Service, UnitState::Inactive)
            }),
        ]);
        let Ev::StartupEnd { end, .. } = &records[1].ev else {
            panic!("expected the startup to end");
        };
        assert!(!end.ok);
        assert!(end.stopped);
        assert_eq!(records[1].level(), crate::Level::Info);
    }

    #[test]
    fn a_service_taken_out_of_the_app_as_it_starts_did_not_fail_to_start() {
        let records = run(vec![
            state("billing", UnitState::Starting),
            RunEvent::ServiceState(ServiceState {
                removed: true,
                ..ServiceState::new("billing", UnitKind::Service, UnitState::Inactive)
            }),
            state("billing", UnitState::Starting),
        ]);
        assert_eq!(
            shape(&records),
            [
                "startup/billing/1 0 startup.start",
                "startup/billing/1 0 startup.end",
                "startup/billing/2 0 startup.start"
            ]
        );
        let Ev::StartupEnd { end, .. } = &records[1].ev else {
            panic!("{:?}", records[1].ev);
        };
        assert!(!end.ok && end.stopped, "{end:?}");
    }

    #[test]
    fn a_start_made_for_a_held_request_sits_under_that_request() {
        let mut starting = ServiceState::new("billing", UnitKind::Service, UnitState::Starting);
        starting.cause = Some(Cause {
            request_id: Some(1),
            text: String::new(),
        });
        let records = run(vec![
            start(1, "billing", "aa", ""),
            RunEvent::ServiceState(starting),
            log("billing", LogLevel::Info, "", ""),
            state("billing", UnitState::Active),
            end(1, 201),
        ]);
        assert_eq!(
            shape(&records),
            [
                "req/4f2a91c0 0 request.start",
                "req/4f2a91c0 1 startup.start",
                "req/4f2a91c0 2 log",
                "req/4f2a91c0 1 startup.end",
                "req/4f2a91c0 0 request.end",
            ]
        );
    }

    #[test]
    fn a_database_start_is_its_own_entry_and_the_oldest_request_that_could_have_caused_it_waits() {
        let db = |state, detail: &str| {
            RunEvent::DatabaseState(DatabaseState {
                removed: false,
                name: "orders".into(),
                state,
                services: vec!["orders".into()],
                detail: detail.into(),
                duration_ms: 0,
                pending_migrations: Vec::new(),
                clickhouse: false,
            })
        };
        let mut c = Correlator::new();
        let mut records = Vec::new();
        for (ts, ev) in [
            (1000, start(1, "orders", "aa", "")),
            (1010, db(UnitState::Starting, "")),
            (1200, db(UnitState::Active, "created")),
        ] {
            records.extend(c.push(&at(ts, ev)));
        }
        assert_eq!(
            shape(&records)[1..],
            [
                "db/orders/1 0 start",
                "req/4f2a91c0 1 wait",
                "db/orders/1 0 start",
                "req/4f2a91c0 1 wait",
            ]
        );
        let ready = StartRec {
            what: "db".into(),
            name: "orders".into(),
            state: "ready".into(),
            dur_ms: 190,
            detail: "created".into(),
            inferred: false,
        };
        assert_eq!(records[3].ev, Ev::Start(ready.clone()));
        assert_eq!(
            records[4].ev,
            Ev::Wait(StartRec {
                inferred: true,
                ..ready
            })
        );
    }

    #[test]
    fn a_database_taken_out_of_the_app_as_it_starts_starts_afresh_if_it_returns() {
        let db = |state, removed| {
            RunEvent::DatabaseState(DatabaseState {
                removed,
                name: "orders".into(),
                state,
                services: vec!["orders".into()],
                detail: String::new(),
                duration_ms: 0,
                pending_migrations: Vec::new(),
                clickhouse: false,
            })
        };
        let records = run(vec![
            db(UnitState::Starting, false),
            db(UnitState::Inactive, true),
            db(UnitState::Starting, false),
        ]);
        assert_eq!(
            shape(&records),
            [
                "db/orders/1 0 start",
                "db/orders/1 0 start",
                "db/orders/2 0 start"
            ]
        );
        let Ev::Start(ended) = &records[1].ev else {
            panic!("{:?}", records[1].ev);
        };
        assert_eq!(ended.state, "stopped");
    }

    #[test]
    fn what_a_reload_turns_up_goes_inside_it() {
        let diagnostic = || {
            RunEvent::Diagnostic(Diagnostic {
                severity: Severity::Error,
                summary: "unknown topic".into(),
                rendered: String::new(),
                fatal: false,
            })
        };
        let reload = |phase| RunEvent::Reload(Reload { id: 3, phase });
        let records = run(vec![
            reload(ReloadPhase::Started {
                paths: vec!["email/subscriptions.py".into()],
            }),
            diagnostic(),
            reload(ReloadPhase::Ended {
                affected: vec![],
                frontends: 0,
                total: 4,
                errors: 1,
                frontends_changed: false,
            }),
            diagnostic(),
        ]);
        assert_eq!(
            shape(&records),
            [
                "reload/3 0 reload.start",
                "reload/3 1 diagnostic",
                "reload/3 0 reload.end",
                "diag/1 0 diagnostic",
            ]
        );
    }

    #[test]
    fn the_runs_own_stdout_is_quiet_narration_and_its_stderr_is_not() {
        let line = |is_stderr, notice| {
            RunEvent::Output(OutputChunk {
                unit: String::new(),
                line: "proxy listening".into(),
                is_stderr,
                build: false,
                notice,
            })
        };
        let records = run(vec![
            line(false, false),
            line(true, false),
            line(false, true),
        ]);
        let levels: Vec<LogLevel> = records.iter().map(Record::level).collect();
        assert_eq!(levels, [LogLevel::Trace, LogLevel::Warn, LogLevel::Info]);
        assert!(records.iter().all(|r| r.entry == "run"));
    }

    #[test]
    fn an_end_without_its_start_is_dropped() {
        assert!(run(vec![end(7, 200)]).is_empty());
    }
}
