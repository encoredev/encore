//! The plain rendering of a run: [`Record`]s as text for people.
//!
//! This is what `encore run` prints when it isn't drawing the TUI, and what
//! `encore logs` prints. It formats an ordered record stream (see
//! [`Serializer`](crate::Serializer)) one record at a time; the little it
//! remembers between records is what spacing needs — which entry the last
//! line belonged to, and when — and whether a parse problem's errors were
//! just printed as diagnostics.
//!
//! Every line leads with its timestamp, so each can be read and grepped on its
//! own; the tree drawn after it is the entry's structure.

use crate::event::{ProblemKind, ReqSource, UnitKind};
use crate::record::{Ev, Level, LogRec, Record, ReqEnd, ReqStart, StartupEnd};
use crate::time::{TimeFmt, human_ms};

/// `▲ policies: 2 findings, 1 blocking`: how a policy report with findings
/// is summed up, in the plain output and the TUI alike.
pub fn policy_summary(findings: usize, blocking: u32) -> String {
    let noun = if findings == 1 { "finding" } else { "findings" };
    match blocking {
        0 => format!("▲ policies: {findings} {noun}"),
        n => format!("▲ policies: {findings} {noun}, {n} blocking"),
    }
}

/// The app name comes from a directory entry. Keep it on one terminal
/// line, without changing the app name in structured output.
pub fn display_app_name(name: &str) -> std::borrow::Cow<'_, str> {
    if name.contains(char::is_control) {
        name.escape_debug().to_string().into()
    } else {
        name.into()
    }
}

/// A gap in the stream longer than this is pointed out.
const QUIET_MS: u64 = 30_000;
/// The width of the path column.
const PATH_WIDTH: usize = 22;

/// Whether to color the output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    Plain,
    Ansi,
}

/// Formats an ordered record stream as text. See the module docs.
pub struct Pretty {
    time: TimeFmt,
    style: Style,
    /// Show folded startup output rather than only counting it.
    pub expand: bool,
    /// Show the run's routine narration (what the structured records already
    /// say in another form).
    pub narration: bool,
    /// The entry the last line belonged to.
    last_entry: String,
    /// Whether that entry was written as a block (more than one line).
    last_was_block: bool,
    /// Whether the last thing written was a blank line.
    last_blank: bool,
    /// The latest timestamp written so far.
    latest_ts: u64,
    /// The service of the entry being written, so a line only names its
    /// service when it is someone else's.
    entry_svc: String,
    /// Whether the run being printed follows changes: has what a change
    /// leaves stale rebuilt at once. One that does not leaves it stale.
    following: bool,
    /// Whether an error diagnostic was written since the last parse problem.
    /// The parse problem that follows is those errors again, so it is
    /// written without them; one that comes without them (to a client that
    /// attached later) brings them along.
    diagnosed: bool,
    /// The start of a reload not yet written: held until the reload says
    /// more, and dropped with its end if that changed nothing running.
    held_reload: Option<Record>,
}

impl Pretty {
    pub fn new(time: TimeFmt, style: Style) -> Self {
        Self {
            time,
            style,
            expand: false,
            narration: false,
            last_entry: String::new(),
            last_was_block: false,
            last_blank: true,
            latest_ts: 0,
            entry_svc: String::new(),
            // Until a run says otherwise: what was recorded before runs said
            // was of runs that did.
            following: true,
            diagnosed: false,
            held_reload: None,
        }
    }

    /// Formats one record as zero or more lines.
    ///
    /// A reload that changed nothing running is not written at all: its
    /// start is held until the reload says more — a diagnostic, its end —
    /// and dropped with an end that left nothing stale.
    pub fn lines(&mut self, rec: &Record) -> Vec<String> {
        if rec.depth == 0 && matches!(rec.ev, Ev::ReloadStart { .. }) {
            // One still held never ended: it is written as it began.
            let out = self.finish();
            self.held_reload = Some(rec.clone());
            return out;
        }
        let held = self.held_reload.take_if(|held| held.entry == rec.entry);
        match held {
            Some(_) if rec.reload_without_effect() => Vec::new(),
            // Something under it that is not written either: still nothing
            // to say about the reload.
            Some(held) if !rec.closes_entry() && self.unwritten(rec) => {
                let out = self.write(rec);
                self.held_reload = Some(held);
                out
            }
            Some(held) => {
                let mut out = self.write(&held);
                out.extend(self.write(rec));
                out
            }
            None => self.write(rec),
        }
    }

    /// The lines of whatever is still held, for when there is nothing more
    /// to come: a reload whose end was never read is written as it began.
    pub fn finish(&mut self) -> Vec<String> {
        match self.held_reload.take() {
            Some(held) => self.write(&held),
            None => Vec::new(),
        }
    }

    /// Takes in a record that is not to be written — one a filter left out
    /// — for what it says about the run: whether the run follows changes,
    /// which says what a reload came to.
    pub fn skip(&mut self, rec: &Record) {
        self.take_in(rec);
    }

    fn take_in(&mut self, rec: &Record) {
        if let Ev::RunStart { watch, .. } = &rec.ev {
            self.following = *watch;
        }
    }

