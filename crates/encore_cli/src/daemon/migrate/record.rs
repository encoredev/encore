//! The migration's record: what was found, decided, asked and changed, kept
//! as a journal of events in the checkout (`.encore/migration/journal.jsonl`)
//! and folded into the migration as it stands.
//!
//! The journal is the source of truth. Nothing else is written to describe
//! the migration; everything a client is shown is the fold. Agents never
//! append to it themselves: what they report comes in through the methods
//! here that check it against the rules and return the events to append, or
//! say why not (see DESIGN.md, *Rules the runner keeps*).

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The session that is not any one service's: discovery, the plan, and what
/// is about the whole app.
pub const LEAD: &str = "lead";

/// How deep a chain of asks between sessions may go before a question goes
/// to the developer instead.
pub const MAX_ASK_DEPTH: u8 = 3;

/// Where the record is kept in a checkout.
pub fn dir(app_root: &Path) -> PathBuf {
    app_root.join(".encore").join("migration")
}

/// `name` as one part of a path: a plain name (letters, digits, '.', '_',
/// '-'), never `.` or `..`. Names reach paths from the journal and the
/// app's manifest, which anyone with commit access writes.
pub fn path_component<'a>(what: &str, name: &'a str) -> Result<&'a str, String> {
    let plain = !name.is_empty()
        && name.len() <= 100
        && name != "."
        && name != ".."
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    match plain {
        true => Ok(name),
        false => Err(format!(
            "{what} {name:?} can't be part of a path: letters, digits, '.', '_' and '-' only"
        )),
    }
}

/// A new id with `prefix`: random, so that ids made on two branches of a
/// checkout don't meet when the journals are merged.
pub fn new_id(prefix: &str) -> String {
    let id = uuid::Uuid::new_v4().simple().to_string();
    format!("{prefix}-{}", &id[..6])
}

// ---- what the events say ----------------------------------------------------

/// A service the lead found.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ServiceInfo {
    pub name: String,
    /// Its directory, relative to the app root.
    pub root: String,
    pub language: String,
    #[serde(default)]
    pub framework: String,
    /// The command it is started with today.
    #[serde(default)]
    pub start: String,
    #[serde(default)]
    pub port: Option<u16>,
    /// The services it depends on.
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Why it can't move, when it can't (a language without an Infra SDK, a
    /// frontend).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cannot: Option<String>,
    /// The part of the product it belongs to, as the lead groups services:
    /// the developer picks what moves by it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
}

/// Whether the Encore version does what the code relies on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Fit {
    /// Nothing the code relies on is lost: swapped without asking.
    Compatible,
    /// Something the code relies on behaves differently or is missing:
    /// swapped only once the developer has said how.
    Incompatible,
    /// No Encore version: the resource is kept.
    None,
}

/// A piece of infrastructure a service uses.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResourceInfo {
    /// `<service>/<kind>/<name>`.
    pub id: String,
    pub service: String,
    /// What it is today: "postgres", "kafka", "s3", "redis", "env-secret", …
    pub kind: String,
    /// The client library it is used through.
    #[serde(default)]
    pub library: String,
    /// Where it is used: `file:line`.
    #[serde(default)]
    pub locations: Vec<String>,
    /// Its Encore counterpart's kind ("database", "topic", "bucket", "redis",
    /// "secret", "cron"), if it has one.
    #[serde(default)]
    pub encore_kind: Option<String>,
    /// Its Encore counterpart's name.
    #[serde(default)]
    pub encore_name: Option<String>,
    pub fit: Fit,
    /// Why the fit is what it is.
    #[serde(default)]
    pub why: String,
}

/// A request a check sends a service, and the status it is to answer with.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Smoke {
    #[serde(default = "get")]
    pub method: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<serde_json::Value>,
    pub status: u16,
}

fn get() -> String {
    "GET".to_string()
}

/// Services that move at the same time, each in a worktree of its own.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Phase {
    /// Given by the record when the phase is first proposed or set.
    #[serde(default)]
    pub id: String,
    pub services: Vec<String>,
    /// Why these go together, in a line: the lead's.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub why: String,
}

/// The phases, and what waits.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    /// The phases, in the order they run.
    pub phases: Vec<Phase>,
    /// The services that wait.
    #[serde(default)]
    pub later: Vec<String>,
    /// The resources the developer keeps as they are, by id: kept when their
    /// service's phase starts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keep: Vec<String>,
    /// Each service's smoke requests.
    #[serde(default)]
    pub smoke: BTreeMap<String, Vec<Smoke>>,
}

impl Plan {
    /// The services that move, phase by phase.
    pub fn services(&self) -> impl Iterator<Item = &String> {
        self.phases.iter().flat_map(|p| &p.services)
    }

    /// Whether `service` is in one of the phases.
    pub fn moves(&self, service: &str) -> bool {
        self.services().any(|s| s == service)
    }

    /// The phase `service` is in, and where that phase is.
    pub fn phase_of(&self, service: &str) -> Option<(usize, &Phase)> {
        self.phases
            .iter()
            .enumerate()
            .find(|(_, p)| p.services.iter().any(|s| s == service))
    }
}

/// One of a question's options.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Choice {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub suggested: bool,
}

/// What a question holds up.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Blocks {
    /// The service it is about.
    Service,
    /// Everything.
    Migration,
}

/// What kind of question it is: who made it, and what its answer does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionKind {
    /// An agent's.
    Agent,
    /// The record's own, about the plan the lead proposed: answering
    /// [`PLAN_APPROVE`] sets it.
    Plan,
    /// The runner's own, when a session stops without getting anywhere.
    Stalled,
}

/// The option that approves a proposed plan.
pub const PLAN_APPROVE: &str = "approve";

/// Why a resource the developer keeps (the plan's `keep`) is kept: a
/// session can't keep it otherwise.
pub const KEPT_BY_DEVELOPER: &str = "You chose to keep it as it is.";

/// A decision an agent may not take on its own.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QuestionInfo {
    pub id: String,
    pub kind: QuestionKind,
    /// The session that asked: whose turn the answer is given in.
    pub session: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
    pub title: String,
    /// Markdown.
    #[serde(default)]
    pub body: String,
    pub options: Vec<Choice>,
    pub blocks: Blocks,
    /// Whether acting on the answer can't be taken back (data copied or
    /// deleted): its answer can't be changed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub irreversible: bool,
    /// The answered question this one gives a new answer to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces: Option<String>,
}

/// How a question was answered.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Answer {
    /// The option chosen, if one was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option: Option<String>,
    /// What was said instead, or as well.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
    /// Who gave it.
    pub by: String,
    /// Where: "terminal", "dashboard", or an MCP client's name.
    pub from: String,
}

/// Whether a message wants a reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageKind {
    Ask,
    Tell,
}

/// A message from one session to another.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MessageInfo {
    pub id: String,
    pub from: String,
    pub to: String,
    pub kind: MessageKind,
    pub text: String,
    /// How many asks deep this one is: an ask made while answering an ask is
    /// one deeper.
    #[serde(default)]
    pub depth: u8,
}

/// A file a change touched.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChange {
    pub path: String,
    #[serde(default)]
    pub added: u32,
    #[serde(default)]
    pub removed: u32,
}

/// A change an agent made.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChangeInfo {
    pub id: String,
    pub session: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    /// The resource it swaps, if it swaps one; none for what the Run step
    /// adds, or a change to the service's own code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
    pub summary: String,
    /// What the daemon saw change. The snapshots it saw it between are
    /// this machine's, kept in the management database (see [`super::store`]).
    #[serde(default)]
    pub files: Vec<FileChange>,
}

/// Why a check ran.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "why", content = "change")]
pub enum CheckWhy {
    /// The service as it was, before anything was swapped.
    Baseline,
    /// After a change (its id).
    Change(String),
    /// The last one.
    Verify,
    /// A phase's: in the checkout, once the phase's services are merged (the
    /// phase's id).
    Phase(String),
}

/// How a check's start went.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Started {
    pub ok: bool,
    #[serde(default)]
    pub ms: u64,
    /// Why not, when it didn't.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

/// How a check's smoke requests went.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SmokeResult {
    pub passed: u32,
    pub total: u32,
    /// What went wrong with the ones that failed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failures: Vec<String>,
}

/// How a check's tests went.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TestsResult {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// The job that ran them, whose output is in the telemetry store.
    #[serde(default)]
    pub job: String,
}

/// A check the daemon ran.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CheckInfo {
    pub id: String,
    pub service: String,
    #[serde(flatten)]
    pub why: CheckWhy,
    pub starts: Started,
    pub smoke: SmokeResult,
    /// None when the service has no tests to run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tests: Option<TestsResult>,
    /// Whether it passed: for a baseline, the service started and its smoke
    /// requests answered; for the rest, as well as the baseline did.
    pub passed: bool,
}

/// Where a service is in its migration.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// Found, nothing done yet.
    #[default]
    Found,
    /// Being made to start under `encore run` as it is.
    Running,
    /// Its resources being swapped.
    Swapping,
    /// Its last check.
    Verifying,
    Done,
}

impl Stage {
    pub fn name(self) -> &'static str {
        match self {
            Stage::Found => "found",
            Stage::Running => "running",
            Stage::Swapping => "swapping",
            Stage::Verifying => "verifying",
            Stage::Done => "done",
        }
    }

    fn next(self) -> Option<Stage> {
        match self {
            Stage::Found => Some(Stage::Running),
            Stage::Running => Some(Stage::Swapping),
            Stage::Swapping => Some(Stage::Verifying),
            Stage::Verifying => Some(Stage::Done),
            Stage::Done => None,
        }
    }
}

/// What a resource that is not swapped became instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kept {
    /// Stays as it is: no Encore version, or the developer said so.
    Kept,
    /// Not used any more, or out of scope.
    Skipped,
}

/// One thing that happened, as the journal keeps it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Event {
    #[serde(rename = "migration.started")]
    MigrationStarted {
        target: String,
        playbook: u32,
        agent: String,
    },
    #[serde(rename = "agent.chosen")]
    AgentChosen { agent: String },
    #[serde(rename = "service.found")]
    ServiceFound { service: ServiceInfo },
    #[serde(rename = "resource.found")]
    ResourceFound { resource: ResourceInfo },
    #[serde(rename = "plan.proposed")]
    PlanProposed { plan: Plan, question: String },
    #[serde(rename = "plan.set")]
    PlanSet { plan: Plan, by: String },
    /// The developer started a phase: its services' sessions start, each in
    /// a worktree of its own.
    #[serde(rename = "phase.started")]
    PhaseStarted { phase: String, by: String },
    /// A service's worktree was merged into the checkout (the merge itself
    /// is a change of the lead's): the files left with conflict markers, if
    /// any.
    #[serde(rename = "service.merged")]
    ServiceMerged {
        service: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        conflicts: Vec<String>,
    },
    /// A phase's checks passed in the checkout, and its worktrees are gone.
    #[serde(rename = "phase.done")]
    PhaseDone { phase: String },
    /// The developer marked the migration complete as it stands: what has
    /// not moved stays as it is. Starting another phase opens it again.
    #[serde(rename = "migration.completed")]
    MigrationCompleted { by: String },
    #[serde(rename = "smoke.set")]
    SmokeSet {
        service: String,
        requests: Vec<Smoke>,
    },
    #[serde(rename = "question.asked")]
    QuestionAsked { question: QuestionInfo },
    #[serde(rename = "question.answered")]
    QuestionAnswered { id: String, answer: Answer },
    #[serde(rename = "question.replaced")]
    QuestionReplaced { id: String, by: String },
    #[serde(rename = "message.sent")]
    MessageSent { message: MessageInfo },
    #[serde(rename = "message.replied")]
    MessageReplied { id: String, reply: String },
    /// What a session was given in a prompt: answers to its questions
    /// (`answer:<question>`), messages to it (`message:<id>`), and replies
    /// to its asks (`reply:<id>`).
    #[serde(rename = "delivered")]
    Delivered { session: String, items: Vec<String> },
    #[serde(rename = "change.recorded")]
    ChangeRecorded { change: ChangeInfo },
    #[serde(rename = "change.undone")]
    ChangeUndone { id: String },
    #[serde(rename = "check.recorded")]
    CheckRecorded { check: CheckInfo },
    #[serde(rename = "resource.kept")]
    ResourceKept {
        id: String,
        status: Kept,
        why: String,
    },
    #[serde(rename = "stage.changed")]
    StageChanged { service: String, stage: Stage },
    #[serde(rename = "note.written")]
    NoteWritten { session: String },
    #[serde(rename = "drift.found")]
    DriftFound { service: String, files: Vec<String> },
    #[serde(rename = "paused")]
    Paused { by: String },
    #[serde(rename = "resumed")]
    Resumed { by: String },
    #[serde(rename = "stint.started")]
    StintStarted { agent: String },
    #[serde(rename = "stint.ended")]
    StintEnded { why: String },
    /// What agents could do without asking, from when the daemon decided
    /// it. The agent's own permission mode decides now: kept so that
    /// journals with it read as they did, and nothing else.
    #[serde(rename = "permissions.set")]
    PermissionsSet { permissions: String, by: String },
    /// One of the agent's own options (ACP's `configOptions`), for every
    /// session: a select's value as a string, or a boolean.
    #[serde(rename = "agent.option_set")]
    AgentOptionSet {
        option: String,
        value: serde_json::Value,
        by: String,
    },
}

