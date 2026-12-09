//! Records: run events once they have been attributed to an entry.
//!
//! A [`Record`] is one line of `encore run --json`. It says when something
//! happened (`ts`), which entry it belongs to (`entry`), how deep in that
//! entry's tree it sits (`depth`), and what it was (`ev` and that event's own
//! fields). `jq 'select(.entry == "req/4f2a91c0")'` pulls one request out whole.
//!
//! An **entry** is a request and everything it caused, one service's startup,
//! one reload, or a stretch of lines nothing in particular caused. (Not a
//! *unit*: that is procmgr's word for a process.)

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub use crate::event::LogLevel as Level;
use crate::event::{PolicyFindingKind, ProblemKind, ReqSource, UnitKind};

/// One attributed event: a line of the NDJSON stream.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Record {
    /// When it happened, in milliseconds since the Unix epoch. Spelled as
    /// RFC 3339 on the wire.
    #[serde(with = "crate::time::rfc3339")]
    pub ts: u64,
    /// The entry this belongs to, e.g. `req/4f2a91c0`.
    pub entry: String,
    /// Depth in the entry's tree: 0 for the entry's own start and end, 1 for
    /// what happened directly inside it, and so on.
    pub depth: u32,
    /// The [key](Record::key) of the row this one sits under, when that is
    /// not the entry's own start: a call's span, or `startup/<svc>`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub parent: String,
    /// Set on the first record of a block that picks an entry back up after
    /// other entries were written in between.
    #[serde(default, skip_serializing_if = "is_false")]
    pub continued: bool,
    #[serde(flatten)]
    pub ev: Ev,
}

/// What a [`Record`] reports.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "ev")]
pub enum Ev {
    #[serde(rename = "run.start")]
    RunStart {
        app: String,
        namespace: String,
        watch: bool,
    },
    #[serde(rename = "gateway")]
    Gateway {
        name: String,
        url: String,
        #[serde(default, skip_serializing_if = "is_false")]
        default: bool,
    },
    /// Where the dev dashboard shows the app.
    #[serde(rename = "dashboard")]
    Dashboard { url: String },
    /// A database of the app on a server of its own, which the run reaches
    /// there.
    #[serde(rename = "database.external")]
    ExternalDatabase {
        name: String,
        server: String,
        by: String,
    },
    /// A topic of the app on an NSQ Encore doesn't run, which the run reaches
    /// there.
    #[serde(rename = "topic.external")]
    ExternalTopic {
        name: String,
        broker: String,
        by: String,
    },
    #[serde(rename = "run.exit")]
    RunExit { code: i32 },

    #[serde(rename = "request.start")]
    RequestStart(ReqStart),
    #[serde(rename = "request.end")]
    RequestEnd(ReqEnd),
    /// A request with nothing inside it, start and end in one line.
    #[serde(rename = "request")]
    Request {
        #[serde(flatten)]
        start: ReqStart,
        #[serde(flatten)]
        end: ReqEnd,
    },
    /// A request made by another request of the same run.
    #[serde(rename = "call.start")]
    CallStart(ReqStart),
    #[serde(rename = "call.end")]
    CallEnd {
        /// The span of the `call.start` this ends.
        span: String,
        #[serde(flatten)]
        end: ReqEnd,
    },

    #[serde(rename = "log")]
    Log(LogRec),
    #[serde(rename = "output")]
    Output(OutputRec),

    #[serde(rename = "startup.start")]
    StartupStart(StartupStart),
    #[serde(rename = "startup.end")]
    StartupEnd {
        svc: String,
        #[serde(flatten)]
        end: StartupEnd,
    },
    /// A startup with nothing worth showing inside it, in one line.
    #[serde(rename = "startup")]
    Startup {
        #[serde(flatten)]
        start: StartupStart,
        #[serde(flatten)]
        end: StartupEnd,
    },
    /// A piece of infrastructure starting on first use: an entry of its own.
    #[serde(rename = "start")]
    Start(StartRec),
    /// A request held up by a piece of infrastructure starting: the same
    /// fields as the `start` it waits for.
    #[serde(rename = "wait")]
    Wait(StartRec),

    #[serde(rename = "reload.start")]
    ReloadStart { paths: Vec<String> },
    #[serde(rename = "reload.end")]
    ReloadEnd {
        /// The running services and frontends it left stale.
        affected: Vec<String>,
        /// How many of `affected` are frontends.
        #[serde(default, skip_serializing_if = "is_zero_u32")]
        frontends: u32,
        total: u32,
        errors: u32,
        /// Whether it added or removed a frontend, which a rebuild applies.
        #[serde(default, skip_serializing_if = "is_false")]
        frontends_changed: bool,
    },

