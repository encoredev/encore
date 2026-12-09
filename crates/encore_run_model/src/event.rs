//! The event model of a run.
//!
//! [`RunEvent`] is the Rust mirror of the daemon's `RunMessage` proto: the flat,
//! arrival-ordered stream of everything a run reports. The daemon produces
//! these; a demo source can produce them too, which keeps every consumer
//! testable without a live run.
//!
//! Trace data is optional throughout. A request has a trace and span id when the
//! proxy allocated one, a log line has them when the SDK had a request in hand,
//! and everything downstream copes with their absence.

use serde::{Deserialize, Serialize};

/// A [`RunEvent`] and when the daemon observed it, in milliseconds since the
/// Unix epoch.
#[derive(Clone, Debug)]
pub struct Stamped {
    pub ts_ms: u64,
    pub event: RunEvent,
}

/// A single message on the run event stream.
#[derive(Clone, Debug)]
pub enum RunEvent {
    /// The run has started; carries the app identity.
    Started(RunInfo),
    /// The app's gateways came up; carries each one's URL. Arrives after the
    /// first parse, since a gateway's config is part of the app.
    Gateways(Gateways),
    /// A service or frontend changed lifecycle state.
    ServiceState(ServiceState),
    /// An infrastructure resource changed state.
    InfraState(InfraState),
    /// One database of the SQL cluster changed state. Databases start on first
    /// use, each on its own.
    DatabaseState(DatabaseState),
    /// A sample of what each running unit is costing the machine.
    Stats(Vec<UnitStats>),
    /// A request entered a service (proxy spine or pubsub spine).
    RequestStarted(RequestStart),
    /// A request completed — proxy-observed status + latency.
    RequestEnded(RequestEnd),
    /// An Encore log record, as the daemon's log collector read it.
    Log(LogLine),
    /// Raw output that isn't Encore-structured (console.log, library stderr).
    Output(OutputChunk),
    /// A compile/parse diagnostic.
    Diagnostic(Diagnostic),
    /// A batch of file changes started or finished being applied.
    Reload(Reload),
    /// Something is wrong and stays wrong until it is fixed: a service that
    /// won't build or start, a parse error.
    Problem(Problem),
    /// The problem with this id went away.
    ProblemResolved(String),
    /// What the app's policies make of it, as its latest parse found. Whole:
    /// it replaces the last. Policies never fail the parse, so this is no
    /// [`Problem`]: what it finds is a warning, though a finding that would
    /// stop a deploy is marked `blocking`.
    PolicyReport(PolicyReport),
    /// The trace asked for with [`Command::FetchTrace`].
    Trace(TraceView),
    /// The pending migrations of a database asked for with
    /// [`Command::Migrate`] were not applied: the run refused, or they failed.
    /// `clickhouse` says it is a ClickHouse database.
    MigrateFailed {
        database: String,
        error: String,
        clickhouse: bool,
    },
    /// The run has torn down; carries the process exit code.
    Exit(i32),
}

/// The identity of a run.
#[derive(Clone, Debug, Default)]
pub struct RunInfo {
    pub app: String,
    pub namespace: String,
    pub watch: bool,
    /// The base URL of the service proxy, or empty if not known.
    pub proxy_url: String,
    /// Where the dev dashboard shows this app, or empty if nowhere.
    pub dashboard_url: String,
    /// The app's databases on a server of their own, which the run reaches
    /// there, by name.
    pub external_databases: Vec<ExternalDatabase>,
    /// The app's topics on an NSQ Encore doesn't run, which the run reaches
    /// there, by name.
    pub external_topics: Vec<ExternalTopic>,
}

/// A database of the app on a server of its own.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExternalDatabase {
    pub name: String,
    /// The server's URI, without its password.
    pub server: String,
    /// What points it there, as "[resources.postgres] in the app's settings".
    pub by: String,
}

/// A topic of the app on an NSQ Encore doesn't run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExternalTopic {
    pub name: String,
    /// Where it is, as `nsq://nsq-a:4150?topic=payments_v2`.
    pub broker: String,
    /// What puts it there, as "[resources.pubsub]".
    pub by: String,
}