/// An event with when it happened (Unix milliseconds): a line of the
/// journal.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Line {
    pub at: u64,
    #[serde(flatten)]
    pub event: Event,
}

// ---- the record as it stands ------------------------------------------------

/// A candidate service, as it stands.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Service {
    #[serde(flatten)]
    pub info: ServiceInfo,
    pub stage: Stage,
    /// Its smoke requests.
    pub smoke: Vec<Smoke>,
    /// Changes found in it that no session recorded, since its last check.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub drift: Vec<String>,
    /// Whether its worktree has been merged into the checkout.
    #[serde(default)]
    pub merged: bool,
    /// The files its merge left with conflict markers that no change of the
    /// lead's has touched since.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<String>,
}

/// What a resource is now.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceStatus {
    Found,
    /// A change swapping it is recorded, not yet checked.
    Changed,
    Swapped,
    Kept,
    Skipped,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Resource {
    #[serde(flatten)]
    pub info: ResourceInfo,
    pub status: ResourceStatus,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub kept_why: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Question {
    #[serde(flatten)]
    pub info: QuestionInfo,
    pub asked_at: u64,
    pub answer: Option<Answer>,
    pub answered_at: Option<u64>,
    /// The question that replaced it.
    pub replaced_by: Option<String>,
}

impl Question {
    /// Whether it still waits for an answer.
    pub fn open(&self) -> bool {
        self.answer.is_none() && self.replaced_by.is_none()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Message {
    #[serde(flatten)]
    pub info: MessageInfo,
    pub sent_at: u64,
    pub reply: Option<String>,
    pub replied_at: Option<u64>,
}

impl Message {
    /// Whether it is an ask still waiting for its reply.
    pub fn awaiting_reply(&self) -> bool {
        self.info.kind == MessageKind::Ask && self.reply.is_none()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Change {
    #[serde(flatten)]
    pub info: ChangeInfo,
    pub at: u64,
    pub undone: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undone_at: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Check {
    #[serde(flatten)]
    pub info: CheckInfo,
    pub at: u64,
}

/// The developer's marking a migration complete.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Completed {
    pub at: u64,
    pub by: String,
}

/// A phase that has started.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PhaseRun {
    pub started_at: u64,
    pub by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_at: Option<u64>,
}

/// Where a phase is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PhaseStatus {
    /// Not started.
    Planned,
    /// Its services are moving, each in its worktree.
    Running,
    /// Its services are done in their worktrees: the runner merges them into
    /// the checkout.
    Merging,
    /// A merge left conflicts, or its checks failed: the lead fixes it in the
    /// checkout.
    Integrating,
    /// The runner checks every service moved so far, in the checkout.
    Verifying,
    /// Verified, its worktrees gone: the next phase waits for the developer.
    Done,
}

/// How a phase's checks stand, since the checkout last changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Round {
    /// Not every service has been checked yet: these have not.
    Incomplete(Vec<String>),
    /// Every service was checked and these failed.
    Failed(Vec<String>),
    Passed,
}

/// The migration as it stands: the journal, folded.
/// Deserialized by clients (`encore migrate`) from the JSON it is sent as.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Record {
    /// When it started, and with what.
    pub started_at: Option<u64>,
    pub target: String,
    pub playbook: u32,
    /// The agent sessions are started with (a registry id).
    pub agent: String,
    /// The agent's own options the developer set, by id: given to every
    /// session. Cleared when the agent changes.
    pub agent_options: BTreeMap<String, serde_json::Value>,
    pub services: BTreeMap<String, Service>,
    pub resources: BTreeMap<String, Resource>,
    /// The plan the developer approved.
    pub plan: Option<Plan>,
    /// The plan the lead last proposed, and its question.
    pub proposed: Option<(Plan, String)>,
    /// The phases that have started, by id.
    pub phase_runs: BTreeMap<String, PhaseRun>,
    /// When the developer marked the migration complete, and who, while it
    /// is: starting another phase opens it again.
    pub completed: Option<Completed>,
    pub questions: Vec<Question>,
    pub messages: Vec<Message>,
    pub changes: Vec<Change>,
    pub checks: Vec<Check>,
    /// The sessions that have written notes.
    pub notes: BTreeSet<String>,
    pub paused: bool,
    /// How many stints there have been.
    pub stints: u32,
    /// Whether the last stint has not ended: a daemon that stopped mid-stint
    /// leaves one open.
    pub stint_open: bool,
    /// What has been given to a session in a prompt (see [`Event::Delivered`]).
    pub delivered: BTreeSet<String>,
    /// The latest event's time.
    pub updated_at: u64,
}

impl Record {
    /// The record the lines come to, in the order they happened. Lines with
    /// the same time keep the order they are in: two branches' journals,
    /// merged by keeping both sides, come out in time order.
    pub fn fold(lines: &[Line]) -> Self {
        let mut ordered: Vec<&Line> = lines.iter().collect();
        ordered.sort_by_key(|line| line.at);
        let mut record = Record::default();
        for line in ordered {
            record.apply(line);
        }
        record
    }

    /// Takes one more event in.
    pub fn apply(&mut self, line: &Line) {
        let at = line.at;
        self.updated_at = self.updated_at.max(at);
        match &line.event {
            Event::MigrationStarted {
                target,
                playbook,
                agent,
            } => {
                self.started_at.get_or_insert(at);
                self.target = target.clone();
                self.playbook = *playbook;
                self.agent = agent.clone();
            }
            Event::AgentChosen { agent } => {
                if *agent != self.agent {
                    self.agent_options.clear();
                }
                self.agent = agent.clone();
            }
            Event::ServiceFound { service } => {
                let entry = self
                    .services
                    .entry(service.name.clone())
                    .or_insert_with(|| Service {
                        info: service.clone(),
                        stage: Stage::Found,
                        smoke: Vec::new(),
                        drift: Vec::new(),
                        merged: false,
                        conflicts: Vec::new(),
                    });
                // Found again: what it was found to be is the latest.
                entry.info = service.clone();
            }
            Event::ResourceFound { resource } => {
                let entry = self
                    .resources
                    .entry(resource.id.clone())
                    .or_insert_with(|| Resource {
                        info: resource.clone(),
                        status: ResourceStatus::Found,
                        kept_why: String::new(),
                    });
                entry.info = resource.clone();
            }
            Event::PlanProposed { plan, question } => {
                self.proposed = Some((plan.clone(), question.clone()));
            }
            Event::PlanSet { plan, .. } => {
                for (service, requests) in &plan.smoke {
                    if let Some(s) = self.services.get_mut(service) {
                        s.smoke = requests.clone();
                    }
                }
                self.plan = Some(plan.clone());
            }
            Event::PhaseStarted { phase, by } => {
                // Another phase opens a completed migration again.
                self.completed = None;
                self.phase_runs
                    .entry(phase.clone())
                    .or_insert_with(|| PhaseRun {
                        started_at: at,
                        by: by.clone(),
                        done_at: None,
                    });
            }
            Event::ServiceMerged { service, conflicts } => {
                if let Some(s) = self.services.get_mut(service) {
                    s.merged = true;
                    s.conflicts = conflicts.clone();
                }
            }
            Event::MigrationCompleted { by } => {
                self.completed = Some(Completed { at, by: by.clone() });
            }
            Event::PhaseDone { phase } => {
                if let Some(run) = self.phase_runs.get_mut(phase) {
                    run.done_at.get_or_insert(at);
                }
            }
            Event::SmokeSet { service, requests } => {
                if let Some(s) = self.services.get_mut(service) {
                    s.smoke = requests.clone();
                }
            }
            Event::QuestionAsked { question } => self.questions.push(Question {
                info: question.clone(),
                asked_at: at,
                answer: None,
                answered_at: None,
                replaced_by: None,
            }),
            Event::QuestionAnswered { id, answer } => {
                if let Some(q) = self.question_mut(id) {
                    // Never changed: the first answer is the answer.
                    if q.answer.is_none() {
                        q.answer = Some(answer.clone());
                        q.answered_at = Some(at);
                    }
                }
            }
            Event::QuestionReplaced { id, by } => {
                if let Some(q) = self.question_mut(id) {
                    q.replaced_by = Some(by.clone());
                }
            }
            Event::MessageSent { message } => self.messages.push(Message {
                info: message.clone(),
                sent_at: at,
                reply: None,
                replied_at: None,
            }),
            Event::MessageReplied { id, reply } => {
                if let Some(m) = self.messages.iter_mut().find(|m| &m.info.id == id)
                    && m.reply.is_none()
                {
                    m.reply = Some(reply.clone());
                    m.replied_at = Some(at);
                }
            }
            Event::Delivered { items, .. } => {
                self.delivered.extend(items.iter().cloned());
            }
            Event::ChangeRecorded { change } => {
                self.changes.push(Change {
                    info: change.clone(),
                    at,
                    undone: false,
                    undone_at: None,
                });
                if let Some(service) = &change.service
                    && let Some(s) = self.services.get_mut(service)
                {
                    s.drift.clear();
                }
                // A change of the lead's in the checkout resolves the
                // conflicts in the files it touched.
                if change.session == LEAD {
                    for s in self.services.values_mut() {
                        s.conflicts
                            .retain(|path| !change.files.iter().any(|f| &f.path == path));
                    }
                }
            }
            Event::ChangeUndone { id } => {
                if let Some(c) = self.changes.iter_mut().find(|c| &c.info.id == id) {
                    c.undone = true;
                    c.undone_at.get_or_insert(at);
                }
            }
            Event::CheckRecorded { check } => {
                if let Some(s) = self.services.get_mut(&check.service) {
                    s.drift.clear();
                }
                self.checks.push(Check {
                    info: check.clone(),
                    at,
                });
            }
            Event::ResourceKept { id, status, why } => {
                if let Some(r) = self.resources.get_mut(id) {
                    r.status = match status {
                        Kept::Kept => ResourceStatus::Kept,
                        Kept::Skipped => ResourceStatus::Skipped,
                    };
                    r.kept_why = why.clone();
                }
            }
            Event::StageChanged { service, stage } => {
                if let Some(s) = self.services.get_mut(service) {
                    s.stage = *stage;
                }
            }
            Event::NoteWritten { session } => {
                self.notes.insert(session.clone());
            }
            Event::DriftFound { service, files } => {
                if let Some(s) = self.services.get_mut(service) {
                    s.drift = files.clone();
                }
            }
            Event::Paused { .. } => self.paused = true,
            Event::Resumed { .. } => self.paused = false,
            Event::StintStarted { .. } => {
                self.stints += 1;
                self.stint_open = true;
            }
            Event::StintEnded { .. } => self.stint_open = false,
            Event::PermissionsSet { .. } => {}
            Event::AgentOptionSet { option, value, .. } => {
                self.agent_options.insert(option.clone(), value.clone());
            }
        }
        self.settle_resources();
    }

    /// Works out what each resource that is not kept is now: swapped once a
    /// check after a change for it has passed.
    fn settle_resources(&mut self) {
        let statuses: Vec<(String, ResourceStatus)> = self
            .resources
            .iter()
            .filter(|(_, r)| !matches!(r.status, ResourceStatus::Kept | ResourceStatus::Skipped))
            .map(|(id, _)| (id.clone(), self.swap_status(id)))
            .collect();
        for (id, status) in statuses {
            if let Some(r) = self.resources.get_mut(&id) {
                r.status = status;
            }
        }
    }

    fn swap_status(&self, resource: &str) -> ResourceStatus {
        let Some(change) = self
            .changes
            .iter()
            .rev()
            .find(|c| !c.undone && c.info.resource.as_deref() == Some(resource))
        else {
            return ResourceStatus::Found;
        };
        let service = change.info.service.as_deref().unwrap_or_default();
        let checked = self.checks.iter().any(|check| {
            check.info.service == service
                && check.at >= change.at
                && check.info.passed
                && check.info.why != CheckWhy::Baseline
        });
        match checked {
            true => ResourceStatus::Swapped,
            false => ResourceStatus::Changed,
        }
    }

    fn question_mut(&mut self, id: &str) -> Option<&mut Question> {
        self.questions.iter_mut().find(|q| q.info.id == id)
    }

    pub fn question(&self, id: &str) -> Option<&Question> {
        self.questions.iter().find(|q| q.info.id == id)
    }

    pub fn message(&self, id: &str) -> Option<&Message> {
        self.messages.iter().find(|m| m.info.id == id)
    }

    /// The questions still waiting for the developer.
    pub fn open_questions(&self) -> impl Iterator<Item = &Question> {
        self.questions.iter().filter(|q| q.open())
    }

    /// The resources of a service.
    pub fn resources_of<'a>(&'a self, service: &'a str) -> impl Iterator<Item = &'a Resource> {
        self.resources
            .values()
            .filter(move |r| r.info.service == service)
    }

    /// The service's latest baseline check.
    pub fn baseline(&self, service: &str) -> Option<&Check> {
        self.checks
            .iter()
            .rev()
            .find(|c| c.info.service == service && c.info.why == CheckWhy::Baseline)
    }

    /// The phase with id `id`, and where it is in the plan.
    pub fn phase(&self, id: &str) -> Option<(usize, &Phase)> {
        self.plan
            .as_ref()?
            .phases
            .iter()
            .enumerate()
            .find(|(_, p)| p.id == id)
    }

    /// The phase `service` is in, if it is in one.
    pub fn phase_of(&self, service: &str) -> Option<(usize, &Phase)> {
        self.plan.as_ref()?.phase_of(service)
    }

    pub fn phase_started(&self, id: &str) -> bool {
        self.phase_runs.contains_key(id)
    }

    pub fn phase_done(&self, id: &str) -> bool {
        self.phase_runs
            .get(id)
            .is_some_and(|run| run.done_at.is_some())
    }

    /// The phase that has started and is not done: there is one at most.
    pub fn current_phase(&self) -> Option<&Phase> {
        self.plan
            .as_ref()?
            .phases
            .iter()
            .find(|p| self.phase_started(&p.id) && !self.phase_done(&p.id))
    }

    /// The first phase that has not started.
    pub fn next_phase(&self) -> Option<&Phase> {
        self.plan
            .as_ref()?
            .phases
            .iter()
            .find(|p| !self.phase_started(&p.id))
    }

    /// Whether `service`'s phase has started: its session works then, in its
    /// worktree, until it is merged.
    pub fn moving(&self, service: &str) -> bool {
        self.phase_of(service)
            .is_some_and(|(_, p)| self.phase_started(&p.id))
    }

    /// The services a phase's checks cover: its own, and every earlier
    /// phase's.
    pub fn checked_in(&self, phase: &str) -> Vec<String> {
        let Some((index, _)) = self.phase(phase) else {
            return Vec::new();
        };
        self.plan.as_ref().map_or_else(Vec::new, |plan| {
            plan.phases[..=index]
                .iter()
                .flat_map(|p| p.services.iter().cloned())
                .collect()
        })
    }

    /// When the checkout last changed during `phase`: a change of the lead's
    /// (a merge is one), or its undoing.
    pub fn checkout_changed_at(&self, phase: &str) -> u64 {
        let started = self.phase_runs.get(phase).map_or(0, |r| r.started_at);
        self.changes
            .iter()
            .filter(|c| c.info.session == LEAD && c.at >= started)
            .map(|c| c.undone_at.unwrap_or(c.at).max(c.at))
            .max()
            .unwrap_or(started)
    }

    /// How `phase`'s checks stand since the checkout last changed.
    pub fn round(&self, phase: &str) -> Round {
        let since = self.checkout_changed_at(phase);
        let why = CheckWhy::Phase(phase.to_string());
        let mut missing = Vec::new();
        let mut failed = Vec::new();
        for service in self.checked_in(phase) {
            let last = self
                .checks
                .iter()
                .rev()
                .find(|c| c.info.service == service && c.info.why == why && c.at >= since);
            match last {
                None => missing.push(service),
                Some(check) if !check.info.passed => failed.push(service),
                Some(_) => {}
            }
        }
        match (missing.is_empty(), failed.is_empty()) {
            (false, _) => Round::Incomplete(missing),
            (true, false) => Round::Failed(failed),
            (true, true) => Round::Passed,
        }
    }

    /// Where a phase is.
    pub fn phase_status(&self, phase: &Phase) -> PhaseStatus {
        if self.phase_done(&phase.id) {
            return PhaseStatus::Done;
        }
        if !self.phase_started(&phase.id) {
            return PhaseStatus::Planned;
        }
        let services: Vec<&Service> = phase
            .services
            .iter()
            .filter_map(|name| self.services.get(name))
            .collect();
        if services.iter().any(|s| s.stage != Stage::Done) {
            return PhaseStatus::Running;
        }
        if services.iter().any(|s| !s.merged) {
            return PhaseStatus::Merging;
        }
        if self.services.values().any(|s| !s.conflicts.is_empty()) {
            return PhaseStatus::Integrating;
        }
        match self.round(&phase.id) {
            Round::Failed(_) => PhaseStatus::Integrating,
            Round::Incomplete(_) | Round::Passed => PhaseStatus::Verifying,
        }
    }

    /// The services that can move and that `plan` neither moves nor leaves
    /// for later: found after it was set, or left out of it.
    pub fn unplanned<'a>(&'a self, plan: &'a Plan) -> impl Iterator<Item = &'a str> + 'a {
        self.services
            .values()
            .filter(|s| s.info.cannot.is_none())
            .map(|s| s.info.name.as_str())
            .filter(move |name| !plan.moves(name) && !plan.later.iter().any(|l| l == name))
    }

    /// Whether the migration is over: the developer marked it complete, or
    /// every phase of the plan is done and the plan has a place for every
    /// service that can move (one left out is not done with).
    pub fn finished(&self) -> bool {
        self.completed.is_some()
            || self.plan.as_ref().is_some_and(|plan| {
                !plan.phases.is_empty()
                    && plan.phases.iter().all(|p| self.phase_done(&p.id))
                    && self.unplanned(plan).next().is_none()
            })
    }

    /// The services that can move and have not: in phases not done, left for
    /// later, or in no phase.
    pub fn not_moved(&self) -> Vec<&str> {
        self.services
            .values()
            .filter(|s| s.info.cannot.is_none())
            .filter(|s| {
                !self
                    .phase_of(&s.info.name)
                    .is_some_and(|(_, p)| self.phase_done(&p.id))
            })
            .map(|s| s.info.name.as_str())
            .collect()
    }

    /// Whether `session` names a session this migration can have.
    pub fn is_session(&self, session: &str) -> bool {
        session == LEAD || self.services.contains_key(session)
    }

    /// What is waiting to be given to `session` in its next prompt: answers
    /// to its questions, messages to it, and replies to its asks.
    pub fn undelivered(&self, session: &str) -> Undelivered<'_> {
        let mut out = Undelivered::default();
        for q in &self.questions {
            if q.info.session == session
                && q.answer.is_some()
                && !self.delivered.contains(&format!("answer:{}", q.info.id))
                // The plan's approval is the record's to act on, not news to
                // the lead; a change asked for is.
                && !(q.info.kind == QuestionKind::Plan
                    && q.answer.as_ref().and_then(|a| a.option.as_deref()) == Some(PLAN_APPROVE))
            {
                out.answers.push(q);
            }
        }
        for m in &self.messages {
            if m.info.to == session && !self.delivered.contains(&format!("message:{}", m.info.id)) {
                out.messages.push(m);
            }
            if m.info.from == session
                && m.reply.is_some()
                && !self.delivered.contains(&format!("reply:{}", m.info.id))
            {
                out.replies.push(m);
            }
        }
        out
    }

    /// Whether `session` is waiting: on an answer to one of its questions, or
    /// a reply to one of its asks.
    pub fn waiting(&self, session: &str) -> bool {
        self.questions
            .iter()
            .any(|q| q.info.session == session && q.open())
            || self
                .messages
                .iter()
                .any(|m| m.info.from == session && m.awaiting_reply())
    }

    /// Whether a question for the developer holds everything up.
    pub fn blocked(&self) -> bool {
        self.open_questions()
            .any(|q| q.info.blocks == Blocks::Migration)
    }
}