    /// Whether `rec` is written as no lines at all.
    fn unwritten(&self, rec: &Record) -> bool {
        (rec.folded() && !self.expand) || self.body(rec).is_empty()
    }

    /// Formats one record as zero or more lines, as it is.
    fn write(&mut self, rec: &Record) -> Vec<String> {
        if rec.folded() && !self.expand {
            return Vec::new();
        }
        self.take_in(rec);
        let body = self.body(rec);
        match &rec.ev {
            Ev::Diagnostic {
                level: Level::Error,
                ..
            } => self.diagnosed = true,
            Ev::Problem {
                kind: ProblemKind::Parse,
                ..
            } => self.diagnosed = false,
            _ => {}
        }
        if body.is_empty() {
            return Vec::new();
        }

        let mut out = Vec::new();
        let new_entry = rec.entry != self.last_entry;
        // A block is anything but a lone line: an entry that opens, or a line
        // inside one.
        let block = rec.depth > 0 || rec.opens_entry();
        if self.latest_ts != 0 && rec.ts > self.latest_ts.saturating_add(QUIET_MS) {
            out.push(self.dim(&format!(
                "{} {} quiet {}",
                "─".repeat(self.time.stamp_width()),
                human_ms(rec.ts - self.latest_ts),
                "─".repeat(40)
            )));
            self.last_blank = false;
        } else if new_entry && (block || self.last_was_block) && !self.last_blank {
            // Blocks are set apart; runs of single lines stay tight.
            out.push(String::new());
        }
        if new_entry {
            self.last_entry.clone_from(&rec.entry);
            self.last_was_block = false;
            self.entry_svc.clear();
        }
        self.last_was_block |= block;
        self.last_blank = false;
        self.latest_ts = self.latest_ts.max(rec.ts);
        if rec.depth == 0
            && let Some(svc) = rec.service()
        {
            self.entry_svc = svc.to_string();
        }

        let ts = self.dim(&self.time.stamp(rec.ts));
        let indent = " ".repeat(self.time.stamp_width());
        for (i, line) in body.iter().enumerate() {
            // Continuation lines of a multi-line record (a rendered diagnostic)
            // hang under the first, without a timestamp of their own.
            let lead = if i == 0 { ts.as_str() } else { indent.as_str() };
            out.push(format!("{lead} {line}").trim_end().to_string());
        }
        out
    }