/// The app's gateways and where each is reachable.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Gateways {
    /// Gateway name -> base URL, sorted by name.
    pub urls: Vec<(String, String)>,
    /// The gateway a bare `expose: true` targets.
    pub default_gateway: String,
}

/// The lifecycle state of a supervised unit (mirrors procmgr's `UnitState`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnitState {
    /// Not running: never started (cold), or stopped.
    Inactive,
    /// The unit's build step is running; only units that have one pass through.
    Building,
    /// Spawned, not yet accepting connections.
    Starting,
    /// Ready: accepting connections.
    Active,
    Reloading,
    Stopping,
    Failed,
}

impl UnitState {
    /// The short label shown next to a unit that isn't simply up.
    pub fn label(self) -> &'static str {
        match self {
            UnitState::Inactive => "cold",
            UnitState::Building => "building",
            UnitState::Starting => "starting",
            UnitState::Active => "active",
            UnitState::Reloading => "reloading",
            UnitState::Stopping => "stopping",
            UnitState::Failed => "failed",
        }
    }

    /// Whether the unit is on its way up.
    pub fn is_coming_up(self) -> bool {
        matches!(self, UnitState::Building | UnitState::Starting)
    }
}

/// Whether a process unit is a backend service or a browser frontend.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UnitKind {
    #[default]
    Service,
    Frontend,
}

/// What made a unit start: the request that was held for it, or a reason in
/// words (`service set`, `warm`, `delivery on order-created`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Cause {
    /// The proxy id of the request held for this start, if one was.
    pub request_id: Option<u64>,
    /// The reason in words. Empty when the request says it all.
    pub text: String,
}

/// A service/frontend state update. Optional fields are left alone by a
/// consumer when absent, so a bare transition never wipes what an earlier
/// update reported.
#[derive(Clone, Debug)]
pub struct ServiceState {
    pub name: String,
    pub kind: UnitKind,
    pub state: UnitState,
    pub port: Option<u16>,
    /// A short language/tool tag (`ts`, `go`, `rs`, `py`), or empty.
    pub lang: String,
    /// Primary browser URL for a frontend or frontend-hosting service
    /// (`Some("")` clears a previously reported URL; `None` leaves it unchanged).
    pub url: Option<String>,
    /// What made the unit start, on the transition that begins a start.
    pub cause: Option<Cause>,
    /// The unit is up, but on the build from before the last change: the new
    /// one failed to build or start.
    pub previous_build: bool,
    /// The unit is no longer in the app: a change removed or renamed it. A
    /// consumer forgets it.
    pub removed: bool,
    /// The unit is down because the daemon stopped it, rather than by itself.
    pub stopped: bool,
}

impl ServiceState {
    /// A bare state transition for `name`.
    pub fn new(name: impl Into<String>, kind: UnitKind, state: UnitState) -> Self {
        Self {
            name: name.into(),
            kind,
            state,
            port: None,
            lang: String::new(),
            url: None,
            cause: None,
            previous_build: false,
            removed: false,
            stopped: false,
        }
    }
}

/// The kind of infrastructure resource.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InfraKind {
    Sql,
    Objects,
    PubSub,
    Cache,
    Traces,
    ClickHouse,
}

impl InfraKind {
    /// The name this resource goes by on screen.
    pub fn label(self) -> &'static str {
        match self {
            InfraKind::Sql => "postgres",
            InfraKind::Objects => "objects",
            InfraKind::PubSub => "pubsub",
            InfraKind::Cache => "redis",
            InfraKind::Traces => "traces",
            InfraKind::ClickHouse => "clickhouse",
        }
    }
}

/// An infra resource state update.
#[derive(Clone, Debug)]
pub struct InfraState {
    pub kind: InfraKind,
    pub state: UnitState,
    /// `host:port`, once the resource is up.
    pub endpoint: Option<String>,
    /// The resource's buckets, topics or subscriptions, when it reports them.
    /// `None` leaves the last reported set in place.
    pub children: Option<Vec<InfraChild>>,
}

/// One bucket, topic or subscription within an infra resource.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InfraChild {
    pub name: String,
    /// A short live figure: `128 · 3.1 MB`, `0 queued`.
    pub status: String,
}

