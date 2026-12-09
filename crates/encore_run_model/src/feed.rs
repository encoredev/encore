//! The feed: records folded into entries that can be redrawn in place.
//!
//! Where the [`Serializer`](crate::Serializer) delays records until they can be
//! written in order, a screen doesn't have to: it can go back and change what
//! it already drew. So the [`Feed`] keeps entries in the order they began and
//! updates each as its records arrive — a request row gains its status, a call
//! its result, a startup its duration.

use std::collections::{HashMap, VecDeque};

use crate::record::{Ev, Level, Record, ReqEnd, ReqStart, StartRec, StartupEnd, StartupStart};

/// How many entries the feed keeps: the run's scrollback.
const MAX_ENTRIES: usize = 2000;

/// One line inside an entry. Things that start and later end — a call, a
/// nested startup, a wait for a database — are one row that is completed in
/// place.
#[derive(Clone, Debug)]
pub struct Row {
    pub rec: Record,
    /// The record that completed this row, once it has arrived.
    pub end: Option<Record>,
}

impl Row {
    /// The level this row reads at.
    pub fn level(&self) -> Level {
        let end = self.end.as_ref().map_or(Level::Trace, Record::level);
        self.rec.level().max(end)
    }

    /// How deep the row sits in its entry.
    pub fn depth(&self) -> u32 {
        self.rec.depth
    }
}

/// A request and what it caused, a startup, a reload — or, when `head` is
/// `None`, a stretch of loose lines.
#[derive(Clone, Debug)]
pub struct Entry {
    pub id: String,
    /// The record that opened the entry.
    pub head: Option<Record>,
    /// The record that closed it, once it has.
    pub end: Option<Record>,
    pub rows: Vec<Row>,
    /// When the entry began.
    pub ts: u64,
    /// When it last changed.
    pub last_ts: u64,
}

impl Entry {
    /// The request this entry is, if it is one.
    pub fn request(&self) -> Option<&ReqStart> {
        match &self.head.as_ref()?.ev {
            Ev::RequestStart(start) => Some(start),
            _ => None,
        }
    }

    /// How the request ended, once it has.
    pub fn request_end(&self) -> Option<&ReqEnd> {
        match &self.end.as_ref()?.ev {
            Ev::RequestEnd(end) => Some(end),
            _ => None,
        }
    }

    /// Whether this is a reload that changed nothing running, with nothing
    /// under it worth reading — no diagnostic, no policy report: an entry
    /// not to show.
    pub fn reload_without_effect(&self) -> bool {
        self.end.as_ref().is_some_and(Record::reload_without_effect)
            && self.rows.iter().all(|row| row.level() < Level::Info)
    }

    /// The startup this entry is, if it is one.
    pub fn startup(&self) -> Option<&StartupStart> {
        match &self.head.as_ref()?.ev {
            Ev::StartupStart(start) => Some(start),
            _ => None,
        }
    }

    /// How the startup ended, once it has.
    pub fn startup_end(&self) -> Option<&StartupEnd> {
        match &self.end.as_ref()?.ev {
            Ev::StartupEnd { end, .. } => Some(end),
            _ => None,
        }
    }

    /// The infrastructure start this entry is, if it is one.
    pub fn infra_start(&self) -> Option<&StartRec> {
        match &self.head.as_ref()?.ev {
            Ev::Start(start) => Some(start),
            _ => None,
        }
    }

    /// Whether the entry is still waiting for its end.
    pub fn in_flight(&self) -> bool {
        self.head.is_some() && self.end.is_none()
    }

    /// The most severe level of anything in the entry.
    pub fn level(&self) -> Level {
        let own = [&self.head, &self.end]
            .into_iter()
            .flatten()
            .map(Record::level);
        own.chain(self.rows.iter().filter(|r| !r.rec.folded()).map(Row::level))
            .max()
            .unwrap_or(Level::Info)
    }

    /// How many of the entry's rows are folded away.
    pub fn folded(&self) -> usize {
        self.rows.iter().filter(|r| r.rec.folded()).count()
    }
}

/// Entries in the order they began. See the module docs.
#[derive(Default)]
pub struct Feed {
    entries: VecDeque<Entry>,
    /// The serial number of each live entry id's latest entry; an entry's
    /// position is its serial less `dropped`.
    index: HashMap<String, u64>,
    /// How many entries have been dropped off the front.
    dropped: u64,
}