    /// The record's lines, without their timestamp.
    fn body(&self, rec: &Record) -> Vec<String> {
        let tree = self.dim(&"│ ".repeat(rec.depth as usize));
        let one = |s: String| vec![format!("{tree}{s}")];
        match &rec.ev {
            Ev::RunStart {
                app,
                namespace,
                watch,
            } => {
                let watching = if *watch {
                    " · watching for changes"
                } else {
                    ""
                };
                one(format!(
                    "{} {} · namespace {namespace}{watching}",
                    self.accent("encore run"),
                    display_app_name(app)
                ))
            }
            Ev::Gateway { name, url, default } => {
                let mark = if *default { " (default)" } else { "" };
                one(format!("gateway {name}{mark}: {}", self.accent(url)))
            }
            Ev::Dashboard { url } => one(format!("dev dashboard: {}", self.accent(url))),
            Ev::ExternalDatabase { name, server, by } => one(format!(
                "database {name}: {} {}",
                self.accent(server),
                self.dim(&format!("(by {by})"))
            )),
            Ev::ExternalTopic { name, broker, by } => one(format!(
                "topic {name}: {} {}",
                self.accent(broker),
                self.dim(&format!("(by {by})"))
            )),
            Ev::RunExit { code } => one(match code {
                0 => "stopped".to_string(),
                code => self.paint(&format!("stopped with exit code {code}"), CRIT),
            }),

            Ev::RequestStart(start) => {
                let mut line = format!("{}{}", self.request_cols(start), self.dim(&start.svc));
                if rec.continued {
                    line.push_str(&self.paint("  (continued)", WARN));
                }
                if let Some(trace) = start.trace.get(..8) {
                    line.push_str(&self.dim(&format!("  trace {trace}")));
                }
                one(line)
            }
            Ev::Request { start, end } => one(format!(
                "{}{}  {}{}",
                self.request_head(start),
                self.outcome(end, 4, 6),
                self.dim(&start.svc),
                self.held(end),
            )),
            Ev::RequestEnd(end) => vec![format!(
                "{}{}{}",
                self.dim("└ "),
                self.outcome(end, 0, 0),
                self.held(end)
            )],
            Ev::CallStart(start) => one(format!(
                "{} {} {}",
                self.accent("CALL "),
                start.svc,
                self.dim(format!("{} {}", start.tag(), start.path).trim())
            )),
            Ev::CallEnd { end, .. } => {
                vec![format!(
                    "{tree}{}{}",
                    self.dim("└ "),
                    self.outcome(end, 0, 0)
                )]
            }

            Ev::Log(l) => one(self.log(l, rec.depth)),
            Ev::Output(o) => {
                let line = if o.stderr {
                    self.paint(&o.line, WARN)
                } else {
                    o.line.clone()
                };
                if rec.depth == 0 {
                    one(format!(
                        "{}{} {line}",
                        self.accent(&pad(&o.svc, 9)),
                        self.dim("│")
                    ))
                } else if o.svc != self.entry_svc {
                    // Some other service's, like a log line.
                    one(format!("{} {line}", self.dim(&o.svc)))
                } else {
                    one(line)
                }
            }

            Ev::StartupStart(start) => {
                let what = match start.kind {
                    UnitKind::Service => "",
                    UnitKind::Frontend => "frontend ",
                };
                let cause = match start.cause.as_str() {
                    "" => String::new(),
                    cause => self.dim(&format!("  {cause}")),
                };
                if rec.depth == 0 {
                    one(format!(
                        "{}{} {what}{}{cause}",
                        self.dim("┌ "),
                        self.accent("start"),
                        start.svc
                    ))
                } else {
                    one(format!(
                        "{} {what}{}{cause}",
                        self.paint("START", WARN),
                        start.svc
                    ))
                }
            }
            Ev::StartupEnd { svc, end } => {
                let name = if rec.depth == 0 { svc.as_str() } else { "" };
                vec![format!(
                    "{tree}{}{}",
                    self.dim("└ "),
                    self.startup_outcome(name, end)
                )]
            }
            Ev::Startup { start, end } => one(format!(
                "{}{}",
                self.paint(&pad("START", 7), WARN),
                self.startup_outcome(&start.svc, end)
            )),
            Ev::Start(s) => match s.state.as_str() {
                // The line worth printing is how it turned out.
                "starting" => Vec::new(),
                state => {
                    let outcome = match state {
                        "failed" => self.paint("failed", CRIT),
                        "stopped" => self.dim("stopped"),
                        _ => s.detail.clone(),
                    };
                    one(format!(
                        "{} {} {}  {outcome}  {}",
                        self.paint("START", WARN),
                        self.dim(s.label()),
                        s.name,
                        self.dim(&human_ms(s.dur_ms)),
                    ))
                }
            },
            Ev::Wait(w) => match w.state.as_str() {
                "starting" => Vec::new(),
                state => {
                    let outcome = match state {
                        "failed" => self.paint("failed", CRIT),
                        "stopped" => self.dim(&format!("stopped after {}", human_ms(w.dur_ms))),
                        _ => self.dim(&human_ms(w.dur_ms)),
                    };
                    one(format!(
                        "{} {} {}  {outcome}",
                        self.paint("WAIT ", WARN),
                        self.dim(&format!("for {}", w.noun())),
                        w.name,
                    ))
                }
            },

            Ev::ReloadStart { paths } => {
                let changed = match paths.as_slice() {
                    [] => "files changed".to_string(),
                    [one] => format!("{one} changed"),
                    [first, rest @ ..] => format!("{first} and {} more changed", rest.len()),
                };
                one(format!(
                    "{}{}  {}",
                    self.dim("┌ "),
                    self.accent("reload"),
                    self.dim(&changed)
                ))
            }
            Ev::ReloadEnd {
                affected,
                frontends,
                total,
                errors,
                frontends_changed,
            } => {
                let outcome = match (*errors, affected.as_slice()) {
                    (0, []) if *frontends_changed => {
                        crate::record::frontends_added(self.following).to_string()
                    }
                    (0, []) => "no running services affected".to_string(),
                    // A change leaves the running services it affects on
                    // an older build. A run that follows changes has them
                    // rebuilt at once; one that does not, doesn't.
                    (0, names) => format!(
                        "{} {} · {}{}",
                        if self.following {
                            "restarting"
                        } else {
                            "stale:"
                        },
                        names.join(", "),
                        crate::record::stale_counts(names.len(), *frontends, *total),
                        if *frontends_changed {
                            " · frontends added or removed"
                        } else {
                            ""
                        }
                    ),
                    (1, _) => self.paint("1 error", CRIT),
                    (n, _) => self.paint(&format!("{n} errors"), CRIT),
                };
                vec![format!("{}{outcome}", self.dim("└ "))]
            }

            Ev::Diagnostic {
                level,
                summary,
                rendered,
                ..
            } => {
                // The rendering opens with the summary; print one or the other.
                if rendered.is_empty() {
                    one(format!("{} {summary}", self.level(*level)))
                } else {
                    rendered.lines().map(|l| format!("{tree}{l}")).collect()
                }
            }
            Ev::Problem {
                svc,
                resource,
                kind,
                summary,
                detail,
                previous_build,
                ..
            } => {
                let subject = match (svc.as_str(), resource.as_str()) {
                    ("", "") => String::new(),
                    ("", resource) => format!("{resource}: "),
                    (svc, _) => format!("{svc}: "),
                };
                let serving = match (kind, *previous_build) {
                    // What keeps serving is the values, not a build.
                    (ProblemKind::Config, true) => {
                        " — running services keep their last valid values"
                    }
                    (_, true) => " — previous build keeps serving",
                    (_, false) => "",
                };
                let mut lines = vec![format!(
                    "{tree}{} {subject}{summary}{serving}",
                    self.level(Level::Error)
                )];
                // There is no Errors view to open here, so the evidence goes
                // inline — unless it is the diagnostics just written.
                if !(*kind == ProblemKind::Parse && self.diagnosed) {
                    lines.extend(detail.lines().map(|l| format!("{tree}  {l}")));
                }
                lines
            }
            Ev::Policy {
                policies,
                blocking,
                findings,
            } => {
                if findings.is_empty() {
                    let all = match policies {
                        0 => "policies: no findings".to_string(),
                        1 => "policies: the one policy holds".to_string(),
                        n => format!("policies: all {n} hold"),
                    };
                    return one(self.paint(&all, GOOD));
                }
                let mut lines = one(self.paint(&policy_summary(findings.len(), *blocking), WARN));
                for f in findings {
                    if f.rendered.is_empty() {
                        let level = match f.blocking {
                            true => Level::Error,
                            false => Level::Warn,
                        };
                        let what = match f.policy.as_str() {
                            "" => f.message.clone(),
                            policy => format!("policy violation in `{policy}`: {}", f.message),
                        };
                        lines.push(format!("{tree}  {} {what}", self.level(level)));
                    } else {
                        lines.extend(f.rendered.lines().map(|l| format!("{tree}  {l}")));
                    }
                }
                lines
            }
            Ev::ProblemResolved { id } => {
                // `build/billing` → `billing: build problem resolved`.
                let what = match id.split_once('/') {
                    Some((kind, unit)) => format!("{unit}: {kind} problem resolved"),
                    None => format!("{id} problem resolved"),
                };
                one(self.paint(&what, GOOD))
            }

            Ev::Note { level, text } => {
                if *level < Level::Debug && !self.narration {
                    return Vec::new();
                }
                let text = match level {
                    Level::Warn => self.paint(text, WARN),
                    Level::Error => self.paint(text, CRIT),
                    _ => text.clone(),
                };
                one(format!("{} {text}", self.accent("▸")))
            }
            Ev::StillRunning { after_ms } => vec![format!(
                "{} {}{}",
                self.dim("┊"),
                self.paint(
                    &format!("still running after {}", human_ms(*after_ms)),
                    WARN
                ),
                self.dim(" — continuing with other output; the rest follows when it ends"),
            )],
        }
    }