    #[serde(rename = "diagnostic")]
    Diagnostic {
        level: Level,
        summary: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        rendered: String,
        #[serde(default, skip_serializing_if = "is_false")]
        fatal: bool,
    },
    #[serde(rename = "problem")]
    Problem {
        id: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        svc: String,
        /// What it concerns when that is not a service: `database orders`.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        resource: String,
        kind: ProblemKind,
        summary: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        detail: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        command: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        #[serde(default, skip_serializing_if = "is_zero_u32")]
        attempts: u32,
        #[serde(default, skip_serializing_if = "is_false")]
        previous_build: bool,
    },
    #[serde(rename = "problem.resolved")]
    ProblemResolved { id: String },
    /// What the app's policies make of it, as its latest parse found: the
    /// whole report, replacing the last. Written when there are findings,
    /// and once when a report clears them, with none.
    #[serde(rename = "policy")]
    Policy {
        /// How many policies the app declares that can be read.
        policies: u32,
        /// How many findings would stop a deploy.
        blocking: u32,
        findings: Vec<PolicyRec>,
    },

    /// The run talking about itself.
    #[serde(rename = "note")]
    Note { level: Level, text: String },
    /// The entry is still going, and the stream is moving on to others rather
    /// than wait for it. What follows for this entry comes later, `continued`.
    #[serde(rename = "still_running")]
    StillRunning { after_ms: u64 },
}

/// One finding of a [`Ev::Policy`] report.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PolicyRec {
    pub kind: PolicyFindingKind,
    /// Would stop a deploy: a policy that can't be read, or a broken `deny`
    /// policy.
    #[serde(default, skip_serializing_if = "is_false")]
    pub blocking: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub policy: String,
    /// The policy's domain: empty for the app's own.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub domain: String,
    /// What breaks it, as `encore policy eval --subject` takes it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub subject: String,
    pub message: String,
    /// Relative to the app root.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub file: String,
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub line: u32,
    /// What `file`:`line` shows: the use in code that decided it, or where
    /// the deciding value is set.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub rendered: String,
    /// Why a subject breaks the policy, and where in the code.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub related: Vec<crate::event::PolicyRelated>,
}

/// A request entering a service.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ReqStart {
    /// The HTTP method; empty for a pubsub delivery or cron run.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub method: String,
    /// The path, or the topic or schedule.
    pub path: String,
    pub svc: String,
    #[serde(default, skip_serializing_if = "is_http")]
    pub source: ReqSource,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub trace: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub span: String,
}

impl ReqStart {
    /// What goes in the method column: `POST`, or `PUBSUB` / `CRON`.
    pub fn tag(&self) -> &str {
        match self.source {
            ReqSource::Http if !self.method.is_empty() => &self.method,
            other => other.tag(),
        }
    }
}

/// A request completing.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ReqEnd {
    /// The HTTP status, or 0 if no response was written.
    pub status: u32,
    pub dur_ms: u64,
    /// How much of `dur_ms` was spent waiting for the service to start.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub held_ms: u64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub error: bool,
}

impl ReqEnd {
    /// The level a request with this outcome reads at.
    pub fn level(&self) -> Level {
        match self.status {
            // No response at all is a failure whatever else was reported.
            0 => Level::Error,
            _ if self.error && self.status < 400 => Level::Error,
            s if s >= 500 => Level::Error,
            s if s >= 400 => Level::Warn,
            _ => Level::Info,
        }
    }
}

/// A structured log line.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LogRec {
    pub svc: String,
    pub level: Level,
    pub msg: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fields: BTreeMap<String, String>,
    /// The trace the line was logged in (hex), or empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub trace: String,
    /// The logger that wrote it, or empty.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub logger: String,
    /// The line carried no trace id; it sits under this request because that
    /// was the only one of its service running when the line was written.
    #[serde(default, skip_serializing_if = "is_false")]
    pub inferred: bool,
    /// Part of a startup's routine output: counted, and shown only on request.
    #[serde(default, skip_serializing_if = "is_false")]
    pub folded: bool,
}