/// A database's state update.
#[derive(Clone, Debug)]
pub struct DatabaseState {
    pub name: String,
    pub state: UnitState,
    /// The services that declare this database. A database starts when one of
    /// them first connects, and the connection doesn't say on whose behalf, so
    /// this is what lets a consumer guess which request waited for it.
    pub services: Vec<String>,
    /// What the start did (`created · 7 migrations applied`), once it is up.
    pub detail: String,
    /// How long the start took, once it is up or has failed.
    pub duration_ms: u64,
    /// The migrations on disk it has not applied, oldest first. Only a
    /// database that is up has any: starting one applies them.
    pub pending_migrations: Vec<Migration>,
    /// The database is no longer in the app: a change removed or renamed it.
    /// A consumer forgets it.
    pub removed: bool,
    /// Whether it is a ClickHouse database rather than a Postgres one. The
    /// two are named apart: one of each may have the same name.
    pub clickhouse: bool,
}

/// One of a database's migrations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Migration {
    pub number: u64,
    /// The up file's name, e.g. `4_add_email.up.sql`.
    pub filename: String,
    pub description: String,
}

/// One unit's resource usage, summed over its whole process tree.
#[derive(Clone, Debug, PartialEq)]
pub struct UnitStats {
    pub name: String,
    /// Percent of one core, so a busy multi-threaded build reads above 100.
    pub cpu_pct: f32,
    pub mem_bytes: u64,
}

/// The trigger that produced a request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReqSource {
    #[default]
    Http,
    PubSub,
    Cron,
}

impl ReqSource {
    pub fn tag(self) -> &'static str {
        match self {
            ReqSource::Http => "HTTP",
            ReqSource::PubSub => "PUBSUB",
            ReqSource::Cron => "CRON",
        }
    }
}

/// A request entering a service.
#[derive(Clone, Debug)]
pub struct RequestStart {
    pub id: u64,
    pub source: ReqSource,
    /// HTTP method, or the empty string for non-HTTP triggers.
    pub method: String,
    /// The path (HTTP) or topic/schedule (pubsub/cron).
    pub path: String,
    pub service: String,
    /// The trace this request belongs to (hex), or empty.
    pub trace_id: String,
    /// This request's own span (hex), or empty.
    pub span_id: String,
    /// The span that made this request (hex), when another service of the run
    /// did; empty for a request from outside.
    pub parent_span_id: String,
}

/// A request completing (proxy-observed).
#[derive(Clone, Debug)]
pub struct RequestEnd {
    pub id: u64,
    pub status: u32,
    pub duration_ms: u64,
    /// How much of the duration the request spent held at the proxy, waiting for
    /// its service to start.
    pub held_ms: u64,
    pub error: bool,
}

/// A structured log level.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
}

impl LogLevel {
    pub fn label(self) -> &'static str {
        match self {
            LogLevel::Trace => "TRACE",
            LogLevel::Debug => "DEBUG",
            LogLevel::Info => "INFO",
            LogLevel::Warn => "WARN",
            LogLevel::Error => "ERROR",
        }
    }
}

/// A structured log line.
#[derive(Clone, Debug)]
pub struct LogLine {
    pub service: String,
    pub level: LogLevel,
    pub message: String,
    pub fields: Vec<(String, String)>,
    /// The trace the line was logged under (hex), or empty.
    pub trace_id: String,
    /// The span the line was logged under (hex), or empty.
    pub span_id: String,
    /// The logger that wrote it, or empty.
    pub logger: String,
}

/// Raw (non-Encore-structured) output from a unit. An empty `unit` is the run's
/// own narration rather than a service's output.
#[derive(Clone, Debug)]
pub struct OutputChunk {
    pub unit: String,
    pub line: String,
    pub is_stderr: bool,
    /// Written by the unit's build step rather than its main process.
    pub build: bool,
    /// For the run's own narration: a line worth showing, rather than one that
    /// repeats what the structured events already report.
    pub notice: bool,
}

/// The severity of a diagnostic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
}