/// What a session has to be told: see [`Record::undelivered`].
#[derive(Default, Debug)]
pub struct Undelivered<'a> {
    pub answers: Vec<&'a Question>,
    pub messages: Vec<&'a Message>,
    pub replies: Vec<&'a Message>,
}

impl Undelivered<'_> {
    pub fn is_empty(&self) -> bool {
        self.answers.is_empty() && self.messages.is_empty() && self.replies.is_empty()
    }

    /// The keys that mark these delivered (see [`Event::Delivered`]).
    pub fn keys(&self) -> Vec<String> {
        let mut keys = Vec::new();
        keys.extend(self.answers.iter().map(|q| format!("answer:{}", q.info.id)));
        keys.extend(
            self.messages
                .iter()
                .map(|m| format!("message:{}", m.info.id)),
        );
        keys.extend(self.replies.iter().map(|m| format!("reply:{}", m.info.id)));
        keys
    }
}

// ---- the rules ------------------------------------------------------------
//
// What a session reports, checked before it is kept. Each returns the events
// to append, or why not, in words an agent can act on.

impl Record {
    fn own_service(&self, session: &str, what: &str) -> Result<&Service, String> {
        if session == LEAD {
            return Err(format!(
                "the lead session cannot {what}; do this in the service's own session"
            ));
        }
        self.services
            .get(session)
            .ok_or_else(|| format!("service {session:?} not found in the migration record"))
    }