/// A line of raw output.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OutputRec {
    /// The unit that wrote it.
    pub svc: String,
    pub line: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub stderr: bool,
    /// Written by the unit's build step.
    #[serde(default, skip_serializing_if = "is_false")]
    pub build: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub inferred: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub folded: bool,
}

/// A service or frontend beginning to start.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StartupStart {
    pub svc: String,
    #[serde(default, skip_serializing_if = "is_service")]
    pub kind: UnitKind,
    /// Why it is starting, in words, when something in particular asked.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cause: String,
}

/// A startup finishing, one way or the other.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StartupEnd {
    pub ok: bool,
    /// It did not come up because the daemon stopped it on its way: asked
    /// to, or to replace it. Nothing went wrong.
    #[serde(default, skip_serializing_if = "is_false")]
    pub stopped: bool,
    /// How long the build step took, if there was one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_ms: Option<u64>,
    /// Start to finish, build included.
    pub dur_ms: u64,
    /// How many folded lines the startup wrote.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub lines: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
}

/// A piece of infrastructure starting on first use, or a request waiting for it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StartRec {
    /// What kind of thing: `db`.
    pub what: String,
    pub name: String,
    /// `starting`, `ready` or `failed` — or `stopped`: taken out of the app as
    /// it started.
    pub state: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub dur_ms: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
    /// Nothing said which request waited for this; the wait is under the
    /// likeliest.
    #[serde(default, skip_serializing_if = "is_false")]
    pub inferred: bool,
}

impl StartRec {
    /// Whether this is the start rather than how it turned out.
    pub fn starting(&self) -> bool {
        self.state == "starting"
    }

    /// The thing, as a start's line names it: `postgres db`.
    pub fn label(&self) -> &str {
        match self.what.as_str() {
            "db" => "postgres db",
            "clickhouse" => "clickhouse db",
            what => what,
        }
    }

    /// The thing, in words: `postgres database`.
    pub fn noun(&self) -> &str {
        match self.what.as_str() {
            "db" => "postgres database",
            "clickhouse" => "clickhouse database",
            what => what,
        }
    }
}

impl Record {
    /// Whether this record begins an entry that stays open until a matching end.
    pub fn opens_entry(&self) -> bool {
        self.depth == 0
            && matches!(
                self.ev,
                Ev::RequestStart(_) | Ev::StartupStart(_) | Ev::ReloadStart { .. }
            )
            || self.depth == 0 && matches!(&self.ev, Ev::Start(s) if s.starting())
    }

    /// Whether this record ends its entry.
    pub fn closes_entry(&self) -> bool {
        self.depth == 0
            && matches!(
                self.ev,
                Ev::RequestEnd(_)
                    | Ev::Request { .. }
                    | Ev::StartupEnd { .. }
                    | Ev::Startup { .. }
                    | Ev::ReloadEnd { .. }
            )
            || self.depth == 0 && matches!(&self.ev, Ev::Start(s) if !s.starting())
    }

    /// What names this record's row to the records under it, if they can be:
    /// a call's span, or `startup/<svc>` for a startup inside an entry.
    pub fn key(&self) -> Option<String> {
        match &self.ev {
            Ev::CallStart(start) if !start.span.is_empty() => Some(start.span.clone()),
            Ev::StartupStart(start) => Some(startup_key(&start.svc)),
            _ => None,
        }
    }

    /// Whether this is routine startup output, hidden unless asked for.
    pub fn folded(&self) -> bool {
        match &self.ev {
            Ev::Log(l) => l.folded,
            Ev::Output(o) => o.folded,
            _ => false,
        }
    }

    /// Whether this is the end of a reload that changed nothing running: it
    /// parsed, left no running service or frontend stale, and added or
    /// removed no frontend. Not worth telling, unless something under it is.
    pub fn reload_without_effect(&self) -> bool {
        matches!(
            &self.ev,
            Ev::ReloadEnd { affected, errors: 0, frontends_changed: false, .. }
                if affected.is_empty()
        )
    }

