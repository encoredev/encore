//! The plain renderings of a run: NDJSON and text, live or read back.
//!
//! Both are the same pipeline ([`encore_run_model`]): events are attributed to
//! entries, the records are put in an order where entries don't interleave,
//! and what comes out is written as NDJSON or formatted as text. `encore run
//! --json` prints the NDJSON; `encore run` off a terminal (and `--ui=plain`)
//! prints the text. `encore logs` puts a run that is over through the same
//! pipeline: the daemon keeps every run's events in the app's telemetry store,
//! whichever UI was attached, and hands them back to be rendered here.

use std::collections::HashSet;
use std::io::Write;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use encore_run_model::{Correlator, Level, Pretty, Record, Serializer, Stamped, Style, TimeFmt};

/// How often a renderer should be ticked while nothing arrives: part of what
/// the ordering decides depends only on time passing.
pub const TICK: Duration = Duration::from_millis(100);

/// The current time, in milliseconds since the Unix epoch.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

/// Turns a run's events into ordered records. The shared front half of every
/// plain rendering.
#[derive(Default)]
struct Ordered {
    correlator: Correlator,
    serializer: Serializer,
}

impl Ordered {
    fn push(&mut self, event: &Stamped, now: u64) -> Vec<Record> {
        self.push_in(event, "", now)
    }

    /// [`push`](Self::push), the event's records put in `entry` unless it is
    /// empty.
    fn push_in(&mut self, event: &Stamped, entry: &str, now: u64) -> Vec<Record> {
        for mut record in self.correlator.push(event) {
            if !entry.is_empty() && record.entry != entry {
                entry.clone_into(&mut record.entry);
                // Inside the entry, a level down from where it was, unless it
                // is the request that opens or closes it.
                use encore_run_model::Ev;
                let request = matches!(
                    record.ev,
                    Ev::RequestStart(_) | Ev::RequestEnd(_) | Ev::Request { .. }
                );
                if !(request && record.depth == 0) {
                    if record.depth == 0 {
                        record.parent.clear();
                    }
                    record.depth += 1;
                }
            }
            self.serializer.push(record);
        }
        self.serializer.drain(now)
    }

    fn tick(&mut self, now: u64) -> Vec<Record> {
        self.serializer.drain(now)
    }

    fn finish(&mut self) -> Vec<Record> {
        self.serializer.finish()
    }
}

/// How a run is printed when it isn't drawn.
pub enum Format {
    /// One JSON record per line.
    Json,
    /// Text for people.
    Pretty(Box<Pretty>),
}

impl Format {
    /// Text in local time, colored if asked.
    pub fn pretty(color: bool) -> Self {
        Self::pretty_in(TimeFmt::local(), color)
    }

    /// Text with times as `time` spells them, colored if asked.
    pub fn pretty_in(time: TimeFmt, color: bool) -> Self {
        let style = if color { Style::Ansi } else { Style::Plain };
        Format::Pretty(Box::new(Pretty::new(time, style)))
    }

    fn lines(&mut self, record: &Record) -> Vec<String> {
        match self {
            Format::Json => vec![record.to_json()],
            Format::Pretty(pretty) => pretty.lines(record),
        }
    }

    /// The lines of whatever is still held, for when no more records come.
    fn finish(&mut self) -> Vec<String> {
        match self {
            Format::Json => Vec::new(),
            Format::Pretty(pretty) => pretty.finish(),
        }
    }
}

/// Renders a run's events as lines of text or NDJSON, as they become ready.
pub struct Renderer {
    ordered: Ordered,
    format: Format,
}

impl Renderer {
    pub fn new(format: Format) -> Self {
        Self {
            ordered: Ordered::default(),
            format,
        }
    }

    /// Takes an event, returning the lines that are now ready to print.
    pub fn push(&mut self, event: &Stamped) -> Vec<String> {
        let records = self.ordered.push(event, now_ms());
        self.format(records)
    }