    /// The lead reports a service.
    pub fn service_found(
        &self,
        session: &str,
        mut info: ServiceInfo,
    ) -> Result<Vec<Event>, String> {
        // A domain is what services are grouped by: "Accounts " is "Accounts".
        info.domain = info
            .domain
            .map(|d| d.trim().to_string())
            .filter(|d| !d.is_empty());
        if session != LEAD {
            return Err(
                "only the lead session can report services; notify it with `tell` if you discovered one"
                    .to_string(),
            );
        }
        check_name(&info.name)?;
        if info.name == LEAD {
            return Err(format!(
                "{LEAD:?} is reserved and cannot be used as a service name"
            ));
        }
        if info.root.trim().is_empty() || Path::new(&info.root).is_absolute() {
            return Err("`root` must be a non-empty path relative to the app root".into());
        }
        Ok(vec![Event::ServiceFound { service: info }])
    }

    /// A session reports a resource: the lead any service's, a service's
    /// session its own.
    pub fn resource_found(
        &self,
        session: &str,
        mut info: ResourceInfo,
    ) -> Result<Vec<Event>, String> {
        if session != LEAD && session != info.service {
            return Err(format!(
                "resources for {:?} can only be reported by its own session or the lead session",
                info.service
            ));
        }
        if !self.services.contains_key(&info.service) {
            return Err(format!(
                "service {:?} not found; report it with `service_found` first",
                info.service
            ));
        }
        if info.kind.trim().is_empty() {
            return Err("`kind` is required (e.g. postgres, kafka, s3, redis)".into());
        }
        if info.fit != Fit::None && info.encore_kind.is_none() {
            return Err(
                "`encore_kind` is required when the resource has an Encore counterpart".into(),
            );
        }
        if info.id.is_empty() {
            let name = info
                .encore_name
                .clone()
                .unwrap_or_else(|| info.kind.clone());
            info.id = format!("{}/{}/{}", info.service, info.kind, name);
        }
        Ok(vec![Event::ResourceFound { resource: info }])
    }

    /// What every plan holds to: each service in it is one the lead found,
    /// that can move, once; every one that can move is in it, in a phase or
    /// in `later`; no phase is empty.
    fn check_plan(&self, plan: &Plan) -> Result<(), String> {
        let mut seen = BTreeSet::new();
        for (i, phase) in plan.phases.iter().enumerate() {
            if phase.services.is_empty() {
                return Err(format!("phase {} has no services", i + 1));
            }
        }
        for name in plan.services().chain(&plan.later) {
            let service = self
                .services
                .get(name)
                .ok_or_else(|| format!("service {name:?} not found; report it first"))?;
            if let Some(why) = &service.info.cannot {
                return Err(format!(
                    "{name:?} cannot be migrated ({why}) and cannot be included in the plan"
                ));
            }
            if !seen.insert(name) {
                return Err(format!("{name:?} appears more than once in the plan"));
            }
        }
        let left: Vec<&str> = self.unplanned(plan).collect();
        if !left.is_empty() {
            return Err(format!(
                "{} must be assigned to a phase or listed in `later`",
                left.join(", ")
            ));
        }
        for (name, requests) in &plan.smoke {
            if !plan.moves(name) {
                return Err(format!(
                    "smoke requests specified for {name:?}, which is not in any migration phase"
                ));
            }
            check_smoke(requests)?;
        }
        let mut kept = BTreeSet::new();
        for id in &plan.keep {
            if !kept.insert(id) {
                return Err(format!("{id} is listed more than once in `keep`"));
            }
            let r = self
                .resources
                .get(id)
                .ok_or_else(|| format!("resource {id:?} not found"))?;
            if r.status == ResourceStatus::Swapped {
                return Err(format!(
                    "{id} is already migrated to Encore and cannot be marked as kept"
                ));
            }
            // Kept as its service's phase starts: once that has, its session
            // may be changing it already.
            let started = plan
                .phases
                .iter()
                .find(|p| p.services.contains(&r.info.service))
                .is_some_and(|p| self.phase_started(&p.id));
            if started && r.status != ResourceStatus::Kept {
                return Err(format!(
                    "{} has already started migrating; {id} can no longer be marked as kept",
                    r.info.service
                ));
            }
        }
        Ok(())
    }

    /// `plan`, keeping what the developer kept as its phase started: that
    /// stays kept whether a later plan lists it or not, as its session has
    /// left it as it is.
    fn with_kept(&self, mut plan: Plan) -> Plan {
        for r in self.resources.values() {
            let kept = r.status == ResourceStatus::Kept && r.kept_why == KEPT_BY_DEVELOPER;
            if kept && !plan.keep.contains(&r.info.id) {
                plan.keep.push(r.info.id.clone());
            }
        }
        plan
    }

    /// What the developer keeps of a phase's services, kept as the phase
    /// starts: their sessions then leave those resources as they are.
    fn kept_on_start(&self, plan: &Plan, phase: &str) -> Vec<Event> {
        let Some(phase) = plan.phases.iter().find(|p| p.id == phase) else {
            return Vec::new();
        };
        plan.keep
            .iter()
            .filter_map(|id| self.resources.get(id))
            .filter(|r| phase.services.contains(&r.info.service))
            .filter(|r| !matches!(r.status, ResourceStatus::Kept | ResourceStatus::Skipped))
            .map(|r| Event::ResourceKept {
                id: r.info.id.clone(),
                status: Kept::Kept,
                why: KEPT_BY_DEVELOPER.to_string(),
            })
            .collect()
    }

    /// The lead proposes a plan; it becomes the plan question.
    pub fn propose_plan(&self, session: &str, mut plan: Plan) -> Result<Vec<Event>, String> {
        if session != LEAD {
            return Err("only the lead session can propose a plan".into());
        }
        if plan.phases.is_empty() {
            return Err("plan must include at least one phase (`phases` is empty)".into());
        }
        self.check_plan(&plan)?;
        for phase in &mut plan.phases {
            phase.id = new_id("ph");
        }
        // The open plan question is replaced by the new one.
        let id = new_id("q");
        let mut events: Vec<Event> = self
            .open_questions()
            .filter(|q| q.info.kind == QuestionKind::Plan)
            .map(|q| Event::QuestionReplaced {
                id: q.info.id.clone(),
                by: id.clone(),
            })
            .collect();
        events.push(Event::PlanProposed {
            plan: plan.clone(),
            question: id.clone(),
        });
        events.push(Event::QuestionAsked {
            question: QuestionInfo {
                irreversible: false,
                replaces: None,
                id,
                kind: QuestionKind::Plan,
                session: LEAD.to_string(),
                service: None,
                resource: None,
                title: "Which services do you want to migrate, and in which phases?".to_string(),
                body: plan_body(self, &plan),
                options: vec![
                    Choice {
                        id: PLAN_APPROVE.to_string(),
                        label: format!("Start phase 1 ({})", plan.phases[0].services.join(", ")),
                        detail: "Approve and start this plan".to_string(),
                        suggested: true,
                    },
                    Choice {
                        id: "change".to_string(),
                        label: "Change the plan".to_string(),
                        detail: "Describe your changes and the lead session will revise the plan"
                            .to_string(),
                        suggested: false,
                    },
                ],
                blocks: Blocks::Migration,
            },
        });
        Ok(events)
    }

    /// The developer sets the plan. Before one is approved this approves it,
    /// and starts its first phase; after, it changes the phases that have not
    /// started, which stay behind those that have.
    pub fn set_plan(&self, plan: Plan, by: &str, from: &str) -> Result<Vec<Event>, String> {
        if plan.phases.is_empty() {
            return Err("plan must include at least one phase".into());
        }
        let mut plan = self.with_kept(plan);
        self.check_plan(&plan)?;
        let current = self.plan.as_ref();
        let started: Vec<&Phase> = current
            .map(|p| {
                p.phases
                    .iter()
                    .filter(|p| self.phase_started(&p.id))
                    .collect()
            })
            .unwrap_or_default();
        for (i, phase) in started.iter().enumerate() {
            match plan.phases.get(i) {
                Some(p) if p.id == phase.id && p.services == phase.services => {}
                _ => {
                    return Err(format!(
                        "phase {} has already started and cannot be modified or reordered",
                        i + 1
                    ));
                }
            }
        }
        // The phases that have not started keep their ids; a new one gets one.
        let mut ids = BTreeSet::new();
        for (i, phase) in plan.phases.iter_mut().enumerate() {
            let fresh = i >= started.len()
                && (phase.id.is_empty()
                    || self.phase_started(&phase.id)
                    || ids.contains(&phase.id));
            if fresh {
                phase.id = new_id("ph");
            }
            ids.insert(phase.id.clone());
        }
        // Smoke requests not sent are the ones known: the lead's proposal's,
        // and the plan's over them. A service that waited (`later`) keeps the
        // lead's for when it moves.
        if plan.smoke.is_empty() {
            let proposed = self.proposed.as_ref().map(|(p, _)| &p.smoke);
            for known in proposed.into_iter().chain(current.map(|p| &p.smoke)) {
                plan.smoke.extend(known.clone());
            }
        }
        let moves: BTreeSet<String> = plan.services().cloned().collect();
        plan.smoke.retain(|name, _| moves.contains(name));
        // A phase's reason is the lead's, for the services it grouped: kept
        // while they are the ones in it, and dropped once they are not.
        let proposed: Vec<&Phase> = self
            .proposed
            .iter()
            .flat_map(|(p, _)| &p.phases)
            .chain(current.iter().flat_map(|p| &p.phases))
            .collect();
        for phase in &mut plan.phases {
            phase.why = proposed
                .iter()
                .find(|p| p.services == phase.services && !p.why.is_empty())
                .map(|p| p.why.clone())
                .unwrap_or_default();
        }

        let approving = current.is_none();
        let mut events: Vec<Event> = self
            .open_questions()
            .filter(|q| q.info.kind == QuestionKind::Plan)
            .map(|q| Event::QuestionAnswered {
                id: q.info.id.clone(),
                answer: Answer {
                    option: Some(PLAN_APPROVE.to_string()),
                    text: "Set by the developer".to_string(),
                    by: by.to_string(),
                    from: from.to_string(),
                },
            })
            .collect();
        let first = plan.phases[0].id.clone();
        let kept = if approving {
            self.kept_on_start(&plan, &first)
        } else {
            Vec::new()
        };
        events.push(Event::PlanSet {
            plan,
            by: by.to_string(),
        });
        if approving {
            events.extend(kept);
            events.push(Event::PhaseStarted {
                phase: first,
                by: by.to_string(),
            });
        }
        Ok(events)
    }

    /// The developer marks the migration complete as it stands, with no
    /// phase under way: services that have not moved stay as they are. A
    /// pause ends with it: there is nothing left to hold.
    pub fn complete(&self, by: &str) -> Result<Vec<Event>, String> {
        if self.started_at.is_none() {
            return Err("no migration has been started".into());
        }
        if self.completed.is_some() {
            return Ok(Vec::new());
        }
        if let Some(current) = self.current_phase() {
            let n = self.phase(&current.id).map_or(0, |(i, _)| i + 1);
            return Err(format!(
                "phase {n} is still in progress; wait for it to finish before marking the migration complete"
            ));
        }
        let mut events = Vec::new();
        if self.paused {
            events.push(Event::Resumed { by: by.to_string() });
        }
        events.push(Event::MigrationCompleted { by: by.to_string() });
        Ok(events)
    }

    /// The developer starts the next phase, once the one before it is done.
    /// `phase`, if given, is the one they mean: refused if it is not next.
    pub fn start_phase(&self, phase: Option<&str>, by: &str) -> Result<Vec<Event>, String> {
        let plan = self
            .plan
            .as_ref()
            .ok_or("no migration plan set yet; approve a plan first")?;
        if let Some(current) = self.current_phase() {
            let n = plan
                .phases
                .iter()
                .position(|p| p.id == current.id)
                .unwrap_or(0)
                + 1;
            return Err(format!(
                "phase {n} is still in progress; wait for it to finish before starting the next phase"
            ));
        }
        let next = self
            .next_phase()
            .ok_or("all phases have already been started")?;
        let n = plan
            .phases
            .iter()
            .position(|p| p.id == next.id)
            .unwrap_or(0)
            + 1;
        if let Some(id) = phase
            && id != next.id
        {
            return Err(format!(
                "{id} is not the next phase; expected phase {n} ({})",
                next.id
            ));
        }
        let mut events = self.kept_on_start(plan, &next.id);
        events.push(Event::PhaseStarted {
            phase: next.id.clone(),
            by: by.to_string(),
        });
        Ok(events)
    }