impl Feed {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn get(&self, i: usize) -> Option<&Entry> {
        self.entries.get(i)
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &Entry> + ExactSizeIterator {
        self.entries.iter()
    }

    /// A number that names an entry for as long as it is in the feed, unlike
    /// its position, which shifts when old entries are dropped.
    pub fn serial(&self, i: usize) -> u64 {
        self.dropped + i as u64
    }

    /// The current position of the entry with this serial, if it is still here.
    pub fn position(&self, serial: u64) -> Option<usize> {
        let i = usize::try_from(serial.checked_sub(self.dropped)?).ok()?;
        (i < self.entries.len()).then_some(i)
    }

    /// Folds one record in. Returns how many entries were dropped off the
    /// front to make room, which is what a viewer anchored to a position needs
    /// to stay put.
    pub fn apply(&mut self, rec: Record) -> usize {
        match rec.ev {
            // The one-line forms are a start and an end; take them apart so the
            // rest only deals in the two-record shape.
            Ev::Request { start, end } => {
                let (entry, ts, depth, parent) = (rec.entry, rec.ts, rec.depth, rec.parent);
                let part = |ev| Record {
                    ts,
                    entry: entry.clone(),
                    depth,
                    parent: parent.clone(),
                    continued: rec.continued,
                    ev,
                };
                self.apply(part(Ev::RequestStart(start))) + self.apply(part(Ev::RequestEnd(end)))
            }
            Ev::Startup { start, end } => {
                let (entry, ts, depth, parent) = (rec.entry, rec.ts, rec.depth, rec.parent);
                let svc = start.svc.clone();
                let part = |ev| Record {
                    ts,
                    entry: entry.clone(),
                    depth,
                    parent: parent.clone(),
                    continued: rec.continued,
                    ev,
                };
                self.apply(part(Ev::StartupStart(start)))
                    + self.apply(part(Ev::StartupEnd { svc, end }))
            }
            // Only an ordered stream has entries stepping aside.
            Ev::StillRunning { .. } => 0,
            _ => self.fold(rec),
        }
    }