    /// The method and path columns of a request line.
    fn request_head(&self, start: &ReqStart) -> String {
        let tag = pad(start.tag(), 7);
        let tag = match start.source {
            ReqSource::Http => tag,
            _ => self.paint(&tag, INFO),
        };
        format!("{tag}{} ", pad(&start.path, PATH_WIDTH))
    }

    /// A request line up to where its service goes, with the status and latency
    /// columns left blank: they aren't known yet.
    fn request_cols(&self, start: &ReqStart) -> String {
        format!("{}{}", self.request_head(start), " ".repeat(13))
    }

    /// A status and a latency, right-aligned to the given widths.
    fn outcome(&self, end: &ReqEnd, status_width: usize, latency_width: usize) -> String {
        let status = match end.status {
            0 => "---".to_string(),
            s => s.to_string(),
        };
        let color = match end.level() {
            Level::Error => CRIT,
            Level::Warn => WARN,
            _ => GOOD,
        };
        format!(
            "{} {:>latency_width$}",
            self.paint(&format!("{status:>status_width$}"), color),
            human_ms(end.dur_ms),
        )
    }

    fn held(&self, end: &ReqEnd) -> String {
        match end.held_ms {
            0 => String::new(),
            ms => self.paint(&format!("  held {}", human_ms(ms)), WARN),
        }
    }

    fn startup_outcome(&self, svc: &str, end: &StartupEnd) -> String {
        let name = if svc.is_empty() {
            String::new()
        } else {
            format!("{} ", pad(svc, 9))
        };
        if end.stopped {
            return format!(
                "{name}{}",
                self.dim(&format!("stopped after {}", human_ms(end.dur_ms)))
            );
        }
        if !end.ok {
            return format!(
                "{name}{}",
                self.paint(&format!("failed after {}", human_ms(end.dur_ms)), CRIT)
            );
        }
        let mut line = format!(
            "{name}{}",
            self.paint(&format!("ready {}", human_ms(end.dur_ms)), GOOD)
        );
        let mut facts = Vec::new();
        if let Some(build) = end.build_ms {
            facts.push(format!("build {}", human_ms(build)));
        }
        if let Some(port) = end.port {
            facts.push(format!(":{port}"));
        }
        if end.lines > 0 && !self.expand {
            facts.push(format!("⋯ {} startup lines", end.lines));
        }
        if !facts.is_empty() {
            line.push_str(&self.dim(&format!("  {}", facts.join(" · "))));
        }
        line
    }

    fn log(&self, l: &LogRec, depth: u32) -> String {
        let mut line = self.level(l.level);
        // Inside an entry the service goes without saying, unless the line is
        // some other service's.
        if depth == 0 || l.svc != self.entry_svc {
            line.push_str(&format!(" {}", self.dim(&l.svc)));
        }
        line.push_str(&format!(" {}", l.msg));
        if !l.fields.is_empty() {
            let fields: Vec<String> = l.fields.iter().map(|(k, v)| format!("{k}={v}")).collect();
            line.push_str(&self.dim(&format!("  {}", fields.join(" "))));
        }
        line
    }