    /// A session asks the developer.
    pub fn ask_developer(
        &self,
        session: &str,
        mut question: QuestionInfo,
    ) -> Result<Vec<Event>, String> {
        if !self.is_session(session) {
            return Err(format!("session {session:?} not found"));
        }
        if question.title.trim().is_empty() {
            return Err("question `title` is required".into());
        }
        if question.options.len() > 4 {
            return Err(
                "a question can have at most 4 options (free-text answers are always allowed)"
                    .into(),
            );
        }
        for (i, choice) in question.options.iter_mut().enumerate() {
            if choice.id.is_empty() {
                choice.id = (i + 1).to_string();
            }
        }
        if let Some(resource) = &question.resource
            && !self.resources.contains_key(resource)
        {
            return Err(format!("resource {resource:?} not found"));
        }
        question.id = new_id("q");
        question.kind = QuestionKind::Agent;
        question.session = session.to_string();
        if question.service.is_none() && session != LEAD {
            question.service = Some(session.to_string());
        }
        Ok(vec![Event::QuestionAsked { question }])
    }

    /// The developer answers a question.
    pub fn answer(&self, id: &str, answer: Answer) -> Result<Vec<Event>, String> {
        let question = self
            .question(id)
            .ok_or_else(|| format!("question {id:?} not found"))?;
        if let Some(by) = &question.replaced_by {
            return Err(format!("question {id} was replaced by {by}"));
        }
        if question.answer.is_some() {
            return Err(format!("question {id} has already been answered"));
        }
        if let Some(option) = &answer.option {
            if !question.info.options.iter().any(|c| &c.id == option) {
                return Err(format!("question {id} has no option {option:?}"));
            }
        } else if answer.text.trim().is_empty() {
            return Err("answer must select an option or include text".into());
        }
        let mut events = vec![Event::QuestionAnswered {
            id: id.to_string(),
            answer: answer.clone(),
        }];
        if question.info.kind == QuestionKind::Plan
            && answer.option.as_deref() == Some(PLAN_APPROVE)
            && let Some((plan, _)) = &self.proposed
        {
            let plan = self.with_kept(plan.clone());
            events.push(Event::PlanSet {
                plan: plan.clone(),
                by: answer.by.clone(),
            });
            if let (None, Some(first)) = (&self.plan, plan.phases.first()) {
                events.extend(self.kept_on_start(&plan, &first.id));
                events.push(Event::PhaseStarted {
                    phase: first.id.clone(),
                    by: answer.by.clone(),
                });
            }
        }
        Ok(events)
    }

    /// The developer gives an answered question a new answer: it is asked
    /// again and answered at once, replacing it. The session that asked is
    /// given the new answer as news (see [`Record::undelivered`]).
    pub fn change_answer(&self, id: &str, answer: Answer) -> Result<Vec<Event>, String> {
        let question = self
            .question(id)
            .ok_or_else(|| format!("question {id:?} not found"))?;
        if let Some(by) = &question.replaced_by {
            return Err(format!(
                "question {id} was replaced by {by}; update {by} instead"
            ));
        }
        let Some(old) = &question.answer else {
            return Err(format!(
                "question {id} has not been answered yet; answer it first"
            ));
        };
        match question.info.kind {
            QuestionKind::Agent => {}
            QuestionKind::Plan => {
                return Err(
                    "update the plan directly instead of changing the plan question's answer"
                        .into(),
                );
            }
            QuestionKind::Stalled => {
                return Err(format!(
                    "question {id} was for a stall that has already been resolved"
                ));
            }
        }
        if question.info.irreversible {
            return Err(format!(
                "question {id}'s answer is irreversible and cannot be changed"
            ));
        }
        if old.option.is_some() && old.option == answer.option && old.text == answer.text.trim() {
            return Err(format!("question {id} already has that answer"));
        }
        let mut info = question.info.clone();
        info.id = new_id("q");
        info.replaces = Some(id.to_string());
        let mut events = vec![
            Event::QuestionAsked {
                question: info.clone(),
            },
            Event::QuestionReplaced {
                id: id.to_string(),
                by: info.id.clone(),
            },
        ];
        let mut record = self.clone();
        for event in &events {
            record.apply(&Line {
                at: self.updated_at,
                event: event.clone(),
            });
        }
        events.extend(record.answer(&info.id, answer)?);
        Ok(events)
    }

    /// A session asks or tells another one.
    pub fn send(
        &self,
        from: &str,
        to: &str,
        kind: MessageKind,
        text: String,
    ) -> Result<Vec<Event>, String> {
        if from == to {
            return Err("a session cannot send a message to itself".into());
        }
        if !self.is_session(to) {
            return Err(format!(
                "session {to:?} not found; expected \"lead\" or one of: {}",
                self.services.keys().cloned().collect::<Vec<_>>().join(", ")
            ));
        }
        if text.trim().is_empty() {
            return Err("message text cannot be empty".into());
        }
        // An ask made while answering one is one deeper than it.
        let depth = self
            .messages
            .iter()
            .filter(|m| m.info.to == from && m.awaiting_reply())
            .map(|m| m.info.depth + 1)
            .max()
            .unwrap_or(0);
        if kind == MessageKind::Ask && depth >= MAX_ASK_DEPTH {
            return Err(format!(
                "agent-to-agent question nesting limit ({MAX_ASK_DEPTH}) reached; use \
                 `ask_developer` instead"
            ));
        }
        Ok(vec![Event::MessageSent {
            message: MessageInfo {
                id: new_id("m"),
                from: from.to_string(),
                to: to.to_string(),
                kind,
                text,
                depth,
            },
        }])
    }

    /// A session replies to an ask.
    pub fn reply(&self, session: &str, id: &str, reply: String) -> Result<Vec<Event>, String> {
        let message = self
            .message(id)
            .ok_or_else(|| format!("message {id:?} not found"))?;
        if message.info.to != session {
            return Err(format!("message {id} was not addressed to this session"));
        }
        if message.info.kind != MessageKind::Ask {
            return Err(format!("message {id} does not expect a reply"));
        }
        if message.reply.is_some() {
            return Err(format!("message {id} has already been replied to"));
        }
        Ok(vec![Event::MessageReplied {
            id: id.to_string(),
            reply,
        }])
    }

    /// A session records a change it made. The files and snapshots are the
    /// daemon's, given here.
    pub fn record_change(&self, session: &str, change: ChangeInfo) -> Result<Vec<Event>, String> {
        if session == LEAD {
            return self.record_integration(change);
        }
        let service = self.own_service(session, "record changes")?;
        if service.stage < Stage::Running {
            return Err(format!(
                "{} has not started migrating yet; wait until its phase begins before recording changes",
                service.info.name
            ));
        }
        if let Some(resource) = &change.resource {
            let r = self
                .resources
                .get(resource)
                .ok_or_else(|| format!("resource {resource:?} not found; report it first"))?;
            if r.info.service != session {
                return Err(format!("{resource} does not belong to this service"));
            }
            if matches!(r.status, ResourceStatus::Kept | ResourceStatus::Skipped) {
                return Err(format!(
                    "{resource} is marked as kept and should not be modified"
                ));
            }
            match r.info.fit {
                Fit::None => {
                    return Err(format!("{resource} has no Encore equivalent to migrate to"));
                }
                Fit::Incompatible => {
                    let decided = self.questions.iter().any(|q| {
                        q.info.resource.as_deref() == Some(resource) && q.answer.is_some()
                    });
                    if !decided {
                        return Err(format!(
                            "{resource} is not directly compatible; ask the developer how to proceed \
                             using `ask_developer` (with `resource`) before changing it"
                        ));
                    }
                }
                Fit::Compatible => {}
            }
        }
        if change.summary.trim().is_empty() {
            return Err("change `summary` is required".into());
        }
        Ok(vec![Event::ChangeRecorded {
            change: ChangeInfo {
                id: new_id("c"),
                session: session.to_string(),
                service: Some(session.to_string()),
                ..change
            },
        }])
    }

    /// The lead records a change in the checkout: only while it integrates a
    /// phase (a merge's conflicts, or checks that failed after it).
    fn record_integration(&self, change: ChangeInfo) -> Result<Vec<Event>, String> {
        let integrating = self
            .current_phase()
            .is_some_and(|p| self.phase_status(p) == PhaseStatus::Integrating);
        if !integrating {
            return Err(
                "the lead session can only record code changes while integrating a phase \
                 (resolving merge conflicts or fixing failed phase checks)"
                    .into(),
            );
        }
        if change.resource.is_some() {
            return Err(
                "resource migrations must be recorded in the owning service's session".into(),
            );
        }
        if change.summary.trim().is_empty() {
            return Err("change `summary` is required".into());
        }
        Ok(vec![Event::ChangeRecorded {
            change: ChangeInfo {
                id: new_id("c"),
                session: LEAD.to_string(),
                service: None,
                ..change
            },
        }])
    }

    /// A session keeps or skips one of its resources.
    pub fn keep(
        &self,
        session: &str,
        resource: &str,
        status: Kept,
        why: String,
    ) -> Result<Vec<Event>, String> {
        self.own_service(session, "keep resources")?;
        let r = self
            .resources
            .get(resource)
            .ok_or_else(|| format!("resource {resource:?} not found"))?;
        if r.info.service != session {
            return Err(format!("{resource} does not belong to this service"));
        }
        if r.status == ResourceStatus::Swapped {
            return Err(format!(
                "{resource} has already been migrated; revert that change first"
            ));
        }
        if r.status == ResourceStatus::Kept && r.kept_why == KEPT_BY_DEVELOPER {
            return Err(format!(
                "the developer marked {resource} as kept; do not change its status"
            ));
        }
        // What the developer was asked about is kept only if they said so.
        if r.info.fit == Fit::Incompatible
            && !self
                .questions
                .iter()
                .any(|q| q.info.resource.as_deref() == Some(resource) && q.answer.is_some())
        {
            return Err(format!(
                "{resource} requires developer approval; ask with `ask_developer` before marking it as kept"
            ));
        }
        if why.trim().is_empty() {
            return Err("`why` is required".into());
        }
        Ok(vec![Event::ResourceKept {
            id: resource.to_string(),
            status,
            why,
        }])
    }

    /// A session moves its service on to its next stage.
    pub fn advance(&self, session: &str) -> Result<Vec<Event>, String> {
        let service = self.own_service(session, "move a service on")?;
        let name = &service.info.name;
        let next = service
            .stage
            .next()
            .ok_or_else(|| format!("{name} is done"))?;
        match next {
            Stage::Running => {
                if !self.plan.as_ref().is_some_and(|p| p.moves(name)) {
                    return Err(format!("{name} is not in any phase of the plan"));
                }
                if !self.moving(name) {
                    return Err(format!("{name}'s phase has not started"));
                }
            }
            Stage::Swapping => match self.baseline(name) {
                Some(check) if check.info.passed => {}
                Some(_) => {
                    return Err(format!(
                        "{name}'s baseline check failed; fix the issue or ask the developer"
                    ));
                }
                None => {
                    return Err(format!(
                        "{name} has no baseline check yet; run `check` first"
                    ));
                }
            },
            Stage::Verifying => {
                let left: Vec<&str> = self
                    .resources_of(name)
                    .filter(|r| {
                        !matches!(
                            r.status,
                            ResourceStatus::Swapped
                                | ResourceStatus::Kept
                                | ResourceStatus::Skipped
                        )
                    })
                    .map(|r| r.info.id.as_str())
                    .collect();
                if !left.is_empty() {
                    return Err(format!(
                        "all resources must be migrated, kept, or skipped before advancing; remaining: {}",
                        left.join(", ")
                    ));
                }
            }
            Stage::Done => {
                let last_change = self
                    .changes
                    .iter()
                    .filter(|c| c.info.service.as_deref() == Some(name.as_str()))
                    .map(|c| c.at)
                    .max()
                    .unwrap_or(0);
                let verified = self.checks.iter().any(|c| {
                    c.info.service == *name
                        && c.info.why == CheckWhy::Verify
                        && c.info.passed
                        && c.at >= last_change
                });
                if !verified {
                    return Err(format!(
                        "{name} needs a passing verify check after its latest change"
                    ));
                }
            }
            Stage::Found => unreachable!("no stage moves back to found"),
        }
        Ok(vec![Event::StageChanged {
            service: name.clone(),
            stage: next,
        }])
    }

