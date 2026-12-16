//! The Run TUI's state and update logic.
//!
//! Following the same Elm-style split as the other TUI crates, [`Model`] holds
//! what the screen shows — the run's units, the feed's entries, the open
//! problems — plus the view state (what is selected, which view is up). It
//! applies run events and turns key presses into local changes plus the
//! occasional [`Action`] for the host loop to carry out.
//!
//! The feed is not kept here as lines: events go through the same
//! [`Correlator`](encore_run_model::Correlator) the plain renderer uses, and the
//! resulting records are folded into [`Feed`] entries that the view redraws in
//! place.

use std::collections::{BTreeSet, HashMap, HashSet};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use encore_run_model::{Correlator, Entry, Ev, Feed, TimeFmt};

use crate::event::*;

/// Rows to scroll for a page key before the first frame has measured the
/// viewport.
const FALLBACK_PAGE: usize = 10;
/// Lines the feed scrolls for a notch of the mouse wheel.
const WHEEL: isize = 3;
/// How many in-flight requests are remembered by id, to name the request a
/// service was started for.
const MAX_INFLIGHT: usize = 512;
/// How many resolved problems are kept for the Errors view's history.
const MAX_RESOLVED: usize = 50;

/// A service or frontend of the run.
#[derive(Clone, Debug)]
pub struct Service {
    pub name: String,
    pub kind: UnitKind,
    pub state: UnitState,
    pub port: Option<u16>,
    pub lang: String,
    /// Primary browser URL when this unit is or hosts a frontend.
    pub url: Option<String>,
    pub cpu_pct: Option<f32>,
    pub mem_bytes: Option<u64>,
    /// Requests to this service that failed (5xx, or no response at all).
    pub errors: u32,
    /// Why its current or latest start happened, in words.
    pub cause: String,
    /// When it last became ready.
    pub ready_at: Option<u64>,
    /// When it entered the state it is in.
    pub since: u64,
    /// Up, but on the build from before the last change.
    pub previous_build: bool,
}

/// An infrastructure resource of the run.
#[derive(Clone, Debug)]
pub struct Infra {
    pub kind: InfraKind,
    pub state: UnitState,
    pub endpoint: Option<String>,
    pub children: Vec<InfraChild>,
    /// When it entered the state it is in.
    pub since: u64,
}

/// A database of the SQL cluster.
#[derive(Clone, Debug)]
pub struct Database {
    pub name: String,
    /// Whether it is a ClickHouse database rather than a Postgres one.
    pub clickhouse: bool,
    pub state: UnitState,
    /// What its start did, or why it failed.
    pub detail: String,
    /// When it entered the state it is in.
    pub since: u64,
    /// The migrations on disk it has not applied, while it is up.
    pub pending: Vec<Migration>,
}

/// A problem and when it was reported and resolved.
#[derive(Clone, Debug)]
pub struct ProblemItem {
    pub problem: Problem,
    pub since_ms: u64,
    pub resolved_ms: Option<u64>,
}

/// Which view has the main pane.
#[derive(Clone, Debug)]
pub enum View {
    /// The request feed.
    Feed,
    /// The open problems, one selected and explained.
    Errors(ErrorsView),
    /// One request, taken apart.
    Inspector(Inspector),
    /// What the app's policies found, one finding selected and shown.
    Policies(PoliciesView),
}

#[derive(Clone, Debug, Default)]
pub struct PoliciesView {
    pub selected: usize,
    /// Show the whole of the selected finding rather than its first lines.
    pub expanded: bool,
}

#[derive(Clone, Debug, Default)]
pub struct ErrorsView {
    pub selected: usize,
    /// Also list problems that have been resolved.
    pub show_resolved: bool,
    /// Show the whole of the evidence rather than its last lines.
    pub expanded: bool,
}

#[derive(Clone, Debug)]
pub struct Inspector {
    /// The serial of the feed entry being inspected.
    pub entry: u64,
    pub trace: TraceState,
    /// The selected row of the span list.
    pub selected: usize,
    /// When the trace was first asked for.
    pub asked_ms: u64,
    /// When to ask for the trace again, while it may still be receiving spans.
    pub refetch_at: Option<u64>,
}

/// How often a trace that may still be receiving spans is read again.
const REFETCH_EVERY_MS: u64 = 500;
/// How long after its request ends a trace is read again even if nothing in
/// it looks missing: a service's spans may not have been sent yet.
const SETTLE_MS: u64 = 2_000;
/// How long after it was asked for a trace stops being read again, though a
/// span is still unfinished or a parent missing.
const GIVE_UP_MS: u64 = 30_000;

#[derive(Clone, Debug)]
pub enum TraceState {
    /// The request carries no trace id, so there is nothing to ask for.
    Untraced,
    /// Asked for; not here yet.
    Loading,
    Loaded(TraceView),
}

/// Where the feed's viewport is, as the renderer last laid it out. Key handling
/// works from this rather than laying the feed out a second time.
#[derive(Clone, Debug, Default)]
pub struct Layout {
    /// The screen row the feed's first line is drawn on.
    pub top: usize,
    /// How many lines fit on screen.
    pub height: usize,
    /// How many lines the feed has.
    pub total: usize,
    /// The first line shown.
    pub start: usize,
    /// For each entry that has lines: its serial, its first line, how many.
    pub spans: Vec<(u64, usize, usize)>,
    /// For each entry that has lines: its serial and the lines its header row
    /// wraps onto — where the chevron is, and a click folds it.
    pub heads: Vec<(u64, std::ops::Range<usize>)>,
    /// The screen column the feed's lines start at.
    pub left: usize,
    /// Every line of the feed as plain text, for copying a selection.
    pub text: Vec<String>,
    /// How many columns each line of the feed leads with that aren't content:
    /// its margin, its place in a tree. A copy leaves them out.
    pub gutters: Vec<usize>,
    /// The URLs on screen, for the terminal to open.
    pub links: Vec<Link>,
    /// The pending-migrations banner, while it is up.
    pub banner: Option<Banner>,
    /// The row of the policy banner, while it is up.
    pub policy_banner: Option<u16>,
}

/// Where the pending-migrations banner was drawn.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Banner {
    pub row: u16,
    /// The columns its apply button takes up; `None` while they are being
    /// applied, when there is no button.
    pub button: Option<std::ops::Range<u16>>,
}

/// Text in the feed selected by dragging the mouse: from where the button
/// went down to where it is, each a feed line and a column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Drag {
    pub anchor: (usize, usize),
    pub head: (usize, usize),
    /// Whether the pointer has left where the button went down: until it
    /// does, this is a click.
    pub moved: bool,
    /// Whether the button is still down.
    pub held: bool,
}

impl Drag {
    /// The columns of feed line `line` it selects, if any.
    pub fn cols(&self, line: usize) -> Option<std::ops::Range<usize>> {
        if !self.moved {
            return None;
        }
        let (from, to) = if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        };
        if line < from.0 || line > to.0 {
            return None;
        }
        let start = if line == from.0 { from.1 } else { 0 };
        let end = if line == to.0 { to.1 + 1 } else { usize::MAX };
        Some(start..end)
    }
}

/// A URL drawn on screen.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Link {
    pub row: u16,
    /// The columns it takes up.
    pub cols: std::ops::Range<u16>,
    pub url: String,
}

/// Something a key press asks the host loop to do. The model changes its own
/// state; these are the things it can't do itself.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    /// Ask the host to send a command or open a URL.
    Host(TuiCommand),
    /// Put this text on the system clipboard.
    Copy(String),
    /// Send this request to the app again.
    Replay(Replay),
    /// Open this file in the user's editor.
    OpenEditor { file: String, line: u32 },
}

/// A request to send again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Replay {
    /// The gateway's base URL.
    pub base: String,
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
}

/// The Run TUI model.
pub struct Model {
    pub info: RunInfo,
    pub gateways: Gateways,
    /// The app's services and frontends, backends first, each alphabetical.
    pub services: Vec<Service>,
    /// The run's infrastructure resources, in a fixed order.
    pub infra: Vec<Infra>,
    pub databases: Vec<Database>,
    /// The databases asked to apply their pending migrations that haven't
    /// said how that went.
    pub migrating: BTreeSet<(bool, String)>,

    correlator: Correlator,
    pub feed: Feed,
    /// The serial of the selected feed entry, if one is.
    pub selected: Option<u64>,
    /// The line the viewport's top is pinned to, as an entry serial and a line
    /// within it. `None` follows the tail.
    anchor: Option<(u64, usize)>,
    pub layout: Layout,
    /// The feed text selected with the mouse, if any.
    pub drag: Option<Drag>,
    /// Show startups' folded output.
    pub expand_startup: bool,
    /// The entries folded or unfolded by hand, by serial: whether what hangs
    /// under each is shown. The rest are as [`Model::expanded`] defaults them.
    folds: HashMap<u64, bool>,
    pub min_level: LogLevel,
    /// How many requests have failed since the run began.
    pub failed_requests: u32,

    /// Problems, open and resolved, oldest first.
    pub problems: Vec<ProblemItem>,
    /// What the app's policies make of it, as the latest report said.
    pub policy: PolicyReport,
    pub view: View,

    /// The latest time the model knows of: an event's, or the host's clock.
    pub now_ms: u64,
    pub time: TimeFmt,

    /// Whether this terminal opened the app or joined an existing run.
    pub opened: bool,
    pub help: bool,
    pub exit: Option<Exit>,
    /// A transient note shown at the right of the key bar.
    pub status_msg: Option<String>,

    /// `METHOD path` of requests in flight, by proxy id.
    inflight: HashMap<u64, String>,
    /// Proxy ids of requests to frontends skipped from the TUI feed, so their
    /// matching ends are skipped too.
    ignored_requests: HashSet<u64>,
}

impl Default for Model {
    fn default() -> Self {
        Self::new(TimeFmt::local())
    }
}