    /// Returns the lines that time alone has made ready. Call it every [`TICK`].
    pub fn tick(&mut self) -> Vec<String> {
        let records = self.ordered.tick(now_ms());
        self.format(records)
    }

    /// Returns everything still held, for when the run has ended.
    pub fn finish(&mut self) -> Vec<String> {
        let records = self.ordered.finish();
        let mut lines = self.format(records);
        lines.extend(self.format.finish());
        lines
    }

    fn format(&mut self, records: Vec<Record>) -> Vec<String> {
        records.iter().flat_map(|r| self.format.lines(r)).collect()
    }
}

/// What `encore logs` was asked to show.
#[derive(Debug, Default)]
pub struct Query {
    /// Only this entry: its id (`req/4f2a91c0`), or the start of it or of its
    /// trace id.
    pub entry: Option<String>,
    /// Only entries in which something failed.
    pub errors: bool,
    /// Only entries that involve this service.
    pub service: Option<String>,
    /// Only entries in which this text appears, whatever the case: in a line,
    /// a path, a message.
    pub text: Option<String>,
    /// Only entries that began within this long of now.
    pub since: Option<Duration>,
    /// Which session: 0 is the latest, 1 the one before it. The daemon picks
    /// the session's events out of the store; the rest of the query is
    /// applied here.
    pub session: usize,
    /// Print the NDJSON itself rather than formatting it.
    pub json: bool,
    /// Lead each formatted line with its time in RFC 3339, date and offset
    /// included.
    pub dated: bool,
    /// Include what is folded away by default: routine startup output and the
    /// session's own narration.
    pub all: bool,
    /// Omit non-error logs from the Encore runtime scope.
    pub hide_internal: bool,
}

impl Query {
    fn filters(&self) -> bool {
        self.entry.is_some()
            || self.errors
            || self.service.is_some()
            || self.text.is_some()
            || self.since.is_some()
    }

    /// Whether `record` is a reason to show its entry.
    fn matches(&self, record: &Record, cutoff: Option<u64>) -> bool {
        if let Some(wanted) = &self.entry {
            let by_trace = match &record.ev {
                encore_run_model::Ev::RequestStart(start)
                | encore_run_model::Ev::Request { start, .. } => start.trace.starts_with(wanted),
                _ => false,
            };
            if !record.entry.starts_with(wanted.as_str()) && !by_trace {
                return false;
            }
        }
        if self.errors && record.level() < Level::Error {
            return false;
        }
        if let Some(service) = &self.service
            && record.service() != Some(service.as_str())
        {
            return false;
        }
        if let Some(text) = &self.text {
            // Searched as it is written out, so that whatever of a record can
            // be read can be found.
            if !record
                .to_json()
                .to_lowercase()
                .contains(&text.to_lowercase())
            {
                return false;
            }
        }
        if let Some(cutoff) = cutoff {
            // An entry is as old as its first record; later ones don't make it
            // recent.
            if !(record.opens_entry() || record.closes_entry()) && record.depth > 0 {
                return false;
            }
            if record.ts < cutoff {
                return false;
            }
        }
        true
    }
}

/// Runs `encore logs`: prints a run that is over, whole or filtered to the
/// entries that match. `events` are the run's events in the order they
/// happened, as the daemon stored them.
pub fn print(
    events: &[Stamped],
    query: &Query,
    out: &mut impl Write,
    color: bool,
) -> anyhow::Result<()> {
    let records = records(events.iter().filter(|event| {
        !query.hide_internal
            || !matches!(&event.event, encore_run_model::event::RunEvent::Log(log)
                if log.logger == encore_telemetry::scope::RUNTIME && log.level < Level::Error)
    }));

    // Filters pick entries, not lines: an entry that matches is shown whole.
    let cutoff = query
        .since
        .map(|since| now_ms().saturating_sub(since.as_millis() as u64));
    let wanted: Option<HashSet<&str>> = query.filters().then(|| {
        records
            .iter()
            .filter(|r| query.matches(r, cutoff))
            .map(|r| r.entry.as_str())
            .collect()
    });

    let mut format = if query.json {
        Format::Json
    } else {
        let time = match query.dated {
            true => TimeFmt::local().dated(),
            false => TimeFmt::local(),
        };
        let mut format = Format::pretty_in(time, color);
        if let Format::Pretty(pretty) = &mut format {
            pretty.expand = query.all;
            pretty.narration = query.all;
        }
        format
    };
    for record in &records {
        if wanted
            .as_ref()
            .is_some_and(|w| !w.contains(record.entry.as_str()))
        {
            // Left out, but what it says about the run still counts.
            if let Format::Pretty(pretty) = &mut format {
                pretty.skip(record);
            }
            continue;
        }
        for line in format.lines(record) {
            writeln!(out, "{line}")?;
        }
    }
    for line in format.finish() {
        writeln!(out, "{line}")?;
    }
    Ok(())
}