    /// A session sets its service's smoke requests.
    pub fn set_smoke(&self, session: &str, requests: Vec<Smoke>) -> Result<Vec<Event>, String> {
        let service = self.own_service(session, "set smoke requests")?;
        check_smoke(&requests)?;
        Ok(vec![Event::SmokeSet {
            service: service.info.name.clone(),
            requests,
        }])
    }
}

fn check_name(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= 63
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    match ok {
        true => Ok(()),
        false => Err(format!(
            "{name:?} is not a valid service name; use 1-63 ASCII letters, digits, '-', or '_'"
        )),
    }
}

fn check_smoke(requests: &[Smoke]) -> Result<(), String> {
    for r in requests {
        if !r.path.starts_with('/') {
            return Err(format!(
                "smoke request path {:?} must start with '/'",
                r.path
            ));
        }
        if !(100..600).contains(&r.status) {
            return Err(format!("{} is not a valid HTTP status code", r.status));
        }
    }
    Ok(())
}

/// The plan question's body: the plan, as the developer reads it.
fn plan_body(record: &Record, plan: &Plan) -> String {
    let mut out = String::from(
        "Migrate in phases: services in each phase run in parallel in separate git worktrees, \
         then merge into your checkout and are verified together.\n\n",
    );
    for (i, phase) in plan.phases.iter().enumerate() {
        out.push_str(&format!("**Phase {}**", i + 1));
        if !phase.why.is_empty() {
            out.push_str(&format!(" — {}", phase.why));
        }
        out.push_str("\n\n");
        for name in &phase.services {
            let uses: Vec<String> = record
                .resources_of(name)
                .map(|r| match r.info.fit {
                    Fit::Compatible => r.info.kind.clone(),
                    Fit::Incompatible => format!("{} (not compatible)", r.info.kind),
                    Fit::None => format!("{} (stays)", r.info.kind),
                })
                .collect();
            let smoke = plan.smoke.get(name).map_or(0, Vec::len);
            out.push_str(&format!(
                "- {name} — uses {}; {smoke} smoke request{}\n",
                if uses.is_empty() {
                    "nothing to swap".to_string()
                } else {
                    uses.join(", ")
                },
                if smoke == 1 { "" } else { "s" },
            ));
        }
        out.push('\n');
    }
    if !plan.later.is_empty() {
        out.push_str(&format!("Later: {}\n", plan.later.join(", ")));
    }
    let cannot: Vec<String> = record
        .services
        .values()
        .filter_map(|s| {
            s.info
                .cannot
                .as_ref()
                .map(|why| format!("{} ({why})", s.info.name))
        })
        .collect();
    if !cannot.is_empty() {
        out.push_str(&format!("\nCan't migrate: {}\n", cannot.join(", ")));
    }
    out
}

// ---- the journal on disk ----------------------------------------------------