/// A compile/parse diagnostic.
#[derive(Clone, Debug)]
pub struct Diagnostic {
    pub severity: Severity,
    /// A one-line summary, e.g.
    /// `orders/create.ts:14:8  ENC0023  unknown resource "Orderz"`.
    pub summary: String,
    /// The full rustc-style rendering (may be multi-line).
    pub rendered: String,
    /// A fatal problem means nothing can run.
    pub fatal: bool,
}

/// What the app's policies make of it: each policy that can't be read, and
/// each one something in the app breaks. Empty when every policy holds, or
/// the app has none.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PolicyReport {
    pub findings: Vec<PolicyFinding>,
    /// How many policies the app declares that can be read.
    pub policies: u32,
}

impl PolicyReport {
    /// How many findings would stop a deploy.
    pub fn blocking(&self) -> usize {
        self.findings.iter().filter(|f| f.blocking).count()
    }
}

/// One thing the app's policies found.
#[derive(Clone, Debug, PartialEq)]
pub struct PolicyFinding {
    pub kind: PolicyFindingKind,
    /// Whether it would stop a deploy: a policy that can't be read, or a
    /// broken `deny` policy. A `warn` policy's is not.
    pub blocking: bool,
    /// The policy's name; empty for a problem that is no one policy's.
    pub policy: String,
    /// The id of the domain the policy belongs to: empty for the app's own.
    pub domain: String,
    /// What breaks it, as `encore policy eval --subject` takes it:
    /// `service:billing`. Empty for a policy that can't be read.
    pub subject: String,
    /// One line.
    pub message: String,
    /// The finding as a diagnostic, with its source.
    pub rendered: String,
    /// Where it is, relative to the app root, and the line; empty and 0 when
    /// not known.
    pub file: String,
    pub line: u32,
    /// What `file`:`line` shows: the use in code that decided it, or where
    /// the deciding value is set. Empty when it is the subject's
    /// declaration.
    pub label: String,
    /// Why a subject breaks the policy: each field that decided it, with
    /// its value, and where in the code that comes from.
    pub related: Vec<PolicyRelated>,
}

/// One reason a subject breaks a policy: "`self.access` is WRITE: writes it
/// here", and where.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PolicyRelated {
    pub message: String,
    /// Relative to the app root; empty when it is nowhere in particular.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub file: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub line: u32,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// What a [`PolicyFinding`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PolicyFindingKind {
    /// The policy can't be read: a bad field, or an expression that can't
    /// work.
    Invalid,
    /// Something in the app breaks the policy.
    Violation,
}

/// A reload beginning or ending. The two halves share an `id`.
#[derive(Clone, Debug)]
pub struct Reload {
    pub id: u64,
    pub phase: ReloadPhase,
}

#[derive(Clone, Debug)]
pub enum ReloadPhase {
    /// These files changed (relative to the app root).
    Started { paths: Vec<String> },
    /// The change has been applied — or not, if it had errors.
    Ended {
        /// The running services and frontends it left stale: those a run
        /// that follows changes restarts.
        affected: Vec<String>,
        /// How many of `affected` are frontends.
        frontends: u32,
        /// How many services the app has.
        total: u32,
        errors: u32,
        /// Whether it added or removed a frontend, which a rebuild applies.
        frontends_changed: bool,
    },
}

/// What kind of trouble a [`Problem`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProblemKind {
    /// The app doesn't parse.
    Parse,
    /// A unit's build step failed.
    Build,
    /// A unit was spawned and exited, or never became ready.
    Startup,
    /// A unit that was up went down on its own.
    Crash,
    /// A database's migrations failed to apply.
    Migration,
    /// The app's config values don't satisfy their schemas.
    Config,
}

impl ProblemKind {
    pub fn label(self) -> &'static str {
        match self {
            ProblemKind::Parse => "parse",
            ProblemKind::Build => "build",
            ProblemKind::Startup => "startup",
            ProblemKind::Crash => "crash",
            ProblemKind::Migration => "migration",
            ProblemKind::Config => "config",
        }
    }
}