/// A run's events, in the order they happened, as the records `encore logs
/// --json` prints.
fn records<'a>(events: impl IntoIterator<Item = &'a Stamped>) -> Vec<Record> {
    // Replayed against the clock of the run rather than today's: part of what
    // the ordering decides depends on how long an entry had been going.
    let mut ordered = Ordered::default();
    let mut records = Vec::new();
    for event in events {
        records.extend(ordered.push(event, event.ts_ms));
    }
    records.extend(ordered.finish());
    records
}

/// [`records`], each event's in the entry paired with it unless that is
/// empty: the entry the store attributed it to, having seen the events a
/// filtered read leaves out.
pub fn records_in<'a>(events: impl IntoIterator<Item = (&'a Stamped, &'a str)>) -> Vec<Record> {
    let mut ordered = Ordered::default();
    let mut records = Vec::new();
    for (event, entry) in events {
        records.extend(ordered.push_in(event, entry, event.ts_ms));
    }
    records.extend(ordered.finish());
    records
}

/// Whether `record` is what `encore logs` leaves out unless asked for all:
/// routine startup output, and the run's routine narration.
pub fn routine(record: &Record) -> bool {
    record.folded()
        || matches!(&record.ev, encore_run_model::Ev::Note { level, .. } if *level < Level::Debug)
}