/// Makes a file read-only, or not, if it is there.
fn set_read_only(path: &Path, read_only: bool) -> std::io::Result<()> {
    let mut permissions = match std::fs::metadata(path) {
        Ok(meta) => meta.permissions(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    if permissions.readonly() == read_only {
        return Ok(());
    }
    // Only the owner's write bit: what `set_readonly(false)` would give
    // everyone.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = permissions.mode();
        permissions.set_mode(match read_only {
            true => mode & !0o222,
            false => mode | 0o200,
        });
    }
    #[cfg(not(unix))]
    permissions.set_readonly(read_only);
    std::fs::set_permissions(path, permissions)
}

/// The record's files in a checkout.
pub struct Journal {
    dir: PathBuf,
}

const README: &str = "\
# Migration record

This folder is written by `encore migrate`: the record of moving this app's
services onto Encore's Infra SDK — what was found, decided, asked and
changed, and why. It is meant to be committed, so that a teammate or a
reviewer can read it, and so that the migration can continue from any
checkout.

- `journal.jsonl` — every event, one per line, appended. The source of truth.
  When two branches have both added lines, keep both sides' lines: the
  migration is read in time order.
- `notes/` — each agent session's working notes.

Don't edit `journal.jsonl` by hand: it is read-only, and the migration
pauses when it changes outside it. It holds no secret values.
";

impl Journal {
    pub fn at(app_root: &Path) -> Self {
        Self { dir: dir(app_root) }
    }

    fn path(&self) -> PathBuf {
        self.dir.join("journal.jsonl")
    }

    /// Whether a migration has been started here.
    pub fn exists(&self) -> bool {
        self.path().exists()
    }

    /// Every line of the journal. A line that does not parse — a merge
    /// conflict's marker, a line from a newer version — is skipped and said
    /// so in the log.
    pub fn read(&self) -> std::io::Result<Vec<Line>> {
        let text = match std::fs::read_to_string(self.path()) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err),
        };
        Ok(text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .filter_map(|line| match serde_json::from_str::<Line>(line) {
                Ok(line) => Some(line),
                Err(err) => {
                    tracing::warn!("migration journal: skipped a line: {err}");
                    None
                }
            })
            .collect())
    }

    /// What the journal holds now, in a word: a hash of its text, the same
    /// for the same text (0 when there is none). What the runner last read
    /// or wrote, compared with this, says whether something else changed it.
    pub fn fingerprint(&self) -> std::io::Result<u64> {
        Ok(Self::hash(&self.text()?))
    }

    /// The fingerprint of a journal's text.
    pub fn hash(text: &[u8]) -> u64 {
        use std::hash::{Hash as _, Hasher as _};
        if text.is_empty() {
            return 0;
        }
        let mut hasher = std::hash::DefaultHasher::new();
        text.hash(&mut hasher);
        hasher.finish()
    }

    /// The journal's text as it is, empty when there is none.
    pub fn text(&self) -> std::io::Result<Vec<u8>> {
        match std::fs::read(self.path()) {
            Ok(text) => Ok(text),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(err) => Err(err),
        }
    }

    /// Appends lines, creating the folder and its README the first time,
    /// and returns the text appended. The journal is left read-only, so that
    /// an edit by hand or by an agent fails rather than slips in: only the
    /// runner writes it.
    pub fn append(&self, lines: &[Line]) -> std::io::Result<String> {
        if lines.is_empty() {
            return Ok(String::new());
        }
        std::fs::create_dir_all(self.dir.join("notes"))?;
        let readme = self.dir.join("README.md");
        if !readme.exists() {
            std::fs::write(readme, README)?;
        }
        let mut text = String::new();
        for line in lines {
            text.push_str(&serde_json::to_string(line).map_err(std::io::Error::other)?);
            text.push('\n');
        }
        let path = self.path();
        set_read_only(&path, false)?;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)?;
        file.write_all(text.as_bytes())?;
        file.sync_data()?;
        set_read_only(&path, true)?;
        Ok(text)
    }

    /// A session's notes.
    pub fn notes(&self, session: &str) -> String {
        self.notes_path(session)
            .and_then(|path| std::fs::read_to_string(path).ok())
            .unwrap_or_default()
    }

    pub fn write_notes(&self, session: &str, notes: &str) -> std::io::Result<()> {
        let path = self.notes_path(session).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("the session {session:?} can't name a notes file"),
            )
        })?;
        std::fs::create_dir_all(self.dir.join("notes"))?;
        std::fs::write(path, notes)
    }

    /// A session's notes file, when its name can be one.
    fn notes_path(&self, session: &str) -> Option<PathBuf> {
        let session = path_component("a session's name", session).ok()?;
        Some(self.dir.join("notes").join(format!("{session}.md")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(at: u64, event: Event) -> Line {
        Line { at, event }
    }

    fn service(name: &str) -> ServiceInfo {
        ServiceInfo {
            name: name.to_string(),
            root: format!("services/{name}"),
            language: "typescript".to_string(),
            framework: "express".to_string(),
            start: "node index.js".to_string(),
            port: Some(3000),
            depends_on: Vec::new(),
            cannot: None,
            domain: None,
        }
    }

    fn resource(service: &str, kind: &str, fit: Fit) -> ResourceInfo {
        ResourceInfo {
            id: String::new(),
            service: service.to_string(),
            kind: kind.to_string(),
            library: String::new(),
            locations: vec!["src/db.ts:4".into()],
            encore_kind: (fit != Fit::None).then(|| "database".to_string()),
            encore_name: Some(service.to_string()),
            fit,
            why: String::new(),
        }
    }

    /// Applies what a rule returned, a millisecond after the last event.
    fn take(
        record: &mut Record,
        lines: &mut Vec<Line>,
        rule: impl FnOnce(&Record) -> Result<Vec<Event>, String>,
    ) {
        for event in rule(record).expect("the rule allows it") {
            let l = line(lines.len() as u64 + 1, event);
            record.apply(&l);
            lines.push(l);
        }
    }

    /// A record with `orders` found, planned and running, using a compatible
    /// Postgres and an incompatible Kafka.
    fn running() -> (Record, Vec<Line>) {
        let mut r = Record::default();
        let mut lines = Vec::new();
        take(&mut r, &mut lines, |r| {
            r.service_found(LEAD, service("orders"))
        });
        take(&mut r, &mut lines, |r| {
            r.resource_found(LEAD, resource("orders", "postgres", Fit::Compatible))
        });
        take(&mut r, &mut lines, |r| {
            r.resource_found(LEAD, resource("orders", "kafka", Fit::Incompatible))
        });
        let plan = Plan {
            phases: vec![Phase {
                id: String::new(),
                services: vec!["orders".into()],
                why: "the only one".into(),
            }],
            ..Default::default()
        };
        take(&mut r, &mut lines, |r| r.propose_plan(LEAD, plan));
        let q = r.open_questions().next().unwrap().info.id.clone();
        let approve = Answer {
            option: Some(PLAN_APPROVE.into()),
            text: String::new(),
            by: "andre".into(),
            from: "terminal".into(),
        };
        take(&mut r, &mut lines, |r| r.answer(&q, approve));
        take(&mut r, &mut lines, |r| r.advance("orders"));
        (r, lines)
    }

    fn check(service: &str, why: CheckWhy, passed: bool) -> Event {
        Event::CheckRecorded {
            check: CheckInfo {
                id: new_id("k"),
                service: service.into(),
                why,
                starts: Started {
                    ok: passed,
                    ..Default::default()
                },
                smoke: SmokeResult::default(),
                tests: None,
                passed,
            },
        }
    }

    #[test]
    fn every_service_that_can_move_is_in_the_plan_until_it_is_done() {
        let mut r = Record::default();
        let mut lines = Vec::new();
        for name in ["hello", "clock"] {
            take(&mut r, &mut lines, |r| r.service_found(LEAD, service(name)));
        }
        let mut frontend = service("web");
        frontend.cannot = Some("frontend".into());
        take(&mut r, &mut lines, |r| r.service_found(LEAD, frontend));
        let only_hello = Plan {
            phases: vec![Phase {
                id: String::new(),
                services: vec!["hello".into()],
                why: String::new(),
            }],
            ..Default::default()
        };
        // Left out, clock is refused; a service that can't move need not be
        // in it.
        for refused in [
            r.propose_plan(LEAD, only_hello.clone()).unwrap_err(),
            r.set_plan(only_hello.clone(), "andre", "dashboard")
                .unwrap_err(),
        ] {
            assert!(
                refused.contains("clock must be assigned to a phase"),
                "{refused}"
            );
        }
        let later = Plan {
            later: vec!["clock".into()],
            ..only_hello
        };
        take(&mut r, &mut lines, |r| {
            r.set_plan(later, "andre", "dashboard")
        });
        let phase = r.plan.as_ref().unwrap().phases[0].id.clone();
        take(&mut r, &mut lines, |_| Ok(vec![Event::PhaseDone { phase }]));
        assert!(r.finished());
        // A service found after the plan was set leaves it unfinished, and
        // the next plan has to place it.
        take(&mut r, &mut lines, |r| {
            r.service_found(LEAD, service("email"))
        });
        assert!(!r.finished());
        let plan = r.plan.clone().unwrap();
        assert!(
            r.set_plan(plan, "andre", "dashboard")
                .unwrap_err()
                .contains("email must be assigned to a phase")
        );
    }

    #[test]
    fn a_migration_can_be_marked_complete_with_services_left_and_opened_again() {
        let mut r = Record::default();
        let mut lines = Vec::new();
        assert!(r.complete("andre").is_err());
        take(&mut r, &mut lines, |_| {
            Ok(vec![Event::MigrationStarted {
                target: "infra-sdk".into(),
                playbook: 1,
                agent: "claude-acp".into(),
            }])
        });
        for name in ["hello", "clock"] {
            take(&mut r, &mut lines, |r| r.service_found(LEAD, service(name)));
        }
        let phase = |name: &str| Phase {
            id: String::new(),
            services: vec![name.into()],
            why: String::new(),
        };
        let plan = Plan {
            phases: vec![phase("hello"), phase("clock")],
            ..Default::default()
        };
        take(&mut r, &mut lines, |r| {
            r.set_plan(plan, "andre", "dashboard")
        });
        // Not while a phase is under way.
        assert!(
            r.complete("andre")
                .unwrap_err()
                .contains("phase 1 is still in progress")
        );
        let first = r.plan.as_ref().unwrap().phases[0].id.clone();
        take(&mut r, &mut lines, |_| {
            Ok(vec![Event::PhaseDone { phase: first }])
        });
        assert!(!r.finished());
        assert_eq!(r.not_moved(), ["clock"]);

        // Between phases, with clock not moved: complete.
        take(&mut r, &mut lines, |r| r.complete("andre"));
        assert!(r.finished());
        assert_eq!(r.completed.as_ref().unwrap().by, "andre");
        assert!(r.complete("andre").unwrap().is_empty());
        // Starting the next phase opens it again.
        take(&mut r, &mut lines, |r| r.start_phase(None, "andre"));
        assert!(r.completed.is_none() && !r.finished());
        assert_eq!(Record::fold(&lines), r);
    }

    #[test]
    fn a_phase_keeps_the_lead_s_reason_only_while_its_services_do() {
        let mut r = Record::default();
        let mut lines = Vec::new();
        for name in ["hello", "clock"] {
            take(&mut r, &mut lines, |r| r.service_found(LEAD, service(name)));
        }
        let phase = |services: &[&str], why: &str| Phase {
            id: String::new(),
            services: services.iter().map(|s| s.to_string()).collect(),
            why: why.into(),
        };
        let proposed = Plan {
            phases: vec![phase(&["hello", "clock"], "independent")],
            ..Default::default()
        };
        take(&mut r, &mut lines, |r| r.propose_plan(LEAD, proposed));
        // Split by the developer, who sends the reason back as it was.
        let split = Plan {
            phases: vec![phase(&["hello"], "independent"), phase(&["clock"], "")],
            ..Default::default()
        };
        let events = r.set_plan(split, "andre", "dashboard").unwrap();
        let set = events.iter().find_map(|e| match e {
            Event::PlanSet { plan, .. } => Some(plan.clone()),
            _ => None,
        });
        let set = set.unwrap();
        assert!(set.phases.iter().all(|p| p.why.is_empty()), "{set:?}");
        // As the lead grouped them, its reason stays.
        let same = Plan {
            phases: vec![phase(&["hello", "clock"], "")],
            ..Default::default()
        };
        let events = r.set_plan(same, "andre", "dashboard").unwrap();
        assert!(events.iter().any(
            |e| matches!(e, Event::PlanSet { plan, .. } if plan.phases[0].why == "independent")
        ));
    }

    #[test]
    fn what_the_developer_keeps_is_kept_as_its_phase_starts() {
        let mut r = Record::default();
        let mut lines = Vec::new();
        for name in ["orders", "users"] {
            take(&mut r, &mut lines, |r| r.service_found(LEAD, service(name)));
            take(&mut r, &mut lines, |r| {
                r.resource_found(LEAD, resource(name, "postgres", Fit::Compatible))
            });
        }
        let id = |service: &str| {
            r.resources
                .values()
                .find(|res| res.info.service == service)
                .map(|res| res.info.id.clone())
                .unwrap()
        };
        let (orders_db, users_db) = (id("orders"), id("users"));
        let phase = |name: &str| Phase {
            id: String::new(),
            services: vec![name.to_string()],
            why: String::new(),
        };
        let proposed = Plan {
            phases: vec![phase("orders"), phase("users")],
            ..Default::default()
        };
        take(&mut r, &mut lines, |r| {
            r.propose_plan(LEAD, proposed.clone())
        });

        // A resource that isn't there can't be kept.
        let unknown = r
            .set_plan(
                Plan {
                    keep: vec!["orders/redis/x".into()],
                    ..proposed.clone()
                },
                "andre",
                "dashboard",
            )
            .unwrap_err();
        assert!(unknown.contains("not found"), "{unknown}");

        // Approved with both kept: the first phase's is kept as it starts,
        // the next phase's only once that one starts.
        take(&mut r, &mut lines, |r| {
            r.set_plan(
                Plan {
                    keep: vec![orders_db.clone(), users_db.clone()],
                    ..proposed.clone()
                },
                "andre",
                "dashboard",
            )
        });
        assert_eq!(r.resources[&orders_db].status, ResourceStatus::Kept);
        assert_eq!(
            r.resources[&orders_db].kept_why,
            "You chose to keep it as it is."
        );
        assert_eq!(r.resources[&users_db].status, ResourceStatus::Found);

        // What hasn't started can be kept or not, but nothing twice.
        let plan = r.plan.clone().unwrap();
        r.set_plan(
            Plan {
                keep: vec![orders_db.clone()],
                ..plan.clone()
            },
            "andre",
            "dashboard",
        )
        .unwrap();

        // What was kept as its phase started stays kept, listed or not.
        let events = r
            .set_plan(
                Plan {
                    keep: vec![],
                    ..plan.clone()
                },
                "andre",
                "dashboard",
            )
            .unwrap();
        let set = events.iter().find_map(|e| match e {
            Event::PlanSet { plan, .. } => Some(plan),
            _ => None,
        });
        assert_eq!(set.map(|p| p.keep.clone()), Some(vec![orders_db.clone()]));
        let twice = r
            .set_plan(
                Plan {
                    keep: vec![users_db.clone(), users_db.clone(), orders_db.clone()],
                    ..plan.clone()
                },
                "andre",
                "dashboard",
            )
            .unwrap_err();
        assert!(twice.contains("more than once"), "{twice}");

        // Its session can't take the developer's choice back.
        let overruled = r
            .keep("orders", &orders_db, Kept::Skipped, "not used".into())
            .unwrap_err();
        assert!(overruled.contains("developer marked"), "{overruled}");

        // The next phase's is kept as that phase starts.
        let first = plan.phases[0].id.clone();
        take(&mut r, &mut lines, |_| {
            Ok(vec![Event::PhaseDone { phase: first }])
        });
        take(&mut r, &mut lines, |r| r.start_phase(None, "andre"));
        assert_eq!(r.resources[&users_db].status, ResourceStatus::Kept);
    }

    #[test]
    fn a_service_that_waited_moves_with_the_lead_s_smoke_requests() {
        let mut r = Record::default();
        let mut lines = Vec::new();
        for name in ["orders", "users"] {
            take(&mut r, &mut lines, |r| r.service_found(LEAD, service(name)));
        }
        let phase = |name: &str| Phase {
            id: String::new(),
            services: vec![name.to_string()],
            why: String::new(),
        };
        let smoke = |path: &str| {
            vec![Smoke {
                method: "GET".into(),
                path: path.into(),
                body: None,
                status: 200,
            }]
        };
        let proposed = Plan {
            phases: vec![phase("orders"), phase("users")],
            smoke: BTreeMap::from([
                ("orders".to_string(), smoke("/orders")),
                ("users".to_string(), smoke("/users")),
            ]),
            ..Default::default()
        };
        take(&mut r, &mut lines, |r| r.propose_plan(LEAD, proposed));
        // users waits.
        take(&mut r, &mut lines, |r| {
            r.set_plan(
                Plan {
                    phases: vec![phase("orders")],
                    later: vec!["users".into()],
                    ..Default::default()
                },
                "andre",
                "dashboard",
            )
        });
        let first = r.plan.as_ref().unwrap().phases[0].clone();
        take(&mut r, &mut lines, |_| {
            Ok(vec![Event::PhaseDone {
                phase: first.id.clone(),
            }])
        });
        // Picked at the stop, it has the lead's requests.
        take(&mut r, &mut lines, |r| {
            r.set_plan(
                Plan {
                    phases: vec![first.clone(), phase("users")],
                    ..Default::default()
                },
                "andre",
                "dashboard",
            )
        });
        assert_eq!(r.services["users"].smoke[0].path, "/users");
    }

    #[test]
    fn a_resource_of_a_service_already_moving_can_t_be_kept() {
        let (r, _) = running();
        let plan = r.plan.clone().unwrap();
        let db = r
            .resources
            .values()
            .find(|res| res.info.kind == "postgres")
            .map(|res| res.info.id.clone())
            .unwrap();
        let refused = r
            .set_plan(
                Plan {
                    keep: vec![db],
                    ..plan
                },
                "andre",
                "dashboard",
            )
            .unwrap_err();
        assert!(refused.contains("already started migrating"), "{refused}");
    }

    #[test]
    fn approving_the_plan_sets_it_and_the_service_can_start() {
        let (r, _) = running();
        let plan = r.plan.as_ref().unwrap();
        assert_eq!(plan.phases[0].services, vec!["orders"]);
        assert!(plan.phases[0].id.starts_with("ph-"));
        // Approving started the first phase.
        assert!(r.phase_started(&plan.phases[0].id));
        assert_eq!(r.services["orders"].stage, Stage::Running);
        assert!(r.open_questions().next().is_none());
        // The approval is the record's to act on: the lead is not told.
        assert!(r.undelivered(LEAD).is_empty());
    }

    #[test]
    fn a_resource_is_swapped_only_once_a_check_after_its_change_passes() {
        let (mut r, mut lines) = running();
        let pg = "orders/postgres/orders".to_string();
        let change = ChangeInfo {
            id: String::new(),
            session: String::new(),
            service: None,
            resource: Some(pg.clone()),
            summary: "pg.Pool → Database".into(),
            files: Vec::new(),
        };
        take(&mut r, &mut lines, |r| r.record_change("orders", change));
        assert_eq!(r.resources[&pg].status, ResourceStatus::Changed);
        // A baseline is not a check of a change.
        take(&mut r, &mut lines, |_| {
            Ok(vec![check("orders", CheckWhy::Baseline, true)])
        });
        assert_eq!(r.resources[&pg].status, ResourceStatus::Changed);
        let id = r.changes[0].info.id.clone();
        take(&mut r, &mut lines, |_| {
            Ok(vec![check("orders", CheckWhy::Change(id), false)])
        });
        assert_eq!(r.resources[&pg].status, ResourceStatus::Changed);
        take(&mut r, &mut lines, |_| {
            Ok(vec![check("orders", CheckWhy::Verify, true)])
        });
        assert_eq!(r.resources[&pg].status, ResourceStatus::Swapped);
    }

    #[test]
    fn an_incompatible_swap_needs_the_developer_first() {
        let (mut r, mut lines) = running();
        let kafka = "orders/kafka/orders".to_string();
        let change = ChangeInfo {
            id: String::new(),
            session: String::new(),
            service: None,
            resource: Some(kafka.clone()),
            summary: "kafkajs → Topic".into(),
            files: Vec::new(),
        };
        let refused = r.record_change("orders", change.clone()).unwrap_err();
        assert!(refused.contains("ask the developer"), "{refused}");

        let question = QuestionInfo {
            irreversible: false,
            replaces: None,
            id: String::new(),
            kind: QuestionKind::Agent,
            session: String::new(),
            service: None,
            resource: Some(kafka.clone()),
            title: "Swap order-events?".into(),
            body: String::new(),
            options: vec![Choice {
                id: String::new(),
                label: "Swap it".into(),
                detail: String::new(),
                suggested: true,
            }],
            blocks: Blocks::Service,
        };
        take(&mut r, &mut lines, |r| r.ask_developer("orders", question));
        assert!(r.waiting("orders"));
        let q = r.open_questions().next().unwrap().info.id.clone();
        let answer = Answer {
            option: Some("1".into()),
            text: String::new(),
            by: "andre".into(),
            from: "dashboard".into(),
        };
        take(&mut r, &mut lines, |r| r.answer(&q, answer.clone()));
        assert!(!r.waiting("orders"));
        // The answer is waiting for the session, until it is given to it.
        let undelivered = r.undelivered("orders");
        assert_eq!(undelivered.answers.len(), 1);
        let keys = undelivered.keys();
        take(&mut r, &mut lines, |_| {
            Ok(vec![Event::Delivered {
                session: "orders".into(),
                items: keys,
            }])
        });
        assert!(r.undelivered("orders").is_empty());
        // An answer is never changed.
        assert!(r.answer(&q, answer).is_err());
        r.record_change("orders", change).expect("decided now");
    }

    #[test]
    fn stages_move_on_only_when_their_rules_hold() {
        let (mut r, mut lines) = running();
        assert!(r.advance("orders").unwrap_err().contains("no baseline"));
        take(&mut r, &mut lines, |_| {
            Ok(vec![check("orders", CheckWhy::Baseline, true)])
        });
        take(&mut r, &mut lines, |r| r.advance("orders"));
        assert_eq!(r.services["orders"].stage, Stage::Swapping);
        // Postgres and Kafka are neither swapped nor kept.
        let left = r.advance("orders").unwrap_err();
        assert!(left.contains("orders/postgres/orders"), "{left}");
        // The lead does not move services on.
        assert!(r.advance(LEAD).is_err());
    }

    /// `orders` asks the developer, with two options.
    fn ask(r: &Record, irreversible: bool) -> Result<Vec<Event>, String> {
        let question = QuestionInfo {
            irreversible,
            replaces: None,
            id: String::new(),
            kind: QuestionKind::Agent,
            session: String::new(),
            service: None,
            resource: None,
            title: "Keep the migrations folder?".into(),
            body: String::new(),
            options: vec![
                Choice {
                    id: String::new(),
                    label: "Keep it".into(),
                    detail: String::new(),
                    suggested: true,
                },
                Choice {
                    id: String::new(),
                    label: "Let Encore run them".into(),
                    detail: String::new(),
                    suggested: false,
                },
            ],
            blocks: Blocks::Service,
        };
        r.ask_developer("orders", question)
    }

    fn chose(option: &str) -> Answer {
        Answer {
            option: Some(option.into()),
            text: String::new(),
            by: "andre".into(),
            from: "dashboard".into(),
        }
    }

    #[test]
    fn a_changed_answer_replaces_the_question_and_is_news_again() {
        let (mut r, mut lines) = running();
        take(&mut r, &mut lines, |r| ask(r, false));
        let first = r.questions.last().unwrap().info.id.clone();
        // Not before it is answered.
        assert!(r.change_answer(&first, chose("2")).is_err());
        take(&mut r, &mut lines, |r| r.answer(&first, chose("1")));
        let delivered = r.undelivered("orders").keys();
        take(&mut r, &mut lines, |_| {
            Ok(vec![Event::Delivered {
                session: "orders".into(),
                items: delivered,
            }])
        });
        assert!(r.undelivered("orders").is_empty());
        // The same answer is no change.
        assert!(r.change_answer(&first, chose("1")).is_err());
        take(&mut r, &mut lines, |r| r.change_answer(&first, chose("2")));
        let old = r.question(&first).unwrap();
        let new = r.questions.last().unwrap();
        // The old one keeps its answer, and says what replaced it.
        assert_eq!(old.answer.as_ref().unwrap().option.as_deref(), Some("1"));
        assert_eq!(old.replaced_by.as_ref(), Some(&new.info.id));
        assert_eq!(new.info.replaces.as_deref(), Some(first.as_str()));
        assert_eq!(new.answer.as_ref().unwrap().option.as_deref(), Some("2"));
        assert!(!new.open() && !old.open());
        // The asking session is told.
        let news = r.undelivered("orders");
        assert_eq!(news.answers.len(), 1);
        assert_eq!(news.answers[0].info.id, new.info.id);
        // Changing it again is changing the new one.
        let refused = r.change_answer(&first, chose("1")).unwrap_err();
        assert!(refused.contains("replaced"), "{refused}");
        let new = new.info.id.clone();
        take(&mut r, &mut lines, |r| r.change_answer(&new, chose("1")));
        // Folding the journal again comes to the same record.
        assert_eq!(Record::fold(&lines), r);
    }

    #[test]
    fn the_record_reads_back_as_clients_are_sent_it() {
        let (mut r, mut lines) = running();
        take(&mut r, &mut lines, |r| ask(r, false));
        let json = serde_json::to_string(&r).unwrap();
        let read: Record = serde_json::from_str(&json).unwrap();
        assert_eq!(read, r);
    }

    #[test]
    fn some_answers_are_not_changed_by_answering_again() {
        let (mut r, mut lines) = running();
        take(&mut r, &mut lines, |r| ask(r, true));
        let copy = r.questions.last().unwrap().info.id.clone();
        take(&mut r, &mut lines, |r| r.answer(&copy, chose("1")));
        let refused = r.change_answer(&copy, chose("2")).unwrap_err();
        assert!(refused.contains("irreversible"), "{refused}");
        // The plan is set again instead.
        let plan = r
            .questions
            .iter()
            .find(|q| q.info.kind == QuestionKind::Plan)
            .unwrap()
            .info
            .id
            .clone();
        let refused = r.change_answer(&plan, chose("2")).unwrap_err();
        assert!(refused.contains("plan"), "{refused}");
    }

    #[test]
    fn agent_options_are_kept_and_go_with_the_agent() {
        let (mut r, mut lines) = running();
        // What agents could do without asking, from a journal of before the
        // agent's own mode decided it: read, and nothing comes of it.
        let old: Line = serde_json::from_str(
            r#"{"at":1,"type":"permissions.set","permissions":"edits","by":"andre"}"#,
        )
        .unwrap();
        let before = r.clone();
        take(&mut r, &mut lines, |_| Ok(vec![old.event]));
        assert_eq!(
            Record {
                updated_at: before.updated_at,
                ..r.clone()
            },
            before
        );
        take(&mut r, &mut lines, |_| {
            Ok(vec![Event::AgentOptionSet {
                option: "model".into(),
                value: serde_json::json!("opus"),
                by: "andre".into(),
            }])
        });
        assert_eq!(r.agent_options["model"], serde_json::json!("opus"));
        let agent = r.agent.clone();
        take(&mut r, &mut lines, |_| {
            Ok(vec![Event::AgentChosen { agent }])
        });
        assert_eq!(r.agent_options.len(), 1, "the same agent keeps its options");
        take(&mut r, &mut lines, |_| {
            Ok(vec![Event::AgentChosen {
                agent: "codex-acp".into(),
            }])
        });
        assert!(
            r.agent_options.is_empty(),
            "another agent's ids mean nothing"
        );
        assert_eq!(Record::fold(&lines), r);
    }

    #[test]
    fn asks_between_sessions_are_delivered_and_limited_in_depth() {
        let (mut r, mut lines) = running();
        take(&mut r, &mut lines, |r| {
            r.service_found(LEAD, service("email"))
        });
        take(&mut r, &mut lines, |r| {
            r.send(
                "orders",
                LEAD,
                MessageKind::Ask,
                "Who reads order-events?".into(),
            )
        });
        assert!(r.waiting("orders"));
        let ask = r.messages[0].info.id.clone();
        assert_eq!(r.undelivered(LEAD).messages.len(), 1);
        // The lead asks email while answering: one deeper.
        take(&mut r, &mut lines, |r| {
            r.send(LEAD, "email", MessageKind::Ask, "Do you replay?".into())
        });
        assert_eq!(r.messages[1].info.depth, 1);
        take(&mut r, &mut lines, |r| {
            r.reply(LEAD, &ask, "email does".into())
        });
        assert!(!r.waiting("orders"));
        assert_eq!(r.undelivered("orders").replies.len(), 1);
        // Only the session asked replies, and once.
        assert!(r.reply("orders", &ask, "x".into()).is_err());
        assert!(r.reply(LEAD, &ask, "again".into()).is_err());

        // email, answering at depth 1, asks orders (2), who asks lead (3: no).
        take(&mut r, &mut lines, |r| {
            r.send("email", "orders", MessageKind::Ask, "Which fields?".into())
        });
        assert_eq!(r.messages[2].info.depth, 2);
        let refused = r
            .send("orders", LEAD, MessageKind::Ask, "Help?".into())
            .unwrap_err();
        assert!(refused.contains("ask_developer"), "{refused}");
        // A tell is never too deep.
        r.send("orders", LEAD, MessageKind::Tell, "FYI".into())
            .unwrap();
    }

    #[test]
    fn the_journal_reads_back_what_was_written_in_time_order() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::at(dir.path());
        assert!(!journal.exists());
        let (record, lines) = running();
        // Written out of order, as two merged branches might leave it.
        let (first, second) = lines.split_at(2);
        journal.append(second).unwrap();
        journal.append(first).unwrap();
        // A conflict marker left in the file is skipped. (It is read-only:
        // git writes it anew.)
        let path = dir.path().join(".encore/migration/journal.jsonl");
        set_read_only(&path, false).unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"<<<<<<< ours\n")
            .unwrap();
        let read = journal.read().unwrap();
        assert_eq!(read.len(), lines.len());
        assert_eq!(Record::fold(&read), record);
        assert!(dir.path().join(".encore/migration/README.md").exists());
    }

    #[test]
    fn events_are_written_with_their_dotted_names() {
        let l = line(
            7,
            Event::StageChanged {
                service: "orders".into(),
                stage: Stage::Swapping,
            },
        );
        let text = serde_json::to_string(&l).unwrap();
        assert_eq!(
            text,
            r#"{"at":7,"type":"stage.changed","service":"orders","stage":"swapping"}"#
        );
        let check = line(8, check("orders", CheckWhy::Change("c-1".into()), true));
        let text = serde_json::to_string(&check).unwrap();
        assert!(text.contains(r#""why":"change","change":"c-1""#), "{text}");
        assert_eq!(serde_json::from_str::<Line>(&text).unwrap(), check);
    }
}