/// Something wrong with the run that stays wrong until fixed.
#[derive(Clone, Debug)]
pub struct Problem {
    /// Stable for as long as the problem is the same one: re-reporting an id
    /// updates the problem in place.
    pub id: String,
    /// The service or frontend it concerns, or empty for the app as a whole.
    pub unit: String,
    /// Which of the two `unit` is, when it names one: a service and a
    /// frontend may share a name.
    pub unit_kind: UnitKind,
    /// What else it concerns when it is not a service or frontend, as people
    /// name it ("database orders"). Empty otherwise.
    pub resource: String,
    pub kind: ProblemKind,
    /// One line.
    pub summary: String,
    /// The evidence: a rendered diagnostic, or the tail of the unit's output.
    pub detail: String,
    /// The command that failed, if one did.
    pub command: String,
    pub exit_code: Option<i32>,
    /// How many times in a row this has now failed.
    pub attempts: u32,
    /// The unit is still serving, on the build from before the change.
    pub previous_build: bool,
}

/// A stored trace, flattened to what the inspector shows.
#[derive(Clone, Debug, Default)]
pub struct TraceView {
    pub trace_id: String,
    /// The spans, depth-first, parents before children.
    pub spans: Vec<SpanView>,
    /// Why there is nothing to show, when there isn't.
    pub error: Option<String>,
    /// Every parent span is in the trace. Spans arrive in batches, so a
    /// trace read moments after its request may be missing some.
    pub complete: bool,
}

/// What a span in a trace was doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpanKind {
    Request,
    Db,
    Rpc,
    Http,
    PubSub,
    Log,
    Other,
}

impl SpanKind {
    pub fn label(self) -> &'static str {
        match self {
            SpanKind::Request => "req",
            SpanKind::Db => "db",
            SpanKind::Rpc => "call",
            SpanKind::Http => "http",
            SpanKind::PubSub => "pub",
            SpanKind::Log => "log",
            SpanKind::Other => "span",
        }
    }
}

/// One span of a [`TraceView`].
#[derive(Clone, Debug)]
pub struct SpanView {
    pub kind: SpanKind,
    pub depth: u32,
    pub label: String,
    /// Offset from the start of the trace.
    pub start_ms: f64,
    /// Zero for a point event such as a log line.
    pub dur_ms: f64,
    pub error: bool,
    /// The span's details, in display order: its attributes sorted by key,
    /// then how it ended if not well.
    pub attrs: Vec<(String, String)>,
    /// It names a parent span the trace does not have (yet), and so stands at
    /// the top level.
    pub orphan: bool,
    /// The service that recorded it: its resource's `service.name`; empty for
    /// a point event.
    pub service: String,
    /// The OTel span kind: `server`, `client`, `internal`, `producer` or
    /// `consumer`; empty when unspecified and for a point event.
    pub span_kind: String,
    /// The attributes of the resource that recorded it, sorted by key; empty
    /// for a point event.
    pub resource: Vec<(String, String)>,
    /// Its instrumentation scope, `name version`; empty for a point event.
    pub scope: String,
    /// Its span id, in hex.
    pub span_id: String,
    /// What it recorded happening while it ran, in time order.
    pub events: Vec<SpanEvent>,
    /// The spans it is linked to.
    pub links: Vec<SpanLink>,
}

/// An event a span recorded.
#[derive(Clone, Debug)]
pub struct SpanEvent {
    /// Offset from the start of its span.
    pub offset_ms: f64,
    pub name: String,
    /// Sorted by key.
    pub attrs: Vec<(String, String)>,
}

/// A span's link to another span.
#[derive(Clone, Debug)]
pub struct SpanLink {
    /// In hex.
    pub trace_id: String,
    /// In hex.
    pub span_id: String,
    /// Sorted by key.
    pub attrs: Vec<(String, String)>,
}

/// A command a consumer asks the run to perform, sent up the `Run` stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// Try again to start the named unit, or everything that failed if empty.
    Retry { unit: String },
    /// Start the named cold service now rather than on its first request, or
    /// every cold service if empty.
    Warm { service: String },
    /// Send back the stored trace with this id, as a [`RunEvent::Trace`].
    FetchTrace { trace_id: String },
    /// Apply the pending migrations of these databases: the Postgres ones,
    /// and the ClickHouse ones.
    Migrate {
        databases: Vec<String>,
        clickhouse_databases: Vec<String>,
    },
}