/// Parses a duration the way people write one on a command line: `30s`, `5m`,
/// `2h`, `1d`.
pub fn parse_since(s: &str) -> Result<Duration, String> {
    let s = s.trim();
    let split = s
        .find(|c: char| !c.is_ascii_digit())
        .ok_or_else(|| format!("invalid duration {s:?}: missing unit (use s, m, h, or d)"))?;
    let (digits, unit) = s.split_at(split);
    let n: u64 = digits
        .parse()
        .map_err(|_| format!("invalid duration {s:?}: must start with a number"))?;
    let secs = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86_400,
        other => {
            return Err(format!(
                "unknown duration unit {other:?}: use s, m, h, or d"
            ));
        }
    };
    Ok(Duration::from_secs(n * secs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use encore_run_model::event::*;

    fn at(ts_ms: u64, event: RunEvent) -> Stamped {
        Stamped { ts_ms, event }
    }

    fn start(id: u64, path: &str, service: &str) -> RunEvent {
        RunEvent::RequestStarted(RequestStart {
            id,
            source: ReqSource::Http,
            method: "GET".into(),
            path: path.into(),
            service: service.into(),
            trace_id: format!("{id:08x}{:024x}", 0),
            span_id: format!("{id:016x}"),
            parent_span_id: String::new(),
        })
    }

    fn end(id: u64, status: u32) -> RunEvent {
        RunEvent::RequestEnded(RequestEnd {
            id,
            status,
            duration_ms: 5,
            held_ms: 0,
            error: status >= 400,
        })
    }

    fn log(service: &str, msg: &str, span: u64) -> RunEvent {
        RunEvent::Log(LogLine {
            service: service.into(),
            level: LogLevel::Info,
            message: msg.into(),
            fields: vec![],
            trace_id: String::new(),
            span_id: format!("{span:016x}"),
            logger: String::new(),
        })
    }

    /// A run with two requests: one fine, one failed with a log line.
    fn logged_run() -> Vec<Stamped> {
        let now = now_ms();
        [
            (0, start(1, "/users/me", "users")),
            (5, end(1, 200)),
            (10, start(2, "/orders", "orders")),
            (12, log("orders", "charge failed", 2)),
            (15, end(2, 500)),
        ]
        .into_iter()
        .map(|(offset, event)| at(now + offset, event))
        .collect()
    }

    fn printed(events: &[Stamped], query: &Query) -> String {
        let mut out = Vec::new();
        print(events, query, &mut out, false).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn a_hidden_runtime_log_does_not_expand_a_request() {
        let run = vec![at(0, start(1, "/orders", "orders")), at(2, end(1, 200))];
        let mut with_log = run.clone();
        let RunEvent::Log(mut line) = log("orders", "runtime diagnostic", 1) else {
            unreachable!()
        };
        line.logger = "encore.runtime".into();
        with_log.insert(1, at(1, RunEvent::Log(line)));
        let query = Query {
            json: true,
            hide_internal: true,
            ..Default::default()
        };
        assert_eq!(printed(&with_log, &query), printed(&run, &query));
    }

    #[test]
    fn local_output_hides_only_runtime_logs_unless_requested() {
        let mut run = logged_run();
        for (logger, message, level) in [
            ("encore.runtime", "runtime diagnostic", Level::Warn),
            ("encore.runtime", "runtime error", Level::Error),
            ("encore.sdk", "SDK diagnostic", Level::Info),
            ("app", "application diagnostic", Level::Info),
        ] {
            let RunEvent::Log(mut line) = log("orders", message, 2) else {
                unreachable!()
            };
            line.logger = logger.into();
            line.level = level;
            run.push(at(run.last().unwrap().ts_ms + 1, RunEvent::Log(line)));
        }
        for json in [false, true] {
            let mut query = Query {
                json,
                hide_internal: true,
                ..Default::default()
            };
            let output = printed(&run, &query);
            assert!(!output.contains("runtime diagnostic"), "{output}");
            for message in [
                "runtime error",
                "SDK diagnostic",
                "application diagnostic",
                "charge failed",
            ] {
                assert!(output.contains(message), "{output}");
            }
            query.hide_internal = false;
            assert!(printed(&run, &query).contains("runtime diagnostic"));
        }
    }

    #[test]
    fn a_dated_run_leads_each_line_with_rfc3339() {
        let run = logged_run();
        let text = printed(
            &run,
            &Query {
                dated: true,
                ..Default::default()
            },
        );
        let first = text.lines().next().unwrap();
        let stamp = encore_run_model::to_rfc3339(run[0].ts_ms);
        assert!(first.starts_with(&format!("{stamp} ")), "{text}");
    }

    #[test]
    fn a_stored_run_reads_back_as_ndjson() {
        let run = logged_run();
        let json = printed(
            &run,
            &Query {
                json: true,
                ..Default::default()
            },
        );
        let records: Vec<Record> = json
            .lines()
            .map(|l| Record::from_json(l).unwrap())
            .collect();
        let entries: Vec<&str> = records.iter().map(|r| r.entry.as_str()).collect();
        // The first request finished before anything else: one line. The second
        // has a line inside it: a block.
        assert_eq!(
            entries,
            [
                "req/00000001",
                "req/00000002",
                "req/00000002",
                "req/00000002"
            ]
        );
    }

    #[test]
    fn filters_pick_whole_entries() {
        let run = logged_run();
        let query = |q: Query| printed(&run, &q);

        let failed = query(Query {
            errors: true,
            ..Default::default()
        });
        assert!(failed.contains("/orders"), "{failed}");
        // The failed request comes with what happened inside it…
        assert!(failed.contains("charge failed"), "{failed}");
        // …and without the request that was fine.
        assert!(!failed.contains("/users/me"), "{failed}");

        let users = query(Query {
            service: Some("users".into()),
            ..Default::default()
        });
        assert!(
            users.contains("/users/me") && !users.contains("/orders"),
            "{users}"
        );

        let by_entry = query(Query {
            entry: Some("req/00000002".into()),
            ..Default::default()
        });
        assert_eq!(by_entry, failed);
        // An entry is also known by its trace id.
        let by_trace = query(Query {
            entry: Some("000000020000".into()),
            ..Default::default()
        });
        assert_eq!(by_trace, failed);

        let by_text = query(Query {
            text: Some("CHARGE FAILED".into()),
            ..Default::default()
        });
        assert_eq!(by_text, failed);

        let recent = query(Query {
            since: Some(Duration::from_secs(60)),
            ..Default::default()
        });
        assert!(
            recent.contains("/users/me") && recent.contains("/orders"),
            "{recent}"
        );
    }

    #[test]
    fn a_plain_run_prints_entries_whole_and_in_order() {
        let mut renderer = Renderer::new(Format::Pretty(Box::new(Pretty::new(
            TimeFmt::utc(),
            Style::Plain,
        ))));
        let now = now_ms();
        let mut lines = Vec::new();
        for (offset, event) in [
            (0, start(1, "/slow", "orders")),
            (1, start(2, "/fast", "users")),
            (2, end(2, 200)),
            (3, log("orders", "working", 1)),
            (4, end(1, 200)),
        ] {
            lines.extend(renderer.push(&at(now + offset, event)));
        }
        lines.extend(renderer.finish());
        let text = lines.join("\n");
        // `/slow` began first, so it is printed first and whole, though `/fast`
        // finished before it.
        let slow = text.find("/slow").unwrap();
        let working = text.find("working").unwrap();
        let fast = text.find("/fast").unwrap();
        assert!(slow < working && working < fast, "{text}");
    }

    #[test]
    fn durations_are_written_the_way_people_write_them() {
        assert_eq!(parse_since("30s"), Ok(Duration::from_secs(30)));
        assert_eq!(parse_since("5m"), Ok(Duration::from_secs(300)));
        assert_eq!(parse_since("2h"), Ok(Duration::from_secs(7200)));
        assert_eq!(parse_since("1d"), Ok(Duration::from_secs(86_400)));
        assert!(parse_since("5").is_err());
        assert!(parse_since("m").is_err());
        assert!(parse_since("5 weeks").is_err());
    }

    /// `entry depth ev` for each record.
    fn shape(records: &[Record]) -> Vec<String> {
        records
            .iter()
            .map(|r| {
                let json = serde_json::to_value(r).unwrap();
                format!("{} {} {}", r.entry, r.depth, json["ev"].as_str().unwrap())
            })
            .collect()
    }

    #[test]
    fn a_start_held_for_a_request_left_out_stays_inside_the_request() {
        let mut starting = ServiceState::new("billing", UnitKind::Service, UnitState::Starting);
        starting.cause = Some(Cause {
            request_id: Some(1),
            text: String::new(),
        });
        let now = now_ms();
        let run: Vec<Stamped> = [
            start(1, "/charge", "billing"),
            RunEvent::ServiceState(starting),
            log("billing", "booting", 0),
            RunEvent::ServiceState(ServiceState::new(
                "billing",
                UnitKind::Service,
                UnitState::Active,
            )),
            end(1, 200),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, event)| at(now + i as u64, event))
        .collect();
        // Each event in the entry the whole run puts it in, as the store
        // attributes it.
        let mut correlator = Correlator::default();
        let entries: Vec<String> = run
            .iter()
            .map(|event| correlator.push(event).remove(0).entry)
            .collect();
        let whole = shape(&records(&run));
        // Read without the request's start and end.
        let filtered = records_in(
            run[1..4]
                .iter()
                .zip(entries[1..4].iter().map(String::as_str)),
        );
        assert_eq!(shape(&filtered), whole[1..4]);
    }
}