impl Model {
    pub fn new(time: TimeFmt) -> Self {
        Self {
            info: RunInfo::default(),
            gateways: Gateways::default(),
            services: Vec::new(),
            infra: Vec::new(),
            databases: Vec::new(),
            migrating: BTreeSet::new(),
            correlator: Correlator::new(),
            feed: Feed::new(),
            selected: None,
            anchor: None,
            layout: Layout::default(),
            drag: None,
            expand_startup: false,
            folds: HashMap::new(),
            min_level: LogLevel::Debug,
            failed_requests: 0,
            problems: Vec::new(),
            policy: PolicyReport::default(),
            view: View::Feed,
            now_ms: 0,
            time,
            opened: true,
            help: false,
            exit: None,
            status_msg: None,
            inflight: HashMap::new(),
            ignored_requests: HashSet::new(),
        }
    }

    // ---- applying run events ---------------------------------------------

    /// Folds a run event into the model.
    pub fn apply(&mut self, mut ev: Stamped) {
        // A process's colors would show as literal escapes in the cells.
        crate::plain::event(&mut ev.event);
        self.now_ms = self.now_ms.max(ev.ts_ms);
        match &ev.event {
            // Skip logging requests to frontends (static or service-hosted) in
            // the run TUI so asset fetches don't clutter the API request feed.
            // Any cold start or backend call they trigger still appears on its
            // own because the correlator sees no parent request for them.
            RunEvent::RequestStarted(r) if self.is_frontend(&r.service) => {
                if self.ignored_requests.len() >= MAX_INFLIGHT {
                    self.ignored_requests.clear();
                }
                self.ignored_requests.insert(r.id);
                return;
            }
            RunEvent::RequestEnded(r) if self.ignored_requests.remove(&r.id) => {
                return;
            }
            _ => {}
        }
        for rec in self.correlator.push(&ev) {
            let dropped = self.feed.apply(rec);
            if dropped > 0 {
                self.forget_dropped();
            }
        }
        let ts = ev.ts_ms;
        match ev.event {
            RunEvent::Started(info) => self.info = info,
            RunEvent::Gateways(g) => self.gateways = g,
            // One the app no longer has is forgotten, not shown stopped, and
            // what was wrong with it is not wrong any more. A service and a
            // frontend may share a name: only the one removed goes.
            RunEvent::ServiceState(s) if s.removed => {
                self.services
                    .retain(|e| e.name != s.name || e.kind != s.kind);
                for item in &mut self.problems {
                    let its = item.problem.unit == s.name && item.problem.unit_kind == s.kind;
                    if its && item.resolved_ms.is_none() {
                        item.resolved_ms = Some(ts);
                    }
                }
                self.trim_resolved();
            }
            RunEvent::DatabaseState(d) if d.removed => {
                self.databases
                    .retain(|e| e.name != d.name || e.clickhouse != d.clickhouse);
            }
            RunEvent::ServiceState(s) => self.upsert_service(ts, s),
            RunEvent::InfraState(s) => self.upsert_infra(ts, s),
            RunEvent::DatabaseState(d) => self.upsert_database(ts, d),
            RunEvent::Stats(stats) => {
                for stat in stats {
                    if let Some(svc) = self.services.iter_mut().find(|s| s.name == stat.name) {
                        svc.cpu_pct = Some(stat.cpu_pct);
                        svc.mem_bytes = Some(stat.mem_bytes);
                    }
                }
            }
            RunEvent::RequestStarted(r) => {
                if self.inflight.len() >= MAX_INFLIGHT {
                    self.inflight.clear();
                }
                let what = format!("{} {}", r.method, r.path).trim().to_string();
                self.inflight.insert(r.id, what);
            }
            RunEvent::RequestEnded(r) => {
                self.inflight.remove(&r.id);
                if r.status >= 500 || r.status == 0 {
                    self.failed_requests += 1;
                }
            }
            RunEvent::Problem(p) => self.upsert_problem(ts, p),
            RunEvent::PolicyReport(report) => {
                let last = report.findings.len().saturating_sub(1);
                if let View::Policies(view) = &mut self.view {
                    view.selected = view.selected.min(last);
                }
                self.policy = report;
            }
            RunEvent::ProblemResolved(id) => {
                for item in &mut self.problems {
                    if item.problem.id == id && item.resolved_ms.is_none() {
                        item.resolved_ms = Some(ts);
                    }
                }
                self.trim_resolved();
            }
            RunEvent::Trace(trace) => {
                if let View::Inspector(inspector) = &mut self.view {
                    let entry = self
                        .feed
                        .position(inspector.entry)
                        .and_then(|i| self.feed.get(i));
                    let wanted = entry
                        .and_then(Entry::request)
                        .is_some_and(|r| r.trace == trace.trace_id);
                    if wanted {
                        let now = self.now_ms;
                        let settling = match entry.and_then(|e| e.end.as_ref()) {
                            Some(end) => now < end.ts + SETTLE_MS,
                            None => true,
                        };
                        let again =
                            (settling || !trace.complete) && now < inspector.asked_ms + GIVE_UP_MS;
                        inspector.refetch_at = again.then_some(now + REFETCH_EVERY_MS);
                        // A trace read again keeps the selected row.
                        inspector.selected = match inspector.trace {
                            TraceState::Loaded(_) => {
                                inspector.selected.min(trace.spans.len().saturating_sub(1))
                            }
                            _ => 0,
                        };
                        inspector.trace = TraceState::Loaded(trace);
                    }
                }
            }
            // Not applied: it can be asked for again, once whatever stood in
            // the way is fixed.
            RunEvent::MigrateFailed {
                database,
                error,
                clickhouse,
            } => {
                self.migrating.remove(&(clickhouse, database.clone()));
                self.status_msg = Some(format!(
                    "failed to apply migrations for {}: {error}",
                    database_label(clickhouse, &database)
                ));
            }
            RunEvent::Exit(code) => {
                self.exit = Some(Exit::Ended(code));
            }
            RunEvent::Log(_)
            | RunEvent::Output(_)
            | RunEvent::Diagnostic(_)
            | RunEvent::Reload(_) => {}
        }
        self.count_service_errors();
    }

    /// Moves the model's clock forward, for what is drawn relative to now (an
    /// in-flight request's elapsed time).
    /// Returns what is due to be asked of the run: the inspected trace again,
    /// while it may still be receiving spans.
    pub fn tick(&mut self, now_ms: u64) -> Option<TuiCommand> {
        self.now_ms = self.now_ms.max(now_ms);
        let View::Inspector(inspector) = &mut self.view else {
            return None;
        };
        if inspector.refetch_at.is_none_or(|at| at > self.now_ms) {
            return None;
        }
        // Asked once; the answer decides whether to ask again.
        inspector.refetch_at = None;
        let trace_id = self
            .feed
            .position(inspector.entry)
            .and_then(|i| self.feed.get(i))?
            .request()?
            .trace
            .clone();
        Some(TuiCommand::Run(Command::FetchTrace { trace_id }))
    }

    /// Whether anything on screen changes with time alone, and so wants
    /// redrawing on a timer.
    pub fn animating(&self) -> bool {
        let refetching = matches!(
            self.view,
            View::Inspector(Inspector {
                refetch_at: Some(_),
                ..
            })
        );
        refetching
            || !self.inflight.is_empty()
            || self.services.iter().any(|s| s.state.is_coming_up())
            || self.databases.iter().any(|d| d.state.is_coming_up())
            || self.infra.iter().any(|i| i.state.is_coming_up())
    }

    fn upsert_service(&mut self, ts: u64, s: ServiceState) {
        // The request a start was made for is known here by id; say it in words
        // while the request is still around to ask.
        let cause = s.cause.as_ref().map(|c| match c.request_id {
            Some(id) => match self.inflight.get(&id) {
                Some(request) => format!("by {request}"),
                None => "by a request".to_string(),
            },
            None => c.text.clone(),
        });
        let existing = self.services.iter().position(|e| e.name == s.name);
        let svc = match existing {
            Some(i) => &mut self.services[i],
            None => {
                self.services.push(Service {
                    name: s.name.clone(),
                    kind: s.kind,
                    state: s.state,
                    port: None,
                    lang: String::new(),
                    url: None,
                    cpu_pct: None,
                    mem_bytes: None,
                    errors: 0,
                    cause: String::new(),
                    ready_at: None,
                    since: ts,
                    previous_build: false,
                });
                self.services.last_mut().expect("just pushed")
            }
        };
        svc.kind = s.kind;
        if s.state == UnitState::Active && svc.state != UnitState::Active {
            svc.ready_at = Some(ts);
        }
        if svc.state != s.state {
            svc.since = ts;
        }
        svc.state = s.state;
        svc.previous_build = s.previous_build;
        // A bare transition carries none of these; keep what was reported.
        svc.port = s.port.or(svc.port);
        if !s.lang.is_empty() {
            svc.lang = s.lang;
        }
        if let Some(url) = s.url {
            svc.url = (!url.is_empty()).then_some(url);
        }
        if let Some(cause) = cause {
            svc.cause = cause;
        }
        if !matches!(s.state, UnitState::Active | UnitState::Building) {
            svc.cpu_pct = None;
            svc.mem_bytes = None;
        }
        // Keep services before frontends, each alphabetical, so the status
        // bar's order doesn't shuffle as units come up.
        self.services.sort_by(|a, b| {
            kind_rank(a.kind)
                .cmp(&kind_rank(b.kind))
                .then_with(|| a.name.cmp(&b.name))
        });
    }

    fn upsert_infra(&mut self, ts: u64, s: InfraState) {
        match self.infra.iter_mut().find(|e| e.kind == s.kind) {
            Some(existing) => {
                if existing.state != s.state {
                    existing.since = ts;
                }
                existing.state = s.state;
                existing.endpoint = s.endpoint.or(existing.endpoint.take());
                if let Some(children) = s.children {
                    existing.children = children;
                }
            }
            None => self.infra.push(Infra {
                kind: s.kind,
                state: s.state,
                endpoint: s.endpoint,
                children: s.children.unwrap_or_default(),
                since: ts,
            }),
        }
        self.infra.sort_by_key(|s| infra_rank(s.kind));
    }