    /// The level this record reads at, for filtering.
    pub fn level(&self) -> Level {
        match &self.ev {
            Ev::Log(l) => l.level,
            Ev::Note { level, .. } | Ev::Diagnostic { level, .. } => *level,
            Ev::RequestEnd(end) | Ev::Request { end, .. } | Ev::CallEnd { end, .. } => end.level(),
            Ev::StartupEnd { end, .. } | Ev::Startup { end, .. } if !end.ok && !end.stopped => {
                Level::Error
            }
            Ev::ReloadEnd { errors, .. } if *errors > 0 => Level::Error,
            Ev::Problem { .. } => Level::Error,
            Ev::Start(s) | Ev::Wait(s) if s.state == "failed" => Level::Error,
            Ev::StillRunning { .. } => Level::Warn,
            // A policy finding is a warning, even one that would stop a
            // deploy: it never stops the run.
            Ev::Policy { findings, .. } if !findings.is_empty() => Level::Warn,
            _ => Level::Info,
        }
    }

    /// The service this record is about, if it is about one.
    pub fn service(&self) -> Option<&str> {
        match &self.ev {
            Ev::RequestStart(s) | Ev::CallStart(s) | Ev::Request { start: s, .. } => Some(&s.svc),
            Ev::Log(l) => Some(&l.svc),
            Ev::Output(o) if !o.svc.is_empty() => Some(&o.svc),
            Ev::StartupStart(s) | Ev::Startup { start: s, .. } => Some(&s.svc),
            Ev::StartupEnd { svc, .. } => Some(svc),
            Ev::Problem { svc, .. } if !svc.is_empty() => Some(svc),
            _ => None,
        }
    }

    /// The record as one line of NDJSON (no trailing newline).
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("a record always serializes")
    }

    /// Reads a record back from one line of NDJSON.
    pub fn from_json(line: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(line)
    }
}

/// The [key](Record::key) of `svc`'s startup row.
pub fn startup_key(svc: &str) -> String {
    format!("startup/{svc}")
}

fn is_false(v: &bool) -> bool {
    !*v
}

fn is_zero(v: &u64) -> bool {
    *v == 0
}

/// What a reload that added or removed a frontend, and left nothing running
/// stale, says it came to: applied at once by a run that follows changes, at
/// the next rebuild by one that does not.
pub fn frontends_added(following: bool) -> &'static str {
    match following {
        true => "applying the frontends added or removed",
        false => "frontends added or removed: applied on the next rebuild",
    }
}