    fn level(&self, level: Level) -> String {
        let color = match level {
            Level::Error => CRIT,
            Level::Warn => WARN,
            Level::Info => INFO,
            _ => DIM,
        };
        self.paint(&pad(level.label(), 5), color)
    }

    fn paint(&self, s: &str, color: &str) -> String {
        match self.style {
            Style::Ansi if !s.is_empty() => format!("\x1b[{color}m{s}\x1b[0m"),
            _ => s.to_string(),
        }
    }

    fn dim(&self, s: &str) -> String {
        self.paint(s, DIM)
    }

    fn accent(&self, s: &str) -> String {
        self.paint(s, ACCENT)
    }
}

// SGR parameters. The 16-color set, so the terminal's own theme decides the
// shades.
const DIM: &str = "2";
const ACCENT: &str = "35";
const GOOD: &str = "32";
const WARN: &str = "33";
const CRIT: &str = "31";
const INFO: &str = "36";

/// Pads `s` with spaces to at least `width` characters.
fn pad(s: &str, width: usize) -> String {
    format!("{s:<width$}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::*;
    use crate::{Correlator, Serializer};

    // 2026-09-30T12:04:31.000Z
    const T0: u64 = 1_790_769_871_000;

    /// Runs events through the whole pipeline — correlate, order, format — and
    /// returns the text, as `encore run --ui=plain` would print it.
    fn render(events: Vec<(u64, RunEvent)>) -> String {
        render_in(TimeFmt::utc(), events)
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
    fn policy_findings_are_written_out_and_their_clearing_said() {
        let text = render(vec![(0, policy_report(true)), (10, policy_report(false))]);
        assert!(text.contains("▲ policies: 1 finding, 1 blocking"), "{text}");
        assert!(
            text.contains(
                "error[ENC0061]: policy violation in `pci-writes`: reports writes PCI data"
            ),
            "{text}"
        );
        assert!(text.contains(" --> reports/api.ts:6:9"), "{text}");
        assert!(text.contains("policies: all 2 hold"), "{text}");
        // Nothing at all when they always held.
        assert_eq!(render(vec![(0, policy_report(false))]), "");
    }

    fn render_in(time: TimeFmt, events: Vec<(u64, RunEvent)>) -> String {
        let mut correlator = Correlator::new();
        let mut serializer = Serializer::new();
        let mut pretty = Pretty::new(time, Style::Plain);
        let mut out = Vec::new();
        for (offset, event) in events {
            let ts_ms = T0 + offset;
            for rec in correlator.push(&Stamped { ts_ms, event }) {
                serializer.push(rec);
            }
            for rec in serializer.drain(ts_ms) {
                out.extend(pretty.lines(&rec));
            }
        }
        // Let the last entry settle, as a timer would.
        for rec in serializer.drain(u64::MAX) {
            out.extend(pretty.lines(&rec));
        }
        for rec in serializer.finish() {
            out.extend(pretty.lines(&rec));
        }
        out.extend(pretty.finish());
        out.join("\n")
    }

    fn start(id: u64, method: &str, path: &str, svc: &str, span: &str, parent: &str) -> RunEvent {
        RunEvent::RequestStarted(RequestStart {
            id,
            source: ReqSource::Http,
            method: method.into(),
            path: path.into(),
            service: svc.into(),
            trace_id: format!("{span:0<16}"),
            span_id: span.into(),
            parent_span_id: parent.into(),
        })
    }

    fn end(id: u64, status: u32, duration_ms: u64) -> RunEvent {
        RunEvent::RequestEnded(RequestEnd {
            id,
            status,
            duration_ms,
            held_ms: 0,
            error: status >= 400,
        })
    }

    fn log(svc: &str, level: LogLevel, msg: &str, fields: &[(&str, &str)], span: &str) -> RunEvent {
        RunEvent::Log(LogLine {
            service: svc.into(),
            level,
            message: msg.into(),
            fields: fields
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            trace_id: String::new(),
            span_id: span.into(),
            logger: String::new(),
        })
    }

    #[test]
    fn concurrent_requests_print_as_whole_blocks_with_their_real_timestamps() {
        let text = render(vec![
            (0, start(1, "GET", "/users/me", "users", "11", "")),
            (12, end(1, 200, 12)),
            (204, start(2, "POST", "/orders", "orders", "4f2a91c0", "")),
            (
                206,
                log(
                    "orders",
                    LogLevel::Info,
                    "creating order",
                    &[("user", "55")],
                    "4f2a91c0",
                ),
            ),
            (
                210,
                start(3, "POST", "/charge", "billing", "b17e", "4f2a91c0"),
            ),
            // A second request arrives while the first is still running.
            (
                230,
                start(4, "GET", "/orders/1122", "orders", "9c01d2aa", ""),
            ),
            (234, end(4, 404, 4)),
            (
                281,
                log(
                    "billing",
                    LogLevel::Error,
                    "insufficient funds",
                    &[],
                    "b17e",
                ),
            ),
            (281, end(3, 402, 71)),
            (
                290,
                log("orders", LogLevel::Error, "charge failed", &[], "4f2a91c0"),
            ),
            (292, end(2, 500, 88)),
            (400, start(5, "GET", "/users/me", "users", "22", "")),
            (409, end(5, 200, 9)),
        ]);
        assert_eq!(
            text,
            "\
12:04:31.000 GET    /users/me               200   12ms  users

12:04:31.204 POST   /orders                             orders  trace 4f2a91c0
12:04:31.206 │ INFO  creating order  user=55
12:04:31.210 │ CALL  billing POST /charge
12:04:31.281 │ │ ERROR billing insufficient funds
12:04:31.281 │ └ 402 71ms
12:04:31.290 │ ERROR charge failed
12:04:31.292 └ 500 88ms

12:04:31.230 GET    /orders/1122            404    4ms  orders
12:04:31.400 GET    /users/me               200    9ms  users"
        );
    }

    #[test]
    fn a_raw_line_inside_an_entry_names_its_service_when_it_is_another() {
        let raw = |svc: &str, line: &str| {
            RunEvent::Output(OutputChunk {
                unit: svc.into(),
                line: line.into(),
                is_stderr: false,
                build: false,
                notice: false,
            })
        };
        let text = render(vec![
            (0, start(1, "GET", "/greetings", "typescript", "aa", "")),
            (2, raw("typescript", "fetching")),
            (5, start(2, "GET", "/python/", "python", "bb", "aa")),
            (8, raw("python", "GET / 200 OK")),
            (10, end(2, 200, 5)),
            (12, end(1, 200, 12)),
        ]);
        assert_eq!(
            text,
            "\
12:04:31.000 GET    /greetings                          typescript  trace aa000000
12:04:31.002 │ fetching
12:04:31.005 │ CALL  python GET /python/
12:04:31.008 │ │ python GET / 200 OK
12:04:31.010 │ └ 200 5ms
12:04:31.012 └ 200 12ms"
        );
    }

    #[test]
    fn dated_lines_lead_with_rfc3339() {
        let text = render_in(
            TimeFmt::utc().dated(),
            vec![
                (0, start(1, "GET", "/a", "users", "11", "")),
                (5, end(1, 200, 5)),
                (210_000, start(2, "GET", "/b", "users", "22", "")),
                (210_005, end(2, 200, 5)),
            ],
        );
        let lines: Vec<&str> = text.lines().collect();
        assert!(
            lines[0].starts_with("2026-09-30T12:04:31.000+00:00 GET    /a"),
            "{text}"
        );
        // The quiet stretch's rule lines up with the stamps.
        assert!(
            lines[1].starts_with(&format!("{} 3m 30s", "─".repeat(29))),
            "{text}"
        );
    }

    #[test]
    fn a_long_quiet_stretch_is_pointed_out() {
        let text = render(vec![
            (0, start(1, "GET", "/a", "users", "11", "")),
            (5, end(1, 200, 5)),
            (210_000, start(2, "GET", "/b", "users", "22", "")),
            (210_005, end(2, 200, 5)),
        ]);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        assert!(lines[1].contains(" 3m 30s quiet "), "{}", lines[1]);
    }

    #[test]
    fn a_startup_is_one_line_unless_something_in_it_is_worth_reading() {
        let state = |name: &str, state| {
            RunEvent::ServiceState(ServiceState {
                port: Some(4101),
                ..ServiceState::new(name, UnitKind::Service, state)
            })
        };
        let out = |unit: &str, line: &str| {
            RunEvent::Output(OutputChunk {
                unit: unit.into(),
                line: line.into(),
                is_stderr: false,
                build: false,
                notice: false,
            })
        };
        let text = render(vec![
            (0, state("users", UnitState::Starting)),
            (100, out("users", "listening")),
            (900, state("users", UnitState::Active)),
            (1000, state("orders", UnitState::Building)),
            (2200, state("orders", UnitState::Starting)),
            (
                2300,
                log("orders", LogLevel::Warn, "JWT_SECRET not set", &[], ""),
            ),
            (2400, state("orders", UnitState::Active)),
        ]);
        assert_eq!(
            text,
            "\
12:04:31.000 START  users     ready 900ms  :4101 · ⋯ 1 startup lines

12:04:32.000 ┌ start orders
12:04:33.300 │ WARN  JWT_SECRET not set
12:04:33.400 └ orders    ready 1.40s  build 1.20s · :4101"
        );
    }

    #[test]
    fn a_database_start_is_its_own_line_and_the_request_says_it_waited() {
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
        let text = render(vec![
            (0, start(1, "POST", "/orders", "orders", "11", "")),
            (10, db(UnitState::Starting, "")),
            (200, db(UnitState::Active, "created")),
            (250, end(1, 200, 250)),
        ]);
        assert_eq!(
            text,
            "\
12:04:31.000 POST   /orders                             orders  trace 11000000
12:04:31.200 │ WAIT  for postgres database orders  190ms
12:04:31.250 └ 200 250ms

12:04:31.200 START postgres db orders  created  190ms"
        );
    }

    #[test]
    fn a_database_taken_out_of_the_app_as_it_starts_says_it_stopped() {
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
        let text = render(vec![
            (0, start(1, "POST", "/orders", "orders", "11", "")),
            (10, db(UnitState::Starting, false)),
            (200, db(UnitState::Inactive, true)),
            (250, end(1, 503, 250)),
        ]);
        assert!(
            text.contains("WAIT  for postgres database orders  stopped after 190ms"),
            "{text}"
        );
        assert!(
            text.contains("START postgres db orders  stopped  190ms"),
            "{text}"
        );
    }

    #[test]
    fn a_clean_reload_says_what_restarts_or_what_it_left_stale() {
        let reloaded = |watch: bool| {
            render(vec![
                (
                    0,
                    RunEvent::Started(RunInfo {
                        app: "shop".into(),
                        namespace: "default".into(),
                        watch,
                        ..Default::default()
                    }),
                ),
                (
                    10,
                    RunEvent::Reload(Reload {
                        id: 1,
                        phase: ReloadPhase::Started {
                            paths: vec!["orders/api.go".into()],
                        },
                    }),
                ),
                (
                    27,
                    RunEvent::Reload(Reload {
                        id: 1,
                        phase: ReloadPhase::Ended {
                            affected: vec!["orders".into()],
                            frontends: 0,
                            total: 4,
                            errors: 0,
                            frontends_changed: false,
                        },
                    }),
                ),
            ])
        };
        // A run that follows changes has what a change affects rebuilt as the
        // change is made…
        let following = reloaded(true);
        assert!(
            following.ends_with("└ restarting orders · 1 of 4 services"),
            "{following}"
        );
        // …and one that does not leaves it on the build it has.
        let not_following = reloaded(false);
        assert!(
            not_following.ends_with("└ stale: orders · 1 of 4 services"),
            "{not_following}"
        );
    }

    /// A run's start left out by a filter still says whether the run follows
    /// changes, which says what a reload came to.
    #[test]
    fn a_skipped_run_start_still_says_whether_the_run_follows_changes() {
        let mut correlator = Correlator::new();
        let mut pretty = Pretty::new(TimeFmt::utc(), Style::Plain);
        let mut push = |offset: u64, event: RunEvent| {
            correlator.push(&Stamped {
                ts_ms: T0 + offset,
                event,
            })
        };
        let started = push(
            0,
            RunEvent::Started(RunInfo {
                app: "shop".into(),
                namespace: "default".into(),
                watch: false,
                ..Default::default()
            }),
        );
        let mut reload = push(
            10,
            RunEvent::Reload(Reload {
                id: 1,
                phase: ReloadPhase::Started {
                    paths: vec!["admin/encore.frontend.json".into()],
                },
            }),
        );
        reload.extend(push(
            27,
            RunEvent::Reload(Reload {
                id: 1,
                phase: ReloadPhase::Ended {
                    affected: vec![],
                    frontends: 0,
                    total: 4,
                    errors: 0,
                    frontends_changed: true,
                },
            }),
        ));
        for rec in &started {
            pretty.skip(rec);
        }
        let text: Vec<String> = reload.iter().flat_map(|rec| pretty.lines(rec)).collect();
        assert!(
            text.join("\n")
                .ends_with("└ frontends added or removed: applied on the next rebuild"),
            "{text:?}"
        );
    }

    #[test]
    fn a_reload_that_left_nothing_stale_is_not_written() {
        let reload = |ts, phase| (ts, RunEvent::Reload(Reload { id: 1, phase }));
        let started = |ts| {
            reload(
                ts,
                ReloadPhase::Started {
                    paths: vec!["README.md".into()],
                },
            )
        };
        let ended = |ts| {
            reload(
                ts,
                ReloadPhase::Ended {
                    affected: vec![],
                    frontends: 0,
                    total: 4,
                    errors: 0,
                    frontends_changed: false,
                },
            )
        };
        assert_eq!(render(vec![started(0), ended(17)]), "");
        // Unless something under it is worth reading.
        let warned = render(vec![
            started(0),
            (
                10,
                RunEvent::Diagnostic(Diagnostic {
                    severity: Severity::Warning,
                    summary: "warning: unused".into(),
                    rendered: "warning: unused".into(),
                    fatal: false,
                }),
            ),
            ended(17),
        ]);
        assert!(warned.contains("┌ reload  README.md changed"), "{warned}");
        assert!(warned.contains("warning: unused"), "{warned}");
        assert!(
            warned.ends_with("└ no running services affected"),
            "{warned}"
        );
        // And one whose end never came is written as it began.
        let cut_off = render(vec![started(0)]);
        assert!(cut_off.contains("┌ reload  README.md changed"), "{cut_off}");
    }

    #[test]
    fn a_failed_reload_prints_its_diagnostic_inline() {
        let text = render(vec![
            (
                0,
                RunEvent::Reload(Reload {
                    id: 1,
                    phase: ReloadPhase::Started {
                        paths: vec!["email/subscriptions.py".into()],
                    },
                }),
            ),
            (
                26,
                RunEvent::Diagnostic(Diagnostic {
                    severity: Severity::Error,
                    summary: "error[ENC0204]: unknown topic".into(),
                    rendered: "error[ENC0204]: unknown topic\n  ┌─ email/subscriptions.py:12:30"
                        .into(),
                    fatal: false,
                }),
            ),
            (
                27,
                RunEvent::Reload(Reload {
                    id: 1,
                    phase: ReloadPhase::Ended {
                        affected: vec![],
                        frontends: 0,
                        total: 4,
                        errors: 1,
                        frontends_changed: false,
                    },
                }),
            ),
        ]);
        assert_eq!(
            text,
            "\
12:04:31.000 ┌ reload  email/subscriptions.py changed
12:04:31.026 │ error[ENC0204]: unknown topic
             │   ┌─ email/subscriptions.py:12:30
12:04:31.027 └ 1 error"
        );
    }

    #[test]
    fn a_parse_problem_does_not_repeat_the_diagnostics_before_it() {
        let rendered =
            "error[ENC0005]: bucket \"avatars\" is already defined\n  ╭▸ users/api.ts:3:29";
        let problem = || {
            RunEvent::Problem(Problem {
                id: "parse".into(),
                kind: ProblemKind::Parse,
                summary: "1 error".into(),
                detail: rendered.into(),
                unit: String::new(),
                unit_kind: UnitKind::Service,
                resource: String::new(),
                command: String::new(),
                exit_code: None,
                attempts: 1,
                previous_build: false,
            })
        };
        let text = render(vec![
            (
                0,
                RunEvent::Diagnostic(Diagnostic {
                    severity: Severity::Error,
                    summary: "error[ENC0005]: bucket \"avatars\" is already defined".into(),
                    rendered: rendered.into(),
                    fatal: true,
                }),
            ),
            (1, problem()),
        ]);
        assert_eq!(text.matches("already defined").count(), 1, "{text}");
        assert!(text.ends_with("ERROR 1 error"), "{text}");

        // Without them, as told to a client that attached later, it brings
        // them along.
        let text = render(vec![(0, problem())]);
        assert!(text.contains("already defined"), "{text}");
    }

    /// The databases it reaches on a server of their own, as Encore v1 listed
    /// them, without their passwords, and the topics on an NSQ of their own.
    #[test]
    fn a_run_says_which_databases_and_topics_it_reaches_elsewhere() {
        let text = render(vec![(
            0,
            RunEvent::Started(RunInfo {
                app: "myapp".into(),
                namespace: "default".into(),
                external_databases: vec![ExternalDatabase {
                    name: "users".into(),
                    server: "postgres://app@db.example.com:5432/users_prod".into(),
                    by: "[resources.postgres] in the app's settings".into(),
                }],
                external_topics: vec![ExternalTopic {
                    name: "orders".into(),
                    broker: "nsq://localhost:4150?topic=orders_v2".into(),
                    by: "[resources.pubsub]".into(),
                }],
                ..RunInfo::default()
            }),
        )]);
        assert_eq!(
            text,
            "\
12:04:31.000 encore run myapp · namespace default
12:04:31.000 database users: postgres://app@db.example.com:5432/users_prod \
(by [resources.postgres] in the app's settings)
12:04:31.000 topic orders: nsq://localhost:4150?topic=orders_v2 (by [resources.pubsub])"
        );
    }

    /// Off a terminal nothing draws the summary, so the run says where its
    /// dev dashboard is in a line of its own.
    #[test]
    fn a_run_says_where_its_dashboard_is() {
        let text = render(vec![(
            0,
            RunEvent::Started(RunInfo {
                app: "myapp".into(),
                namespace: "default".into(),
                watch: false,
                dashboard_url: "http://127.0.0.1:9400/myapp".into(),
                ..RunInfo::default()
            }),
        )]);
        assert_eq!(
            text,
            "\
12:04:31.000 encore run myapp · namespace default
12:04:31.000 dev dashboard: http://127.0.0.1:9400/myapp"
        );
    }

    #[test]
    fn the_heading_escapes_controls_in_the_app_name() {
        let text = render(vec![(
            0,
            RunEvent::Started(RunInfo {
                app: "café\x1b[2J\r\n".into(),
                namespace: "default".into(),
                ..RunInfo::default()
            }),
        )]);
        assert_eq!(
            text,
            r"12:04:31.000 encore run café\u{1b}[2J\r\n · namespace default"
        );
    }

    #[test]
    fn routine_narration_is_left_out_and_warnings_are_not() {
        let note = |line: &str, is_stderr| {
            RunEvent::Output(OutputChunk {
                unit: String::new(),
                line: line.into(),
                is_stderr,
                build: false,
                notice: false,
            })
        };
        let text = render(vec![
            (
                0,
                RunEvent::Started(RunInfo {
                    app: "myapp".into(),
                    namespace: "default".into(),
                    watch: true,
                    ..RunInfo::default()
                }),
            ),
            (1, note("proxy listening on 127.0.0.1:4100", false)),
            (2, note("warning: secret StripeKey is not set", true)),
        ]);
        assert_eq!(
            text,
            "\
12:04:31.000 encore run myapp · namespace default · watching for changes
12:04:31.002 ▸ warning: secret StripeKey is not set"
        );
    }

    #[test]
    fn color_is_opt_in() {
        let mut pretty = Pretty::new(TimeFmt::utc(), Style::Ansi);
        let rec = Record {
            ts: T0,
            entry: "run".into(),
            depth: 0,
            continued: false,
            parent: String::new(),
            ev: Ev::RunExit { code: 0 },
        };
        assert_eq!(pretty.lines(&rec), ["\x1b[2m12:04:31.000\x1b[0m stopped"]);
    }
}