    fn upsert_database(&mut self, ts: u64, d: DatabaseState) {
        // Applying them starts the database again: that it says anything is
        // how it went.
        self.migrating.remove(&(d.clickhouse, d.name.clone()));
        match self
            .databases
            .iter_mut()
            .find(|e| e.name == d.name && e.clickhouse == d.clickhouse)
        {
            Some(existing) => {
                if existing.state != d.state {
                    existing.since = ts;
                }
                existing.state = d.state;
                existing.detail = d.detail;
                existing.pending = d.pending_migrations;
            }
            None => self.databases.push(Database {
                name: d.name,
                clickhouse: d.clickhouse,
                state: d.state,
                detail: d.detail,
                since: ts,
                pending: d.pending_migrations,
            }),
        }
        self.databases
            .sort_by(|a, b| (a.clickhouse, &a.name).cmp(&(b.clickhouse, &b.name)));
    }

    fn upsert_problem(&mut self, ts: u64, p: Problem) {
        match self
            .problems
            .iter_mut()
            .find(|item| item.problem.id == p.id && item.resolved_ms.is_none())
        {
            // The same problem again (another failed attempt): update in place.
            Some(item) => item.problem = p,
            None => self.problems.push(ProblemItem {
                problem: p,
                since_ms: ts,
                resolved_ms: None,
            }),
        }
    }

    fn trim_resolved(&mut self) {
        let resolved = self
            .problems
            .iter()
            .filter(|p| p.resolved_ms.is_some())
            .count();
        let mut excess = resolved.saturating_sub(MAX_RESOLVED);
        self.problems.retain(|p| {
            if excess > 0 && p.resolved_ms.is_some() {
                excess -= 1;
                false
            } else {
                true
            }
        });
    }

    /// Recounts each service's failed requests from the feed, which is where a
    /// request's outcome ends up whichever way it was reported.
    fn count_service_errors(&mut self) {
        // The feed is bounded and this is a handful of comparisons per entry;
        // recounting keeps the figure right when entries fall off the end.
        let mut errors: HashMap<&str, u32> = HashMap::new();
        for entry in self.feed.iter() {
            if let (Some(req), Some(end)) = (entry.request(), entry.request_end())
                && (end.status >= 500 || end.status == 0)
            {
                *errors.entry(req.svc.as_str()).or_default() += 1;
            }
        }
        for svc in &mut self.services {
            svc.errors = errors.get(svc.name.as_str()).copied().unwrap_or(0);
        }
    }

    /// Drops what pointed at entries that have fallen off the front of the feed.
    fn forget_dropped(&mut self) {
        let feed = &self.feed;
        self.folds.retain(|s, _| feed.position(*s).is_some());
        if self
            .selected
            .is_some_and(|s| self.feed.position(s).is_none())
        {
            self.selected = None;
        }
        if self
            .anchor
            .is_some_and(|(s, _)| self.feed.position(s).is_none())
        {
            self.anchor = None;
        }
    }

    // ---- derived views ----------------------------------------------------

    /// The problems that are still open, oldest first.
    pub fn open_problems(&self) -> impl Iterator<Item = &ProblemItem> {
        self.problems.iter().filter(|p| p.resolved_ms.is_none())
    }

    /// The problems the Errors view lists: the open ones, and with
    /// `show_resolved` the resolved ones after them.
    pub fn listed_problems(&self, show_resolved: bool) -> Vec<&ProblemItem> {
        let mut listed: Vec<&ProblemItem> = self.open_problems().collect();
        listed.reverse();
        if show_resolved {
            listed.extend(
                self.problems
                    .iter()
                    .rev()
                    .filter(|p| p.resolved_ms.is_some()),
            );
        }
        listed
    }

    /// The services and frontends that are running, or on their way up or
    /// down: every one that isn't cold. What the one-line status bar lists.
    pub fn components(&self) -> impl Iterator<Item = (&str, UnitState)> {
        self.services
            .iter()
            .filter(|s| s.state != UnitState::Inactive)
            .map(|s| (s.name.as_str(), s.state))
    }

    /// The default gateway's base URL, once the gateways are up.
    pub fn gateway_url(&self) -> Option<&str> {
        self.gateways
            .urls
            .iter()
            .find(|(name, _)| *name == self.gateways.default_gateway)
            .or(self.gateways.urls.first())
            .map(|(_, url)| url.as_str())
    }

    /// Whether the feed is pinned to the newest line.
    pub fn following_tail(&self) -> bool {
        self.anchor.is_none()
    }

    /// Whether `name` is a frontend or a service hosting one.
    fn is_frontend(&self, name: &str) -> bool {
        self.services
            .iter()
            .any(|s| s.name == name && (s.kind == UnitKind::Frontend || s.url.is_some()))
    }

    /// Whether an entry passes the level filter. A request always does at the
    /// levels that show everything; above them, only if it or something in it
    /// is that severe. A reload that changed nothing running never does.
    pub fn entry_visible(&self, entry: &Entry) -> bool {
        entry.level() >= self.min_level && !entry.reload_without_effect()
    }

    /// The selected feed entry and its serial.
    pub fn selected_entry(&self) -> Option<(u64, &Entry)> {
        let serial = self.selected?;
        let entry = self.feed.position(serial).and_then(|i| self.feed.get(i))?;
        Some((serial, entry))
    }

    /// Whether what hangs under an entry is shown. Until it is folded or
    /// unfolded by hand, a request's is; a startup's is only when it has a
    /// warning or an error to show.
    pub fn expanded(&self, serial: u64, entry: &Entry) -> bool {
        self.folds.get(&serial).copied().unwrap_or_else(|| {
            entry.startup().is_none()
                || entry
                    .rows
                    .iter()
                    .any(|row| !row.rec.folded() && row.level() >= LogLevel::Warn)
        })
    }

    /// The feed entry the inspector is on.
    pub fn inspected(&self) -> Option<&Entry> {
        match &self.view {
            View::Inspector(i) => self.feed.position(i.entry).and_then(|p| self.feed.get(p)),
            _ => None,
        }
    }

    /// Records how the renderer laid the feed out, and returns the first line
    /// to show: the tail, or wherever the viewport is pinned.
    pub fn set_layout(
        &mut self,
        top: usize,
        height: usize,
        total: usize,
        spans: Vec<(u64, usize, usize)>,
    ) -> usize {
        let max_start = total.saturating_sub(height);
        let start = match self.anchor {
            Some((serial, line)) => spans
                .iter()
                .find(|(s, _, _)| *s == serial)
                .map(|(_, first, count)| first + line.min(count.saturating_sub(1)))
                // The pinned entry has no lines any more (filtered out): hold
                // the old position as well as it can be.
                .unwrap_or(self.layout.start)
                .min(max_start),
            None => max_start,
        };
        self.layout = Layout {
            top,
            height,
            total,
            start,
            spans,
            ..Layout::default()
        };
        start
    }

    // ---- input ------------------------------------------------------------

    /// Handles a key press, changing view state and optionally returning
    /// something for the host to do.
    pub fn on_key(&mut self, key: KeyEvent) -> Option<Action> {
        self.status_msg = None;
        self.drag = None;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

        if ctrl && key.code == KeyCode::Char('c') {
            self.interrupt();
            return None;
        }
        if key.code == KeyCode::Char('q') {
            self.exit = Some(if self.opened {
                Exit::Background
            } else {
                Exit::Leave
            });
            return None;
        }
        if key.code == KeyCode::Char('?') {
            self.help = !self.help;
            return None;
        }
        if self.help {
            if key.code == KeyCode::Esc {
                self.help = false;
            }
            return None;
        }
        // The banner that offers it is up in every view.
        if key.code == KeyCode::Char('m') && !ctrl {
            return self.migrate();
        }
        // So is the one that offers this.
        if key.code == KeyCode::Char('p') && !ctrl {
            self.toggle_policies();
            return None;
        }
        match self.view {
            View::Feed => self.on_feed_key(key),
            View::Errors(_) => self.on_errors_key(key),
            View::Inspector(_) => self.on_inspector_key(key),
            View::Policies(_) => self.on_policies_key(key),
        }
    }

    /// Whether a mouse drag selection is currently held down.
    pub fn is_dragging(&self) -> bool {
        self.drag.as_ref().is_some_and(|d| d.held)
    }

    /// Handles the mouse. In the feed the wheel scrolls, leaving the selection
    /// where it is; dragging selects text, and copies it when the button is
    /// let go. A click — the button let go where it went down — selects the
    /// request or startup under it, or on the one already selected, folds or
    /// unfolds it if it is on its header. A URL is opened by the terminal, not
    /// here: see [`view::hyperlink`](crate::view::hyperlink).
    /// Elsewhere the wheel does what the arrows do.
    pub fn on_mouse(&mut self, mouse: MouseEvent) -> Option<Action> {
        if self.help {
            return None;
        }
        let dragging = self.is_dragging();
        // A click on the policy banner opens what it sums up (unless a drag
        // started in the feed moved up onto row 0).
        if !dragging && self.layout.policy_banner == Some(mouse.row) {
            if mouse.kind == MouseEventKind::Up(MouseButton::Left)
                && !matches!(self.view, View::Policies(_))
            {
                self.toggle_policies();
            }
            if matches!(
                mouse.kind,
                MouseEventKind::Down(_) | MouseEventKind::Up(_) | MouseEventKind::Drag(_)
            ) {
                return None;
            }
        }
        // The banner is above every view, and only its button does anything.
        if !dragging && let Some(banner) = self.layout.banner.clone().filter(|b| b.row == mouse.row)
        {
            let on_button = banner
                .button
                .is_some_and(|cols| cols.contains(&mouse.column));
            if on_button && mouse.kind == MouseEventKind::Up(MouseButton::Left) {
                return self.migrate();
            }
            if matches!(
                mouse.kind,
                MouseEventKind::Down(_) | MouseEventKind::Up(_) | MouseEventKind::Drag(_)
            ) {
                return None;
            }
        }
        let feed = matches!(self.view, View::Feed);
        match mouse.kind {
            MouseEventKind::ScrollUp if feed => self.scroll(-WHEEL),
            MouseEventKind::ScrollDown if feed => self.scroll(WHEEL),
            MouseEventKind::ScrollUp => return self.on_key(KeyEvent::from(KeyCode::Up)),
            MouseEventKind::ScrollDown => return self.on_key(KeyEvent::from(KeyCode::Down)),
            MouseEventKind::Down(MouseButton::Left) if feed => {
                self.status_msg = None;
                self.drag = self.feed_point(mouse).map(|at| Drag {
                    anchor: at,
                    head: at,
                    moved: false,
                    held: true,
                });
            }
            MouseEventKind::Drag(MouseButton::Left) if feed => self.drag_to(mouse),
            MouseEventKind::Up(MouseButton::Left) if feed => return self.release(mouse),
            // Plain motion while a drag is still marked held means the button
            // was released outside the terminal (or its release event carried
            // out-of-range coordinates when dragged past the left/top edge).
            MouseEventKind::Moved if feed && dragging => return self.finish_drag(),
            _ => {}
        }
        None
    }