    fn fold(&mut self, rec: Record) -> usize {
        let opens = rec.opens_entry();
        let existing = self
            .index
            .get(&rec.entry)
            .and_then(|serial| self.position(*serial))
            // A stretch of loose lines only continues while it is the newest
            // thing in the feed; otherwise the line starts a new stretch, where
            // it belongs in time.
            .filter(|&i| self.entries[i].head.is_some() || i + 1 == self.entries.len());
        let i = match existing {
            Some(i) => i,
            None => {
                self.index
                    .insert(rec.entry.clone(), self.dropped + self.entries.len() as u64);
                self.entries.push_back(Entry {
                    id: rec.entry.clone(),
                    head: None,
                    end: None,
                    rows: Vec::new(),
                    ts: rec.ts,
                    last_ts: rec.ts,
                });
                self.entries.len() - 1
            }
        };
        let entry = &mut self.entries[i];
        entry.last_ts = entry.last_ts.max(rec.ts);

        if opens {
            // A continued block repeats the opening record; the first stands.
            if entry.head.is_none() {
                entry.head = Some(rec);
            }
        } else if rec.closes_entry() {
            entry.end = Some(rec);
        } else if let Some(row) = entry.rows.iter_mut().rev().find(|row| completes(row, &rec)) {
            row.end = Some(rec);
        } else if let Some(row) = entry.rows.iter_mut().rev().find(|row| resumes(row, &rec)) {
            // Waiting again, for another attempt: the row is open again, and
            // still counts from when the waiting began.
            row.end = None;
        } else {
            let at = place(&entry.rows, &rec);
            entry.rows.insert(at, Row { rec, end: None });
        }

        let mut removed = 0;
        while self.entries.len() > MAX_ENTRIES {
            if let Some(old) = self.entries.pop_front()
                && self.index.get(&old.id) == Some(&self.dropped)
            {
                self.index.remove(&old.id);
            }
            self.dropped += 1;
            removed += 1;
        }
        removed
    }
}

/// Where in `rows` a new row for `rec` goes: among what is already under its
/// parent, after what happened before it, so that rows stay in tree order and
/// siblings in time order whatever arrived in between. A row whose parent
/// isn't here goes last.
fn place(rows: &[Row], rec: &Record) -> usize {
    // What is under the parent: `rows[lo..hi]`.
    let (lo, hi) = if rec.parent.is_empty() && rec.depth == 1 {
        (0, rows.len())
    } else {
        let parent = (!rec.parent.is_empty())
            .then(|| {
                rows.iter().rposition(|row| {
                    row.rec.depth + 1 == rec.depth && row.rec.key().as_deref() == Some(&rec.parent)
                })
            })
            .flatten();
        let Some(i) = parent else {
            return rows.len();
        };
        let under = rows[i + 1..]
            .iter()
            .take_while(|row| row.rec.depth >= rec.depth)
            .count();
        (i + 1, i + 1 + under)
    };
    rows[lo..hi]
        .iter()
        .position(|row| row.rec.depth == rec.depth && row.rec.ts > rec.ts)
        .map_or(hi, |j| lo + j)
}

/// Whether `rec` is the end of what `row` began.
fn completes(row: &Row, rec: &Record) -> bool {
    if row.end.is_some() || row.rec.depth != rec.depth {
        return false;
    }
    match (&row.rec.ev, &rec.ev) {
        (Ev::CallStart(start), Ev::CallEnd { span, .. }) => start.span == *span,
        (Ev::StartupStart(start), Ev::StartupEnd { svc, .. }) => start.svc == *svc,
        (Ev::Start(began), Ev::Start(now)) | (Ev::Wait(began), Ev::Wait(now)) => {
            began.starting() && !now.starting() && began.what == now.what && began.name == now.name
        }
        _ => false,
    }
}

/// Whether `rec` is another attempt at what `row` waited for and saw fail.
fn resumes(row: &Row, rec: &Record) -> bool {
    match (&row.rec.ev, &rec.ev) {
        (Ev::Wait(began), Ev::Wait(again)) => {
            row.end.is_some()
                && row.rec.depth == rec.depth
                && again.starting()
                && began.what == again.what
                && began.name == again.name
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::LogRec;

    fn rec(ts: u64, entry: &str, depth: u32, ev: Ev) -> Record {
        Record {
            ts,
            entry: entry.into(),
            depth,
            continued: false,
            parent: String::new(),
            ev,
        }
    }

    fn start(span: &str) -> ReqStart {
        ReqStart {
            method: "POST".into(),
            path: "/orders".into(),
            svc: "orders".into(),
            span: span.into(),
            ..Default::default()
        }
    }

    fn ended(status: u32) -> ReqEnd {
        ReqEnd {
            status,
            dur_ms: 88,
            held_ms: 0,
            error: status >= 400,
        }
    }

    fn log(ts: u64, entry: &str, depth: u32, level: Level) -> Record {
        rec(
            ts,
            entry,
            depth,
            Ev::Log(LogRec {
                svc: "orders".into(),
                level,
                msg: "hello".into(),
                fields: Default::default(),
                trace: String::new(),
                logger: String::new(),
                inferred: false,
                folded: false,
            }),
        )
    }

    #[test]
    fn a_request_is_one_entry_that_fills_in_as_it_goes() {
        let mut feed = Feed::new();
        feed.apply(rec(1000, "req/a", 0, Ev::RequestStart(start("aa"))));
        assert!(feed.get(0).unwrap().in_flight());

        feed.apply(log(1001, "req/a", 1, Level::Info));
        feed.apply(rec(1002, "req/a", 1, Ev::CallStart(start("bb"))));
        feed.apply(log(1003, "req/a", 2, Level::Error));
        feed.apply(rec(
            1004,
            "req/a",
            1,
            Ev::CallEnd {
                span: "bb".into(),
                end: ended(402),
            },
        ));
        feed.apply(rec(1005, "req/a", 0, Ev::RequestEnd(ended(500))));

        assert_eq!(feed.len(), 1);
        let entry = feed.get(0).unwrap();
        assert!(!entry.in_flight());
        assert_eq!(entry.request_end().unwrap().status, 500);
        // The call is one row, completed in place — not a start and an end.
        assert_eq!(entry.rows.len(), 3);
        assert!(entry.rows[1].end.is_some());
        assert_eq!(entry.level(), Level::Error);
    }

    #[test]
    fn rows_sit_under_their_parent_in_the_order_they_happened() {
        let mut feed = Feed::new();
        let under = |mut rec: Record, parent: &str| {
            rec.parent = parent.into();
            rec
        };
        feed.apply(rec(1000, "req/a", 0, Ev::RequestStart(start("aa"))));
        feed.apply(rec(1002, "req/a", 1, Ev::CallStart(start("bb"))));
        feed.apply(rec(1003, "req/a", 1, Ev::CallStart(start("cc"))));
        feed.apply(under(log(1010, "req/a", 2, Level::Info), "bb"));
        feed.apply(under(log(1011, "req/a", 2, Level::Warn), "cc"));
        // Read late: it happened before either call began.
        feed.apply(log(1001, "req/a", 1, Level::Error));
        let rows: Vec<(u32, u64)> = feed
            .get(0)
            .unwrap()
            .rows
            .iter()
            .map(|r| (r.depth(), r.rec.ts))
            .collect();
        assert_eq!(
            rows,
            [(1, 1001), (1, 1002), (2, 1010), (1, 1003), (2, 1011)]
        );
    }

    #[test]
    fn a_one_line_request_is_the_same_entry_as_its_two_halves() {
        let mut feed = Feed::new();
        feed.apply(rec(
            1000,
            "req/a",
            0,
            Ev::Request {
                start: start("aa"),
                end: ended(200),
            },
        ));
        let entry = feed.get(0).unwrap();
        assert_eq!(entry.request().unwrap().path, "/orders");
        assert_eq!(entry.request_end().unwrap().status, 200);
    }

    #[test]
    fn entries_keep_the_order_they_began_in() {
        let mut feed = Feed::new();
        feed.apply(rec(1000, "req/a", 0, Ev::RequestStart(start("aa"))));
        feed.apply(rec(1001, "req/b", 0, Ev::RequestStart(start("bb"))));
        feed.apply(rec(1002, "req/b", 0, Ev::RequestEnd(ended(200))));
        feed.apply(rec(1003, "req/a", 0, Ev::RequestEnd(ended(200))));
        let ids: Vec<&str> = feed.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ["req/a", "req/b"]);
    }

    #[test]
    fn loose_lines_join_a_stretch_only_while_it_is_the_newest_thing() {
        let mut feed = Feed::new();
        feed.apply(log(1000, "run", 0, Level::Info));
        feed.apply(log(1001, "run", 0, Level::Info));
        feed.apply(rec(1002, "req/a", 0, Ev::RequestStart(start("aa"))));
        feed.apply(log(1003, "run", 0, Level::Info));
        let shape: Vec<(&str, usize)> =
            feed.iter().map(|e| (e.id.as_str(), e.rows.len())).collect();
        assert_eq!(shape, [("run", 2), ("req/a", 0), ("run", 1)]);
    }

    #[test]
    fn a_continued_block_does_not_start_a_second_entry() {
        let mut feed = Feed::new();
        feed.apply(rec(1000, "req/a", 0, Ev::RequestStart(start("aa"))));
        feed.apply(rec(1500, "req/b", 0, Ev::RequestStart(start("bb"))));
        let mut again = rec(1000, "req/a", 0, Ev::RequestStart(start("aa")));
        again.continued = true;
        feed.apply(again);
        feed.apply(log(2000, "req/a", 1, Level::Info));
        assert_eq!(feed.len(), 2);
        assert_eq!(feed.get(0).unwrap().rows.len(), 1);
    }

    #[test]
    fn old_entries_fall_off_and_serials_still_find_the_rest() {
        let mut feed = Feed::new();
        let mut dropped = 0;
        for i in 0..(MAX_ENTRIES as u64 + 5) {
            dropped += feed.apply(rec(i, &format!("req/{i}"), 0, Ev::RequestStart(start("s"))));
        }
        assert_eq!(dropped, 5);
        assert_eq!(feed.len(), MAX_ENTRIES);
        assert_eq!(feed.position(4), None);
        assert_eq!(feed.position(5), Some(0));
        assert_eq!(feed.serial(0), 5);
        // A record for an entry still in the feed finds it.
        feed.apply(rec(9999, "req/5", 0, Ev::RequestEnd(ended(200))));
        assert!(!feed.get(0).unwrap().in_flight());
    }
}