/// What a reload left stale, counted: "1 of 4 services", "2 frontends",
/// "1 of 4 services, 1 frontend" — `affected` names them all, `frontends`
/// of them frontends, of an app with `total` services.
pub fn stale_counts(affected: usize, frontends: u32, total: u32) -> String {
    let frontends = frontends as usize;
    let services = affected.saturating_sub(frontends);
    let mut counts = Vec::new();
    if services > 0 || frontends == 0 {
        counts.push(format!("{services} of {total} services"));
    }
    match frontends {
        0 => {}
        1 => counts.push("1 frontend".to_string()),
        n => counts.push(format!("{n} frontends")),
    }
    counts.join(", ")
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

fn is_http(v: &ReqSource) -> bool {
    *v == ReqSource::Http
}

fn is_service(v: &UnitKind) -> bool {
    *v == UnitKind::Service
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reload_counts_the_services_and_frontends_it_left_stale() {
        assert_eq!(stale_counts(1, 0, 4), "1 of 4 services");
        assert_eq!(stale_counts(2, 1, 4), "1 of 4 services, 1 frontend");
        assert_eq!(stale_counts(2, 2, 4), "2 frontends");
    }

    const TS: u64 = 1_790_769_871_204;

    fn round_trip(rec: &Record) -> Record {
        Record::from_json(&rec.to_json()).unwrap()
    }

    #[test]
    fn a_policy_report_is_one_line_an_agent_can_read() {
        let rec = Record {
            ts: TS,
            entry: "policy/1".into(),
            depth: 0,
            continued: false,
            parent: String::new(),
            ev: Ev::Policy {
                policies: 2,
                blocking: 1,
                findings: vec![PolicyRec {
                    related: Vec::new(),
                    label: String::new(),
                    kind: PolicyFindingKind::Violation,
                    blocking: true,
                    policy: "pci-writes".into(),
                    domain: String::new(),
                    subject: "resource_link:reports->postgres_database:ledger".into(),
                    message: "reports writes PCI data".into(),
                    file: "reports/api.ts".into(),
                    line: 6,
                    rendered: String::new(),
                }],
            },
        };
        let json = rec.to_json();
        assert!(
            json.contains(
                r#""ev":"policy","policies":2,"blocking":1,"findings":[{"kind":"violation","blocking":true,"policy":"pci-writes","subject":"resource_link:reports->postgres_database:ledger","message":"reports writes PCI data","file":"reports/api.ts","line":6}]"#
            ),
            "{json}"
        );
        assert_eq!(round_trip(&rec), rec);
        assert_eq!(rec.level(), Level::Warn);
    }

    #[test]
    fn a_leaf_request_is_one_flat_line() {
        let rec = Record {
            ts: TS,
            entry: "req/9c01d2aa".into(),
            depth: 0,
            continued: false,
            parent: String::new(),
            ev: Ev::Request {
                start: ReqStart {
                    method: "GET".into(),
                    path: "/orders/1122".into(),
                    svc: "orders".into(),
                    ..Default::default()
                },
                end: ReqEnd {
                    status: 404,
                    dur_ms: 4,
                    held_ms: 62,
                    error: true,
                },
            },
        };
        // In local time.
        assert_eq!(
            rec.to_json(),
            format!(
                r#"{{"ts":"{}","entry":"req/9c01d2aa","depth":0,"ev":"request","method":"GET","path":"/orders/1122","svc":"orders","status":404,"dur_ms":4,"held_ms":62,"error":true}}"#,
                crate::time::to_rfc3339(TS)
            )
        );
        assert_eq!(round_trip(&rec), rec);
        assert!(rec.closes_entry());
        assert_eq!(rec.level(), Level::Warn);
    }

    #[test]
    fn every_kind_of_record_round_trips() {
        let evs = vec![
            Ev::RunStart {
                app: "myapp".into(),
                namespace: "default".into(),
                watch: true,
            },
            Ev::Gateway {
                name: "api".into(),
                url: "http://localhost:4000".into(),
                default: true,
            },
            Ev::Dashboard {
                url: "http://127.0.0.1:9400/myapp".into(),
            },
            Ev::RequestStart(ReqStart {
                path: "order-created".into(),
                svc: "email".into(),
                source: ReqSource::PubSub,
                trace: "4f2a91c0e7d3b118".into(),
                span: "b17e".into(),
                ..Default::default()
            }),
            Ev::CallEnd {
                span: "b17e".into(),
                end: ReqEnd {
                    status: 402,
                    dur_ms: 71,
                    ..Default::default()
                },
            },
            Ev::Log(LogRec {
                svc: "orders".into(),
                level: Level::Error,
                msg: "charge failed".into(),
                fields: BTreeMap::from([("err".to_string(), "billing: 402".to_string())]),
                trace: String::new(),
                logger: String::new(),
                inferred: true,
                folded: false,
            }),
            Ev::Output(OutputRec {
                svc: "billing".into(),
                line: "Compiling billing v0.1.0".into(),
                stderr: true,
                build: true,
                inferred: false,
                folded: true,
            }),
            Ev::Startup {
                start: StartupStart {
                    svc: "web".into(),
                    kind: UnitKind::Frontend,
                    cause: String::new(),
                },
                end: StartupEnd {
                    ok: true,
                    stopped: false,
                    build_ms: Some(1210),
                    dur_ms: 1620,
                    lines: 4,
                    port: Some(4103),
                },
            },
            Ev::Start(StartRec {
                what: "db".into(),
                name: "orders".into(),
                state: "ready".into(),
                dur_ms: 190,
                detail: "created".into(),
                inferred: true,
            }),
            Ev::ReloadEnd {
                affected: vec!["email".into()],
                frontends: 0,
                total: 4,
                errors: 1,
                frontends_changed: false,
            },
            Ev::Problem {
                id: "build/email".into(),
                svc: "email".into(),
                resource: String::new(),
                kind: ProblemKind::Build,
                summary: "build failed".into(),
                detail: String::new(),
                command: "uv sync".into(),
                exit_code: Some(1),
                attempts: 3,
                previous_build: true,
            },
            Ev::StillRunning { after_ms: 1000 },
        ];
        for ev in evs {
            let rec = Record {
                ts: TS,
                entry: "e".into(),
                depth: 1,
                continued: true,
                parent: String::new(),
                ev,
            };
            assert_eq!(round_trip(&rec), rec, "{}", rec.to_json());
        }
    }

    #[test]
    fn the_method_column_names_the_trigger_when_there_is_no_method() {
        let http = ReqStart {
            method: "POST".into(),
            ..Default::default()
        };
        assert_eq!(http.tag(), "POST");
        let cron = ReqStart {
            source: ReqSource::Cron,
            ..Default::default()
        };
        assert_eq!(cron.tag(), "CRON");
    }
}