    /// The feed line and column screen cell `mouse` is on, held to the feed:
    /// a pointer dragged past its top or bottom is on its first or last line
    /// shown. `None` when the feed has no lines.
    fn feed_point(&self, mouse: MouseEvent) -> Option<(usize, usize)> {
        let layout = &self.layout;
        let shown = layout.height.min(layout.total.saturating_sub(layout.start));
        let offset = usize::from(mouse.row)
            .saturating_sub(layout.top)
            .min(shown.checked_sub(1)?);
        let col = usize::from(mouse.column).saturating_sub(layout.left);
        Some((layout.start + offset, col))
    }

    /// Moves the end of the selection being dragged to where `mouse` is.
    fn drag_to(&mut self, mouse: MouseEvent) {
        let Some(at) = self.feed_point(mouse) else {
            return;
        };
        if let Some(drag) = self.drag.as_mut().filter(|d| d.held) {
            drag.head = at;
            drag.moved |= at != drag.anchor;
        }
    }

    /// Finishes an active drag without moving `head`, copying any selected text.
    fn finish_drag(&mut self) -> Option<Action> {
        let drag = self.drag.take()?;
        if !drag.moved {
            return None;
        }
        self.drag = Some(Drag {
            held: false,
            ..drag
        });
        let text = self.selected_text(&drag);
        if text.is_empty() {
            return None;
        }
        self.status_msg = Some("copied selection".into());
        Some(Action::Copy(text))
    }

    /// The button let go: the end of a drag, which copies what it selected,
    /// or a click.
    fn release(&mut self, mouse: MouseEvent) -> Option<Action> {
        self.drag_to(mouse);
        if self.drag.as_ref().is_some_and(|d| d.moved) {
            return self.finish_drag();
        }
        self.drag = None;
        let link = self
            .layout
            .links
            .iter()
            .find(|l| l.row == mouse.row && l.cols.contains(&mouse.column));
        if let Some(link) = link {
            let url = link.url.clone();
            self.status_msg = Some(format!("opening {url}"));
            return Some(Action::Host(TuiCommand::OpenUrl(url)));
        }
        self.click(mouse.row);
        None
    }

    /// What `drag` selects, as text: a line per feed line, each without the
    /// gutter it leads with or the spaces it ends in.
    fn selected_text(&self, drag: &Drag) -> String {
        let lines: Vec<String> = self
            .layout
            .text
            .iter()
            .enumerate()
            .filter_map(|(i, text)| {
                let cols = drag.cols(i)?;
                let gutter = self.layout.gutters.get(i).copied().unwrap_or(0);
                let start = cols.start.max(gutter);
                let line: String = text
                    .chars()
                    .skip(start)
                    .take(cols.end.saturating_sub(start))
                    .collect();
                Some(line.trim_end().to_string())
            })
            .collect();
        lines.join("\n").trim_end().to_string()
    }

    /// Selects the entry drawn on screen row `row` — or, when it is selected
    /// already and `row` is on its header, folds or unfolds it.
    fn click(&mut self, row: u16) {
        self.status_msg = None;
        let Some(offset) = usize::from(row).checked_sub(self.layout.top) else {
            return;
        };
        let line = self.layout.start + offset;
        if offset >= self.layout.height || line >= self.layout.total {
            return;
        }
        let Some(&(serial, ..)) = self
            .layout
            .spans
            .iter()
            .find(|(_, first, count)| (*first..first + count).contains(&line))
        else {
            return;
        };
        let Some(entry) = self.feed.position(serial).and_then(|i| self.feed.get(i)) else {
            return;
        };
        if entry.request().is_none() && entry.startup().is_none() {
            return;
        }
        if self.selected == Some(serial) {
            let on_head = self
                .layout
                .heads
                .iter()
                .any(|(s, rows)| *s == serial && rows.contains(&line));
            if on_head {
                self.toggle_fold(serial);
            }
        } else {
            self.selected = Some(serial);
        }
        // What was clicked stays under the pointer.
        self.pin(self.layout.start);
    }

    /// Folds what hangs under an entry if it is shown, and unfolds it if not.
    fn toggle_fold(&mut self, serial: u64) {
        let Some(entry) = self.feed.position(serial).and_then(|i| self.feed.get(i)) else {
            return;
        };
        let expanded = self.expanded(serial, entry);
        self.folds.insert(serial, !expanded);
    }

    /// The databases that are up with migrations they have not applied,
    /// Postgres's and ClickHouse's.
    pub fn pending_migrations(&self) -> impl Iterator<Item = &Database> {
        self.databases
            .iter()
            .filter(|db| db.state == UnitState::Active && !db.pending.is_empty())
    }

    /// Asks for the pending migrations of every database that has some to be
    /// applied, but those already being applied.
    fn migrate(&mut self) -> Option<Action> {
        let asked: Vec<(bool, String)> = self
            .pending_migrations()
            .map(|db| (db.clickhouse, db.name.clone()))
            .filter(|key| !self.migrating.contains(key))
            .collect();
        if asked.is_empty() {
            self.status_msg = Some(if self.migrating.is_empty() {
                "no pending migrations".into()
            } else {
                "already applying migrations".into()
            });
            return None;
        }
        self.migrating.extend(asked.iter().cloned());
        self.status_msg = Some(match asked.as_slice() {
            [(clickhouse, one)] => format!(
                "applying migrations for {}…",
                database_label(*clickhouse, one)
            ),
            many => format!("applying migrations for {} databases…", many.len()),
        });
        let (clickhouse, postgres): (Vec<_>, Vec<_>) = asked.into_iter().partition(|(ch, _)| *ch);
        Some(Action::Host(TuiCommand::Run(Command::Migrate {
            databases: postgres.into_iter().map(|(_, name)| name).collect(),
            clickhouse_databases: clickhouse.into_iter().map(|(_, name)| name).collect(),
        })))
    }

    /// Keyboard and OS interrupts have the same meaning in every view.
    pub fn interrupt(&mut self) {
        self.exit = Some(if !self.opened {
            Exit::Leave
        } else if self.info.proxy_url.is_empty()
            || self.services.iter().any(|s| {
                s.ready_at.is_none() && matches!(s.state, UnitState::Building | UnitState::Starting)
            })
        {
            Exit::Cancel
        } else {
            Exit::Interrupt
        });
    }

    pub fn outcome(&self) -> Outcome {
        let problems = self
            .open_problems()
            .filter(|item| !item.problem.previous_build)
            .map(|item| {
                let p = &item.problem;
                if p.unit.is_empty() {
                    p.summary.clone()
                } else {
                    format!("{} · {}", p.unit, p.summary)
                }
            })
            .collect();
        Outcome {
            exit: self.exit.unwrap_or(Exit::Ended(0)),
            problems,
        }
    }

    fn on_feed_key(&mut self, key: KeyEvent) -> Option<Action> {
        let page = match self.layout.height {
            0 => FALLBACK_PAGE,
            height => height,
        } as isize;
        // Alt or Cmd with an arrow goes all the way.
        let jump = key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::SUPER | KeyModifiers::META);
        match key.code {
            KeyCode::Down if jump => self.select_end(false),
            KeyCode::Up if jump => self.select_end(true),
            KeyCode::Down | KeyCode::Char('j') => self.select(1),
            KeyCode::Up | KeyCode::Char('k') => self.select(-1),
            KeyCode::PageDown => self.scroll(page),
            KeyCode::PageUp => self.scroll(-page),
            // Back to the live tail.
            KeyCode::End | KeyCode::Char('G') | KeyCode::Esc => {
                self.selected = None;
                self.anchor = None;
            }
            KeyCode::Enter => return self.open_inspector(),
            KeyCode::Char('e') => self.view = View::Errors(ErrorsView::default()),
            KeyCode::Char('f') => self.cycle_filter(),
            KeyCode::Char('z') => self.expand_startup = !self.expand_startup,
            KeyCode::Tab => match self.selected {
                Some(serial) => self.toggle_fold(serial),
                None => self.status_msg = Some("select a request to fold it".into()),
            },
            KeyCode::Left | KeyCode::Char('h') => {
                if let Some(serial) = self.selected {
                    self.folds.insert(serial, false);
                }
            }
            KeyCode::Right | KeyCode::Char('l') => {
                if let Some(serial) = self.selected {
                    self.folds.insert(serial, true);
                }
            }
            KeyCode::Char('w') => {
                let cold = self
                    .services
                    .iter()
                    .filter(|s| s.kind == UnitKind::Service && s.state == UnitState::Inactive)
                    .count();
                if cold == 0 {
                    self.status_msg = Some("no cold services".into());
                    return None;
                }
                self.status_msg = Some(format!("warming {cold} cold service(s)…"));
                return Some(Action::Host(TuiCommand::Run(Command::Warm {
                    service: String::new(),
                })));
            }
            _ => {}
        }
        None
    }

    /// Moves the selection to the next (`dir` > 0) or previous request or
    /// startup in the feed, keeping it on screen. Moving past the newest lets go of the feed
    /// again.
    fn select(&mut self, dir: isize) {
        let requests = self.selectable();
        let current = self
            .selected
            .and_then(|s| requests.iter().position(|r| *r == s));
        let next = match (current, dir > 0) {
            (None, false) => requests.len().checked_sub(1),
            (None, true) => None,
            (Some(i), false) => Some(i.saturating_sub(1)),
            (Some(i), true) => (i + 1 < requests.len()).then_some(i + 1),
        };
        match next {
            Some(i) => {
                self.selected = Some(requests[i]);
                self.reveal(requests[i]);
            }
            None => {
                self.selected = None;
                self.anchor = None;
            }
        }
    }

    /// Moves the selection to the oldest (`first`) or the newest request or
    /// startup in the feed.
    fn select_end(&mut self, first: bool) {
        let entries = self.selectable();
        let end = if first {
            entries.first()
        } else {
            entries.last()
        };
        if let Some(&serial) = end {
            self.selected = Some(serial);
            self.reveal(serial);
        }
    }

    /// The serials of the entries that can be selected: the requests and
    /// startups the filter shows, oldest first.
    fn selectable(&self) -> Vec<u64> {
        (0..self.feed.len())
            .filter(|&i| {
                let entry = self.feed.get(i).expect("in range");
                (entry.request().is_some() || entry.startup().is_some())
                    && self.entry_visible(entry)
            })
            .map(|i| self.feed.serial(i))
            .collect()
    }

    /// Pins the viewport so the entry with this serial is on screen, moving it
    /// as little as that takes.
    fn reveal(&mut self, serial: u64) {
        let Some(&(_, first, count)) = self.layout.spans.iter().find(|(s, _, _)| *s == serial)
        else {
            return;
        };
        let height = self.layout.height.max(1);
        let mut start = self.layout.start;
        if first + count > start + height {
            start = (first + count).saturating_sub(height);
        }
        if first < start {
            start = first;
        }
        self.pin(start);
    }

    /// Scrolls the feed by `delta` lines: positive toward the newest. Reaching
    /// the bottom goes back to following the tail.
    fn scroll(&mut self, delta: isize) {
        let max_start = self.layout.total.saturating_sub(self.layout.height) as isize;
        let start = (self.layout.start as isize + delta).clamp(0, max_start);
        if start == max_start {
            self.anchor = None;
            self.layout.start = max_start as usize;
        } else {
            self.pin(start as usize);
        }
    }

    /// Pins the viewport's top to line `start` of the current layout.
    fn pin(&mut self, start: usize) {
        self.layout.start = start;
        self.anchor = self
            .layout
            .spans
            .iter()
            .rev()
            .find(|(_, first, _)| *first <= start)
            .map(|(serial, first, _)| (*serial, start - first));
    }

    fn cycle_filter(&mut self) {
        self.min_level = match self.min_level {
            LogLevel::Debug => LogLevel::Info,
            LogLevel::Info => LogLevel::Warn,
            LogLevel::Warn => LogLevel::Error,
            LogLevel::Error => LogLevel::Trace,
            LogLevel::Trace => LogLevel::Debug,
        };
        // What was selected or pinned may be filtered out now.
        self.selected = None;
        self.anchor = None;
    }

    /// The label for the level filter, as shown in the key bar.
    pub fn filter_label(&self) -> String {
        match self.min_level {
            // Everything, the run's own narration included.
            LogLevel::Trace => "everything".to_string(),
            LogLevel::Debug => "all".to_string(),
            level => format!("≥{}", level.label().to_lowercase()),
        }
    }

    fn open_inspector(&mut self) -> Option<Action> {
        let serial = self.selected?;
        let entry = self.feed.position(serial).and_then(|i| self.feed.get(i))?;
        let trace_id = entry.request()?.trace.clone();
        let (trace, action) = if trace_id.is_empty() {
            (TraceState::Untraced, None)
        } else {
            (
                TraceState::Loading,
                Some(Action::Host(TuiCommand::Run(Command::FetchTrace {
                    trace_id,
                }))),
            )
        };
        self.view = View::Inspector(Inspector {
            entry: serial,
            trace,
            selected: 0,
            asked_ms: self.now_ms,
            refetch_at: None,
        });
        action
    }

    fn on_inspector_key(&mut self, key: KeyEvent) -> Option<Action> {
        let rows = match &self.view {
            View::Inspector(Inspector {
                trace: TraceState::Loaded(trace),
                ..
            }) => trace.spans.len(),
            _ => 0,
        };
        match key.code {
            KeyCode::Esc | KeyCode::Backspace => self.view = View::Feed,
            KeyCode::Down | KeyCode::Char('j') => {
                if let View::Inspector(i) = &mut self.view {
                    i.selected = (i.selected + 1).min(rows.saturating_sub(1));
                }
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if let View::Inspector(i) = &mut self.view {
                    i.selected = i.selected.saturating_sub(1);
                }
            }
            // The trace store is written a moment after the request ends; ask
            // again.
            KeyCode::Enter => {
                let trace_id = self.inspected()?.request()?.trace.clone();
                if trace_id.is_empty() {
                    return None;
                }
                if let View::Inspector(i) = &mut self.view {
                    i.trace = TraceState::Loading;
                    i.asked_ms = self.now_ms;
                    i.refetch_at = None;
                }
                return Some(Action::Host(TuiCommand::Run(Command::FetchTrace {
                    trace_id,
                })));
            }
            KeyCode::Char('r') => {
                let replay = self.replay()?;
                self.status_msg = Some(format!("replaying {} {}…", replay.method, replay.path));
                return Some(Action::Replay(replay));
            }
            KeyCode::Char('c') => {
                let curl = self.replay()?.as_curl();
                self.status_msg = Some("copied as curl".into());
                return Some(Action::Copy(curl));
            }
            KeyCode::Char('o') => {
                let (file, line) = self.inspector_source()?;
                return Some(Action::OpenEditor { file, line });
            }
            _ => {}
        }
        None
    }

    /// The inspected request as something that can be sent again: its method
    /// and path, with the headers and body its trace recorded, if it has one.
    pub fn replay(&self) -> Option<Replay> {
        let entry = self.inspected()?;
        let req = entry.request()?;
        if req.source != ReqSource::Http {
            return None;
        }
        let mut replay = Replay {
            base: self.gateway_url()?.trim_end_matches('/').to_string(),
            method: req.method.clone(),
            path: req.path.clone(),
            headers: Vec::new(),
            body: None,
        };
        if let View::Inspector(Inspector {
            trace: TraceState::Loaded(trace),
            ..
        }) = &self.view
        {
            let root = trace.spans.iter().find(|s| s.kind == SpanKind::Request);
            for (key, value) in root.map(|s| s.attrs.as_slice()).unwrap_or_default() {
                if let Some(name) = key.strip_prefix("request header ") {
                    // The proxy's and the connection's own; not the caller's to
                    // send.
                    let hop = ["host", "content-length", "traceparent", "connection"];
                    if !hop.contains(&name.to_ascii_lowercase().as_str()) {
                        replay.headers.push((name.to_string(), value.clone()));
                    }
                } else if key == "request body" {
                    replay.body = Some(value.clone());
                }
            }
        }
        Some(replay)
    }

    /// Where the selected span was started in the code, if its trace says.
    fn inspector_source(&self) -> Option<(String, u32)> {
        let View::Inspector(Inspector {
            trace: TraceState::Loaded(trace),
            selected,
            ..
        }) = &self.view
        else {
            return None;
        };
        let source = trace
            .spans
            .get(*selected)?
            .attrs
            .iter()
            .find(|(key, _)| key == "source")?;
        parse_location(&source.1)
    }

    /// Opens the policy view, or closes it if it is open. With nothing to
    /// show, says so instead.
    fn toggle_policies(&mut self) {
        if matches!(self.view, View::Policies(_)) {
            self.view = View::Feed;
        } else if self.policy.findings.is_empty() {
            self.status_msg = Some(match self.policy.policies {
                0 => "no policies configured".into(),
                _ => "all policies passing".into(),
            });
        } else {
            self.view = View::Policies(PoliciesView::default());
        }
    }

    fn on_policies_key(&mut self, key: KeyEvent) -> Option<Action> {
        let count = self.policy.findings.len();
        let View::Policies(view) = &mut self.view else {
            return None;
        };
        let selected = self.policy.findings.get(view.selected).cloned();
        match key.code {
            KeyCode::Esc | KeyCode::Backspace => self.view = View::Feed,
            KeyCode::Down | KeyCode::Char('j') => {
                view.selected = (view.selected + 1).min(count.saturating_sub(1));
            }
            KeyCode::Up | KeyCode::Char('k') => view.selected = view.selected.saturating_sub(1),
            KeyCode::Char('x') => view.expanded = !view.expanded,
            KeyCode::Char('c') => {
                let finding = selected?;
                self.status_msg = Some("copied".into());
                return Some(Action::Copy(match finding.rendered.is_empty() {
                    true => finding.message,
                    false => finding.rendered,
                }));
            }
            KeyCode::Enter | KeyCode::Char('o') => {
                let finding = selected?;
                if finding.file.is_empty() {
                    self.status_msg = Some("no file location in this finding".into());
                    return None;
                }
                return Some(Action::OpenEditor {
                    file: finding.file,
                    line: finding.line.max(1),
                });
            }
            _ => {}
        }
        None
    }

    fn on_errors_key(&mut self, key: KeyEvent) -> Option<Action> {
        let View::Errors(view) = &self.view else {
            return None;
        };
        let listed = self.listed_problems(view.show_resolved);
        let count = listed.len();
        let selected = listed.get(view.selected).map(|p| p.problem.clone());
        let View::Errors(view) = &mut self.view else {
            return None;
        };
        match key.code {
            KeyCode::Esc | KeyCode::Char('e') | KeyCode::Backspace => self.view = View::Feed,
            KeyCode::Down | KeyCode::Char('j') => {
                view.selected = (view.selected + 1).min(count.saturating_sub(1));
            }
            KeyCode::Up | KeyCode::Char('k') => view.selected = view.selected.saturating_sub(1),
            KeyCode::Char('a') => {
                view.show_resolved = !view.show_resolved;
                view.selected = 0;
            }
            KeyCode::Char('x') => view.expanded = !view.expanded,
            KeyCode::Char('r') => {
                let unit = selected.map(|p| p.unit).unwrap_or_default();
                self.status_msg = Some(match unit.as_str() {
                    "" => "retrying…".to_string(),
                    unit => format!("retrying {unit}…"),
                });
                return Some(Action::Host(TuiCommand::Run(Command::Retry { unit })));
            }
            KeyCode::Char('c') => {
                let problem = selected?;
                self.status_msg = Some("copied".into());
                return Some(Action::Copy(format!(
                    "{}: {}\n{}",
                    problem.unit, problem.summary, problem.detail
                )));
            }
            KeyCode::Enter | KeyCode::Char('o') => {
                let problem = selected?;
                let location = problem.detail.lines().find_map(find_location);
                let Some((file, line)) = location else {
                    self.status_msg = Some("no file location in this error".into());
                    return None;
                };
                return Some(Action::OpenEditor { file, line });
            }
            _ => {}
        }
        None
    }
}

impl Replay {
    /// The request as a `curl` command line.
    pub fn as_curl(&self) -> String {
        let mut cmd = format!(
            "curl -X {} {}",
            self.method,
            quote(&format!("{}{}", self.base, self.path))
        );
        for (name, value) in &self.headers {
            cmd.push_str(&format!(" -H {}", quote(&format!("{name}: {value}"))));
        }
        if let Some(body) = &self.body {
            cmd.push_str(&format!(" -d {}", quote(body)));
        }
        cmd
    }
}

/// Quotes `s` for a POSIX shell.
fn quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Reads `path:line` (optionally `:column`) where the whole string is one.
fn parse_location(s: &str) -> Option<(String, u32)> {
    let mut parts = s.trim().split(':');
    let file = parts.next()?;
    let line = parts.next()?.parse().ok()?;
    (!file.is_empty()).then(|| (file.to_string(), line))
}

/// Finds a `path:line` somewhere in a line of compiler or interpreter output:
/// `  ┌─ email/subscriptions.py:12:30`, `File "reports/main.py", line 3`.
fn find_location(text: &str) -> Option<(String, u32)> {
    // Python's traceback form.
    if let Some(rest) = text.trim_start().strip_prefix("File \"") {
        let (file, rest) = rest.split_once('"')?;
        let line = rest.split("line ").nth(1)?;
        let digits: String = line.chars().take_while(char::is_ascii_digit).collect();
        return Some((file.to_string(), digits.parse().ok()?));
    }
    text.split_whitespace().find_map(|word| {
        let word = word.trim_matches(|c: char| "()[]<>,\"'".contains(c));
        let looks_like_a_path = word.contains('.') || word.contains('/');
        parse_location(word).filter(|_| looks_like_a_path)
    })
}

fn kind_rank(k: UnitKind) -> u8 {
    match k {
        UnitKind::Service => 0,
        UnitKind::Frontend => 1,
    }
}

/// A database as the screen names it: a ClickHouse one says so, as it may
/// share a Postgres one's name.
pub(crate) fn database_label(clickhouse: bool, name: &str) -> String {
    match clickhouse {
        true => format!("clickhouse {name}"),
        false => name.to_string(),
    }
}

fn infra_rank(k: InfraKind) -> u8 {
    match k {
        InfraKind::Sql => 0,
        InfraKind::PubSub => 1,
        InfraKind::Objects => 2,
        InfraKind::Cache => 3,
        InfraKind::ClickHouse => 4,
        InfraKind::Traces => 5,
    }
}

/// Whether a row of an entry is shown, given the model's filter and fold state.
/// `unfold` shows a folded row whatever the fold state.
pub fn row_visible(model: &Model, row: &encore_run_model::Row, unfold: bool) -> bool {
    if row.rec.folded() && !model.expand_startup && !unfold {
        return false;
    }
    // Requests' calls and starts are structure, not chatter: always shown.
    match row.rec.ev {
        Ev::Log(_) | Ev::Output(_) | Ev::Note { .. } => row.level() >= model.min_level,
        _ => true,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    pub(crate) fn key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::empty())
    }

    pub(crate) fn code(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::empty())
    }

    // 2026-09-30T12:04:31.000Z
    pub(crate) const T0: u64 = 1_790_769_871_000;

    pub(crate) fn at(offset: u64, event: RunEvent) -> Stamped {
        Stamped {
            ts_ms: T0 + offset,
            event,
        }
    }

    pub(crate) fn start(id: u64, method: &str, path: &str, service: &str) -> RunEvent {
        RunEvent::RequestStarted(RequestStart {
            id,
            source: ReqSource::Http,
            method: method.into(),
            path: path.into(),
            service: service.into(),
            trace_id: format!("{id:032x}"),
            span_id: format!("{id:016x}"),
            parent_span_id: String::new(),
        })
    }

    pub(crate) fn end(id: u64, status: u32, duration_ms: u64) -> RunEvent {
        RunEvent::RequestEnded(RequestEnd {
            id,
            status,
            duration_ms,
            held_ms: 0,
            error: status >= 400,
        })
    }

    pub(crate) fn state(name: &str, kind: UnitKind, state: UnitState) -> RunEvent {
        RunEvent::ServiceState(ServiceState::new(name, kind, state))
    }

    pub(crate) fn problem(id: &str, unit: &str) -> RunEvent {
        RunEvent::Problem(Problem {
            id: id.into(),
            unit: unit.into(),
            unit_kind: UnitKind::Service,
            resource: String::new(),
            kind: ProblemKind::Startup,
            summary: "failed to start · exit code 1".into(),
            detail: "Traceback (most recent call last):\n  File \"reports/main.py\", line 3, in <module>\nModuleNotFoundError: No module named 'openpyxl'".into(),
            command: "uv run python -m reports".into(),
            exit_code: Some(1),
            attempts: 1,
            previous_build: false,
        })
    }

    /// A report with a blocking finding, a warning, and one policy that
    /// can't be read.
    pub(crate) fn policy_report() -> RunEvent {
        let violation = |policy: &str, blocking: bool| PolicyFinding {
            related: Vec::new(),
            label: String::new(),
            kind: PolicyFindingKind::Violation,
            blocking,
            policy: policy.into(),
            domain: String::new(),
            subject: "resource_link:reports->postgres_database:ledger".into(),
            message: "reports writes PCI data".into(),
            rendered: format!(
                "error[ENC0061]: policy violation in `{policy}`: reports writes PCI data\n --> reports/api.ts:6:9"
            ),
            file: "reports/api.ts".into(),
            line: 6,
        };
        RunEvent::PolicyReport(PolicyReport {
            findings: vec![
                violation("pci-writes", true),
                violation("kept-inside", false),
            ],
            policies: 2,
        })
    }

    fn model() -> Model {
        Model::new(TimeFmt::utc())
    }

    #[test]
    fn the_latest_policy_report_replaces_the_last() {
        let mut m = model();
        m.apply(at(0, policy_report()));
        assert_eq!(m.policy.findings.len(), 2);
        assert_eq!(m.policy.blocking(), 1);
        m.apply(at(
            10,
            RunEvent::PolicyReport(PolicyReport {
                findings: vec![],
                policies: 2,
            }),
        ));
        assert!(m.policy.findings.is_empty());
    }

    #[test]
    fn p_opens_the_policy_findings_and_closes_them() {
        let mut m = model();
        // With nothing found, it says so rather than open an empty view.
        m.on_key(key('p'));
        assert!(matches!(m.view, View::Feed));
        assert_eq!(m.status_msg.as_deref(), Some("no policies configured"));

        m.apply(at(0, policy_report()));
        m.on_key(key('p'));
        assert!(matches!(m.view, View::Policies(_)));
        m.on_key(key('j'));
        let View::Policies(view) = &m.view else {
            panic!("the policies view")
        };
        assert_eq!(view.selected, 1);
        assert_eq!(
            m.on_key(KeyEvent::from(KeyCode::Enter)),
            Some(Action::OpenEditor {
                file: "reports/api.ts".into(),
                line: 6
            })
        );
        m.on_key(key('p'));
        assert!(matches!(m.view, View::Feed));

        // A report with fewer findings keeps the selection on one.
        m.on_key(key('p'));
        m.on_key(key('j'));
        m.apply(at(
            10,
            RunEvent::PolicyReport(PolicyReport {
                findings: vec![match policy_report() {
                    RunEvent::PolicyReport(r) => r.findings[0].clone(),
                    _ => unreachable!(),
                }],
                policies: 2,
            }),
        ));
        let View::Policies(view) = &m.view else {
            panic!("the policies view")
        };
        assert_eq!(view.selected, 0);
    }

    /// A model with `n` completed requests, laid out as a screen `height` lines
    /// tall would (one line per request).
    fn with_requests(n: u64, height: usize) -> Model {
        let mut m = model();
        for id in 1..=n {
            m.apply(at(id * 10, start(id, "GET", "/x", "orders")));
            m.apply(at(id * 10 + 5, end(id, 200, 5)));
        }
        relayout(&mut m, height);
        m
    }

    /// Lays the feed out as the renderer would, one line per entry.
    fn relayout(m: &mut Model, height: usize) {
        let spans: Vec<(u64, usize, usize)> = (0..m.feed.len())
            .map(|i| (m.feed.serial(i), i, 1))
            .collect();
        m.set_layout(0, height, spans.len(), spans);
    }

    #[test]
    fn alt_or_cmd_with_an_arrow_selects_the_oldest_or_the_newest() {
        let mut m = with_requests(30, 10);
        m.on_key(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
        assert_eq!(m.selected, Some(m.feed.serial(0)));
        assert_eq!(m.layout.start, 0);

        m.on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::SUPER));
        assert_eq!(m.selected, Some(m.feed.serial(29)));
        assert_eq!(m.layout.start, 20);
    }

    #[test]
    fn a_request_is_in_the_feed_from_the_moment_it_starts() {
        let mut m = model();
        m.apply(at(0, start(1, "POST", "/orders", "orders")));
        assert_eq!(m.feed.len(), 1);
        assert!(m.feed.get(0).unwrap().in_flight());
        assert!(m.animating());

        m.apply(at(88, end(1, 500, 88)));
        assert_eq!(m.feed.len(), 1);
        assert_eq!(m.feed.get(0).unwrap().request_end().unwrap().status, 500);
        assert!(!m.animating());
    }

    #[test]
    fn failed_requests_are_counted_overall_and_per_service() {
        let mut m = model();
        m.apply(at(0, state("orders", UnitKind::Service, UnitState::Active)));
        m.apply(at(0, state("users", UnitKind::Service, UnitState::Active)));
        for (id, svc, status) in [
            (1, "orders", 500),
            (2, "orders", 404),
            (3, "users", 200),
            (4, "orders", 0),
        ] {
            m.apply(at(id * 10, start(id, "GET", "/x", svc)));
            m.apply(at(id * 10 + 1, end(id, status, 1)));
        }
        // A 4xx is the caller's mistake, not the service's failure.
        assert_eq!(m.failed_requests, 2);
        let errors: Vec<(&str, u32)> = m
            .services
            .iter()
            .map(|s| (s.name.as_str(), s.errors))
            .collect();
        assert_eq!(errors, [("orders", 2), ("users", 0)]);
    }

    #[test]
    fn a_bare_transition_keeps_what_an_earlier_update_reported() {
        let mut m = model();
        m.apply(at(
            0,
            RunEvent::ServiceState(ServiceState {
                port: Some(4102),
                lang: "go".into(),
                ..ServiceState::new("orders", UnitKind::Service, UnitState::Starting)
            }),
        ));
        m.apply(at(
            10,
            state("orders", UnitKind::Service, UnitState::Active),
        ));
        let svc = &m.services[0];
        assert_eq!((svc.port, svc.lang.as_str()), (Some(4102), "go"));
        assert_eq!(svc.ready_at, Some(T0 + 10));
    }

    #[test]
    fn a_start_made_for_a_request_names_the_request() {
        let mut m = model();
        m.apply(at(0, start(7, "POST", "/invoices", "billing")));
        m.apply(at(
            1,
            RunEvent::ServiceState(ServiceState {
                cause: Some(Cause {
                    request_id: Some(7),
                    text: String::new(),
                }),
                ..ServiceState::new("billing", UnitKind::Service, UnitState::Starting)
            }),
        ));
        assert_eq!(m.services[0].cause, "by POST /invoices");
    }

    #[test]
    fn services_come_before_frontends_and_infra_keeps_a_fixed_order() {
        let mut m = model();
        let infra = |kind| {
            RunEvent::InfraState(InfraState {
                kind,
                state: UnitState::Active,
                endpoint: None,
                children: None,
            })
        };
        m.apply(at(0, infra(InfraKind::Objects)));
        m.apply(at(0, infra(InfraKind::Sql)));
        m.apply(at(0, state("web", UnitKind::Frontend, UnitState::Active)));
        m.apply(at(0, state("users", UnitKind::Service, UnitState::Active)));
        m.apply(at(
            0,
            state("orders", UnitKind::Service, UnitState::Starting),
        ));
        let names: Vec<&str> = m.services.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["orders", "users", "web"]);
        let kinds: Vec<InfraKind> = m.infra.iter().map(|i| i.kind).collect();
        assert_eq!(kinds, [InfraKind::Sql, InfraKind::Objects]);
    }

    #[test]
    fn an_infra_update_without_children_keeps_the_ones_it_had() {
        let mut m = model();
        let objects = |children| {
            RunEvent::InfraState(InfraState {
                kind: InfraKind::Objects,
                state: UnitState::Active,
                endpoint: None,
                children,
            })
        };
        m.apply(at(
            0,
            objects(Some(vec![InfraChild {
                name: "receipts".into(),
                status: "128 objs".into(),
            }])),
        ));
        m.apply(at(1, objects(None)));
        assert_eq!(m.infra[0].children.len(), 1);
    }

    #[test]
    fn selecting_walks_requests_and_letting_go_returns_to_the_tail() {
        let mut m = with_requests(20, 5);
        assert!(m.following_tail());

        m.on_key(code(KeyCode::Up));
        assert_eq!(m.selected, Some(19), "the newest request");
        m.on_key(code(KeyCode::Up));
        assert_eq!(m.selected, Some(18));
        // Selecting pins the view, so new requests don't carry it away.
        assert!(!m.following_tail());

        m.on_key(code(KeyCode::Down));
        m.on_key(code(KeyCode::Down));
        assert_eq!(m.selected, None, "past the newest lets go");
        assert!(m.following_tail());
    }

    #[test]
    fn the_selection_is_kept_on_screen() {
        let mut m = with_requests(20, 5);
        for _ in 0..8 {
            m.on_key(code(KeyCode::Up));
            relayout(&mut m, 5);
        }
        // Eight up from the tail is entry 12, which the tail view (15..20)
        // didn't show.
        assert_eq!(m.selected, Some(12));
        assert_eq!(m.layout.start, 12);
    }

    #[test]
    fn a_pinned_view_holds_its_place_as_the_feed_grows() {
        let mut m = with_requests(20, 5);
        m.on_key(code(KeyCode::PageUp));
        relayout(&mut m, 5);
        assert_eq!(m.layout.start, 10);

        m.apply(at(900, start(99, "GET", "/y", "orders")));
        relayout(&mut m, 5);
        assert_eq!(m.layout.start, 10, "not dragged to the new line");

        m.on_key(key('G'));
        relayout(&mut m, 5);
        assert_eq!(m.layout.start, 16);
    }

    #[test]
    fn scrolling_to_the_bottom_follows_the_tail_again() {
        let mut m = with_requests(20, 5);
        m.on_key(code(KeyCode::PageUp));
        relayout(&mut m, 5);
        assert!(!m.following_tail());
        m.on_key(code(KeyCode::PageDown));
        assert!(m.following_tail());
    }

    #[test]
    fn the_filter_cycles_and_lets_go_of_the_selection() {
        let mut m = with_requests(3, 5);
        m.on_key(code(KeyCode::Up));
        assert!(m.selected.is_some());
        assert_eq!(m.filter_label(), "all");

        m.on_key(key('f'));
        assert_eq!(m.min_level, LogLevel::Info);
        assert_eq!(m.filter_label(), "≥info");
        assert_eq!(m.selected, None);

        for _ in 0..3 {
            m.on_key(key('f'));
        }
        assert_eq!(m.filter_label(), "everything");
    }

    #[test]
    fn enter_opens_the_inspector_and_asks_for_the_trace() {
        let mut m = with_requests(2, 5);
        m.on_key(code(KeyCode::Up));
        let action = m.on_key(code(KeyCode::Enter));
        assert_eq!(
            action,
            Some(Action::Host(TuiCommand::Run(Command::FetchTrace {
                trace_id: format!("{:032x}", 2),
            })))
        );
        assert!(matches!(
            m.view,
            View::Inspector(Inspector {
                trace: TraceState::Loading,
                ..
            })
        ));

        // The answer lands in the inspector that asked for it.
        m.apply(at(
            100,
            RunEvent::Trace(TraceView {
                trace_id: format!("{:032x}", 2),
                spans: vec![],
                error: Some("no trace was recorded for this request".into()),
                complete: true,
            }),
        ));
        assert!(matches!(
            m.view,
            View::Inspector(Inspector {
                trace: TraceState::Loaded(_),
                ..
            })
        ));
        m.on_key(code(KeyCode::Esc));
        assert!(matches!(m.view, View::Feed));
    }

    /// The trace of request 2, two spans long.
    fn trace_of_2(complete: bool) -> RunEvent {
        let span = |depth, label: &str| SpanView {
            kind: SpanKind::Request,
            depth,
            label: label.into(),
            start_ms: 0.0,
            dur_ms: 1.0,
            error: false,
            attrs: Vec::new(),
            orphan: false,
            service: String::new(),
            span_kind: String::new(),
            resource: Vec::new(),
            scope: String::new(),
            span_id: String::new(),
            events: Vec::new(),
            links: Vec::new(),
        };
        RunEvent::Trace(TraceView {
            trace_id: format!("{:032x}", 2),
            spans: vec![span(0, "GET /x"), span(1, "load")],
            error: None,
            complete,
        })
    }

    #[test]
    fn the_inspector_asks_again_until_the_trace_is_complete() {
        // Request 2 ended at T0 + 25.
        let mut m = with_requests(2, 5);
        m.on_key(code(KeyCode::Up));
        m.on_key(code(KeyCode::Enter));
        let fetch = Some(TuiCommand::Run(Command::FetchTrace {
            trace_id: format!("{:032x}", 2),
        }));
        // Nothing is asked again while an answer is awaited.
        assert_eq!(m.tick(T0 + 5_000), None);

        m.apply(at(5_000, trace_of_2(false)));
        m.on_key(code(KeyCode::Down));
        assert!(m.animating());
        assert_eq!(m.tick(T0 + 5_100), None);
        assert_eq!(m.tick(T0 + 5_500), fetch);
        assert_eq!(m.tick(T0 + 6_000), None);

        // The answer replaces the trace in place, the selection kept.
        m.apply(at(6_100, trace_of_2(true)));
        assert!(matches!(
            m.view,
            View::Inspector(Inspector {
                trace: TraceState::Loaded(_),
                selected: 1,
                ..
            })
        ));
        // Complete, and its request long over: nothing more to ask.
        assert!(!m.animating());
        assert_eq!(m.tick(T0 + 20_000), None);
    }

    #[test]
    fn a_trace_read_just_after_its_request_is_read_again() {
        // A service's spans may not have been sent yet, leaving nothing
        // missing to notice.
        let mut m = with_requests(2, 5);
        m.on_key(code(KeyCode::Up));
        m.on_key(code(KeyCode::Enter));
        m.apply(at(100, trace_of_2(true)));
        assert_eq!(
            m.tick(T0 + 600),
            Some(TuiCommand::Run(Command::FetchTrace {
                trace_id: format!("{:032x}", 2),
            }))
        );
        m.apply(at(3_000, trace_of_2(true)));
        assert_eq!(m.tick(T0 + 4_000), None);
    }

    #[test]
    fn the_inspector_stops_asking_after_a_while() {
        let mut m = with_requests(2, 5);
        m.on_key(code(KeyCode::Up));
        m.on_key(code(KeyCode::Enter));
        m.apply(at(40_000, trace_of_2(false)));
        assert!(!m.animating());
        assert_eq!(m.tick(T0 + 41_000), None);
    }

    #[test]
    fn a_trace_for_some_other_request_is_ignored() {
        let mut m = with_requests(2, 5);
        m.on_key(code(KeyCode::Up));
        m.on_key(code(KeyCode::Enter));
        m.apply(at(
            100,
            RunEvent::Trace(TraceView {
                trace_id: "someone-elses".into(),
                ..Default::default()
            }),
        ));
        assert!(matches!(
            m.view,
            View::Inspector(Inspector {
                trace: TraceState::Loading,
                ..
            })
        ));
    }

    #[test]
    fn a_request_is_copied_as_curl_with_what_its_trace_recorded() {
        let mut m = model();
        m.apply(at(
            0,
            RunEvent::Gateways(Gateways {
                urls: vec![("api".into(), "http://localhost:4000".into())],
                default_gateway: "api".into(),
            }),
        ));
        m.apply(at(1, start(1, "POST", "/orders", "orders")));
        m.apply(at(2, end(1, 500, 1)));
        relayout(&mut m, 5);
        m.on_key(code(KeyCode::Up));
        m.on_key(code(KeyCode::Enter));
        m.apply(at(
            3,
            RunEvent::Trace(TraceView {
                trace_id: format!("{:032x}", 1),
                spans: vec![SpanView {
                    kind: SpanKind::Request,
                    depth: 0,
                    label: "orders.Create".into(),
                    start_ms: 0.0,
                    dur_ms: 1.0,
                    error: true,
                    orphan: false,
                    service: String::new(),
                    span_kind: String::new(),
                    resource: Vec::new(),
                    scope: String::new(),
                    span_id: String::new(),
                    events: Vec::new(),
                    links: Vec::new(),
                    attrs: vec![
                        (
                            "request header content-type".into(),
                            "application/json".into(),
                        ),
                        ("request header host".into(), "localhost:4000".into()),
                        ("request body".into(), r#"{"note":"it's"}"#.into()),
                    ],
                }],
                error: None,
                complete: true,
            }),
        ));
        assert_eq!(
            m.on_key(key('c')),
            Some(Action::Copy(
                r#"curl -X POST 'http://localhost:4000/orders' -H 'content-type: application/json' -d '{"note":"it'\''s"}'"#
                    .to_string()
            ))
        );
        let Some(Action::Replay(replay)) = m.on_key(key('r')) else {
            panic!("expected a replay");
        };
        assert_eq!(
            (replay.method.as_str(), replay.path.as_str()),
            ("POST", "/orders")
        );
    }

    #[test]
    fn a_removed_unit_goes_with_its_problems_and_only_its() {
        let mut m = model();
        m.apply(at(0, state("web", UnitKind::Service, UnitState::Failed)));
        m.apply(at(0, state("web", UnitKind::Frontend, UnitState::Failed)));
        m.apply(at(1, problem("crash/web", "web")));
        let mut frontend = problem("startup/web", "web");
        if let RunEvent::Problem(p) = &mut frontend {
            p.unit_kind = UnitKind::Frontend;
        }
        m.apply(at(1, frontend));

        let mut removed = ServiceState::new("web", UnitKind::Service, UnitState::Inactive);
        removed.removed = true;
        m.apply(at(2, RunEvent::ServiceState(removed)));

        let kinds: Vec<UnitKind> = m.services.iter().map(|s| s.kind).collect();
        assert_eq!(kinds, [UnitKind::Frontend]);
        let open: Vec<&str> = m.open_problems().map(|p| p.problem.id.as_str()).collect();
        assert_eq!(open, ["startup/web"]);
    }

    #[test]
    fn a_problem_is_updated_in_place_and_resolved_by_id() {
        let mut m = model();
        m.apply(at(0, problem("startup/reports", "reports")));
        let mut again = problem("startup/reports", "reports");
        if let RunEvent::Problem(p) = &mut again {
            p.attempts = 3;
        }
        m.apply(at(10, again));
        assert_eq!(m.problems.len(), 1);
        assert_eq!(m.problems[0].problem.attempts, 3);
        assert_eq!(m.outcome().problems.len(), 1);
        assert_eq!(m.open_problems().count(), 1);

        m.apply(at(20, RunEvent::ProblemResolved("startup/reports".into())));
        assert_eq!(m.open_problems().count(), 0);
        assert!(m.outcome().problems.is_empty());
        // Still there to look back on.
        assert_eq!(m.listed_problems(true).len(), 1);
        assert_eq!(m.listed_problems(false).len(), 0);
    }

    #[test]
    fn the_errors_view_retries_and_opens_the_file_the_error_names() {
        let mut m = model();
        m.apply(at(0, problem("startup/reports", "reports")));
        m.on_key(key('e'));
        assert!(matches!(m.view, View::Errors(_)));

        assert_eq!(
            m.on_key(key('r')),
            Some(Action::Host(TuiCommand::Run(Command::Retry {
                unit: "reports".into()
            })))
        );
        assert_eq!(
            m.on_key(code(KeyCode::Enter)),
            Some(Action::OpenEditor {
                file: "reports/main.py".into(),
                line: 3
            })
        );
        m.on_key(code(KeyCode::Esc));
        assert!(matches!(m.view, View::Feed));
    }

    #[test]
    fn file_locations_are_found_in_compiler_and_traceback_output() {
        assert_eq!(
            find_location("   ┌─ email/subscriptions.py:12:30"),
            Some(("email/subscriptions.py".into(), 12))
        );
        assert_eq!(
            find_location("  File \"reports/main.py\", line 3, in <module>"),
            Some(("reports/main.py".into(), 3))
        );
        assert_eq!(
            find_location("error: src/main.rs:41:9: mismatched types"),
            Some(("src/main.rs".into(), 41))
        );
        assert_eq!(find_location("exit code 1 after 12:04:31"), None);
    }

    #[test]
    fn warming_asks_the_run_only_when_something_is_cold() {
        let mut m = model();
        m.apply(at(0, state("users", UnitKind::Service, UnitState::Active)));
        assert_eq!(m.on_key(key('w')), None);

        m.apply(at(
            1,
            state("reports", UnitKind::Service, UnitState::Inactive),
        ));
        assert_eq!(
            m.on_key(key('w')),
            Some(Action::Host(TuiCommand::Run(Command::Warm {
                service: String::new()
            })))
        );
    }

    #[test]
    fn foreground_keys_are_distinct_and_joined_keys_only_leave() {
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        for (opened, key, exit) in [
            (true, key('q'), Exit::Background),
            (true, ctrl_c, Exit::Interrupt),
            (false, key('q'), Exit::Leave),
            (false, ctrl_c, Exit::Leave),
        ] {
            let mut m = model();
            m.opened = opened;
            m.info.proxy_url = "http://127.0.0.1:4000".into();
            m.on_key(key);
            assert_eq!(m.exit, Some(exit));
        }
    }

    #[test]
    fn interrupt_during_startup_cancels() {
        let mut m = model();
        m.opened = true;
        m.interrupt();
        assert_eq!(m.outcome().exit, Exit::Cancel);
    }

    #[test]
    fn help_preserves_the_view_and_does_not_pass_commands_through() {
        let mut m = model();
        m.on_key(key('e'));
        m.on_key(key('?'));
        assert!(m.help);
        assert!(m.on_key(key('r')).is_none());
        m.on_key(KeyEvent::from(KeyCode::Esc));
        assert!(!m.help);
        assert!(matches!(m.view, View::Errors(_)));
    }

    #[test]
    fn exit_event_quits_with_code() {
        let mut m = model();
        m.apply(at(0, RunEvent::Exit(3)));
        assert_eq!(m.outcome().exit, Exit::Ended(3));
    }

    #[test]
    fn frontend_requests_are_skipped_from_the_feed() {
        let mut m = model();
        m.apply(at(
            0,
            RunEvent::ServiceState(ServiceState {
                url: Some("http://frontend.localhost:4000".into()),
                ..ServiceState::new("frontend", UnitKind::Service, UnitState::Inactive)
            }),
        ));
        m.apply(at(
            1,
            RunEvent::ServiceState(ServiceState::new(
                "web",
                UnitKind::Frontend,
                UnitState::Inactive,
            )),
        ));
        m.apply(at(
            2,
            RunEvent::ServiceState(ServiceState::new(
                "site",
                UnitKind::Service,
                UnitState::Active,
            )),
        ));

        // Requests to both service-hosted and file-declared frontends are
        // skipped (including failed responses), without affecting failed count.
        m.apply(at(10, start(1, "GET", "/", "frontend")));
        // A cold start triggered by a skipped frontend request still shows up
        // as a standalone startup entry.
        m.apply(at(
            12,
            RunEvent::ServiceState(ServiceState {
                cause: Some(Cause {
                    request_id: Some(1),
                    text: String::new(),
                }),
                ..ServiceState::new("frontend", UnitKind::Service, UnitState::Starting)
            }),
        ));
        m.apply(at(
            15,
            RunEvent::ServiceState(ServiceState::new(
                "frontend",
                UnitKind::Service,
                UnitState::Active,
            )),
        ));
        m.apply(at(20, end(1, 500, 10)));

        m.apply(at(30, start(2, "GET", "/app.js", "web")));
        m.apply(at(35, end(2, 200, 5)));

        // A backend service request still appears normally.
        m.apply(at(40, start(3, "GET", "/site", "site")));
        m.apply(at(45, end(3, 200, 5)));

        assert_eq!(m.failed_requests, 0);
        let requests: Vec<&str> = (0..m.feed.len())
            .filter_map(|i| m.feed.get(i)?.request().map(|r| r.svc.as_str()))
            .collect();
        assert_eq!(requests, vec!["site"]);
        let startups: Vec<&str> = (0..m.feed.len())
            .filter_map(|i| m.feed.get(i)?.startup().map(|s| s.svc.as_str()))
            .collect();
        assert_eq!(startups, vec!["frontend"]);
    }
}
