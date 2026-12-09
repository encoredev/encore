//! Putting records in an order a reader can follow.
//!
//! Entries overlap in time, so records read in arrival order interleave: three
//! requests' log lines shuffled together. The [`Serializer`] reorders them the
//! way `redo` serializes a parallel build's log
//! (<https://apenwarr.ca/log/20181106>): entries are written in the order they
//! began, the oldest unfinished one streams live, and everything that began
//! after it is held back until it is done. The result reads as one entry after
//! another, each whole.
//!
//! A build ends; a server's requests may not (an export, a websocket). So an
//! entry that keeps others waiting longer than the hold budget is told to step
//! aside: a `still_running` record marks the spot, the others are written, and
//! whatever the entry says later appears as a block marked `continued`, led by
//! a copy of the entry's opening record so the block explains itself.
//!
//! Records keep their true timestamps throughout. Only the order changes.

use std::collections::{HashMap, VecDeque};

use crate::record::{Ev, Record};

/// How long the oldest unfinished entry may hold up the ones behind it.
const HOLD_MS: u64 = 1000;
/// How long a finished entry is kept open for stragglers: a service's output
/// reaches the daemon through a pipe, a little after the proxy has seen the
/// response.
const SETTLE_MS: u64 = 50;
/// How long an entry's opening record is kept back in the hope that the entry
/// finishes and can be written as one line. Most requests do.
const LINGER_MS: u64 = 150;
/// How many entries' opening records are kept for leading `continued` blocks.
const HEADERS: usize = 1024;

struct Buf {
    entry: String,
    /// Records not yet written.
    pending: Vec<Record>,
    /// When the entry finished, once it has.
    done_at: Option<u64>,
    /// Whether the entry opened with a record that an end will match. One that
    /// didn't is a loose line or a stretch of them: done as soon as written.
    spans: bool,
    /// Whether any of it has been written.
    streamed: bool,
    /// Whether it has been told to step aside.
    stepped: bool,
    /// Whether what it writes next picks it back up after other entries.
    resume: bool,
    /// The timestamp of its first record.
    began: u64,
}

/// Orders [`Record`]s so that entries don't interleave. See the module docs.
///
/// Feed it records with [`push`](Self::push) and collect what is ready to write
/// with [`drain`](Self::drain), which also wants calling on a timer: part of
/// what it decides depends only on time passing.
pub struct Serializer {
    queue: VecDeque<Buf>,
    /// Opening records of recent entries, to lead `continued` blocks with.
    headers: HashMap<String, Record>,
    header_order: VecDeque<String>,
    /// Since when the head of the queue has been keeping others waiting.
    blocked_since: Option<u64>,
}

impl Default for Serializer {
    fn default() -> Self {
        Self::new()
    }
}

impl Serializer {
    pub fn new() -> Self {
        Self {
            queue: VecDeque::new(),
            headers: HashMap::new(),
            header_order: VecDeque::new(),
            blocked_since: None,
        }
    }

    /// Takes a record in arrival order.
    pub fn push(&mut self, rec: Record) {
        let opens = rec.opens_entry();
        let closes = rec.closes_entry();
        let ts = rec.ts;
        if opens && !self.headers.contains_key(&rec.entry) {
            self.headers.insert(rec.entry.clone(), rec.clone());
            self.header_order.push_back(rec.entry.clone());
            while self.header_order.len() > HEADERS {
                if let Some(old) = self.header_order.pop_front() {
                    self.headers.remove(&old);
                }
            }
        }

        let buf = match self.queue.iter_mut().find(|b| b.entry == rec.entry) {
            Some(buf) => buf,
            None => {
                // A record for an entry that was already written out is a
                // straggler: a block of its own, picking the entry back up.
                let late = !opens && self.headers.contains_key(&rec.entry);
                self.queue.push_back(Buf {
                    entry: rec.entry.clone(),
                    pending: Vec::new(),
                    done_at: None,
                    spans: opens,
                    streamed: late,
                    stepped: false,
                    resume: late,
                    began: ts,
                });
                self.queue.back_mut().expect("just pushed")
            }
        };
        buf.pending.push(rec);
        if closes || !buf.spans {
            buf.done_at = Some(ts);
        }
    }

    /// Returns the records that are ready to be written, in order, as of `now`
    /// (milliseconds since the Unix epoch).
    pub fn drain(&mut self, now: u64) -> Vec<Record> {
        let mut out = Vec::new();
        // Each pass either finishes the head, moves it to the back, or stops.
        // Moving is bounded so entries that are all still running can't spin.
        let mut moves = 0;
        while let Some(head) = self.queue.front() {
            let lingering = head.spans
                && !head.streamed
                && head.done_at.is_none()
                && now < head.began.saturating_add(LINGER_MS);
            if lingering {
                break;
            }
            let others_waiting = self.queue.iter().skip(1).any(|b| !b.pending.is_empty());
            let wrote = !head.pending.is_empty();
            self.write_head(&mut out);
            let head = self.queue.front().expect("checked above");

            if let Some(done_at) = head.done_at {
                let settle = if head.spans { SETTLE_MS } else { 0 };
                if now < done_at.saturating_add(settle) {
                    break;
                }
                self.queue.pop_front();
                self.blocked_since = None;
                continue;
            }

            if !others_waiting {
                self.blocked_since = None;
                break;
            }
            // An entry that already stepped aside once has used its budget.
            let since = *self.blocked_since.get_or_insert(now);
            if !head.stepped && now.saturating_sub(since) < HOLD_MS {
                break;
            }
            if moves >= self.queue.len() {
                break;
            }
            moves += 1;
            let mut head = self.queue.pop_front().expect("checked above");
            // Say so only if there is something on the page to explain.
            if wrote || !head.stepped {
                out.push(Record {
                    ts: now,
                    entry: head.entry.clone(),
                    depth: 1,
                    continued: false,
                    parent: String::new(),
                    ev: Ev::StillRunning {
                        after_ms: now.saturating_sub(head.began),
                    },
                });
            }
            head.stepped = true;
            head.resume = true;
            self.queue.push_back(head);
            self.blocked_since = None;
        }
        out
    }

    /// Writes out everything still held, finished or not. For when the run ends.
    pub fn finish(&mut self) -> Vec<Record> {
        let mut out = Vec::new();
        while !self.queue.is_empty() {
            self.write_head(&mut out);
            self.queue.pop_front();
        }
        out
    }

    /// Whether anything is being held back.
    pub fn is_idle(&self) -> bool {
        self.queue.iter().all(|b| b.pending.is_empty())
    }

    /// Moves the head's pending records to `out`.
    fn write_head(&mut self, out: &mut Vec<Record>) {
        let Some(head) = self.queue.front_mut() else {
            return;
        };
        if head.pending.is_empty() {
            return;
        }
        let mut pending = std::mem::take(&mut head.pending);
        if head.done_at.is_some() && !head.streamed {
            collapse(&mut pending);
        }
        if head.resume {
            match self.headers.get(&head.entry) {
                // Lead with the entry's opening record, so the block says what
                // it is a continuation of.
                Some(header) if !pending[0].opens_entry() => {
                    let mut header = header.clone();
                    header.continued = true;
                    out.push(header);
                }
                _ => pending[0].continued = true,
            }
        }
        head.resume = false;
        head.streamed = true;
        out.append(&mut pending);
    }
}

/// Merges an entry that turned out to have nothing visible inside it into one
/// record: a request's start and end become a `request`, a startup's a
/// `startup`. Folded lines follow the merged record.
fn collapse(records: &mut Vec<Record>) {
    let visible: Vec<usize> = (0..records.len())
        .filter(|&i| !records[i].folded())
        .collect();
    let [first, last] = visible[..] else {
        return;
    };
    let merged = match (&records[first].ev, &records[last].ev) {
        (Ev::RequestStart(start), Ev::RequestEnd(end)) => Ev::Request {
            start: start.clone(),
            end: end.clone(),
        },
        (Ev::StartupStart(start), Ev::StartupEnd { end, .. }) => Ev::Startup {
            start: start.clone(),
            end: end.clone(),
        },
        _ => return,
    };
    if !(records[first].opens_entry() && records[last].closes_entry()) {
        return;
    }
    records[first].ev = merged;
    records.remove(last);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{Level, LogRec, OutputRec, ReqEnd, ReqStart, StartupEnd, StartupStart};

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

    fn start(ts: u64, entry: &str) -> Record {
        rec(
            ts,
            entry,
            0,
            Ev::RequestStart(ReqStart {
                method: "GET".into(),
                path: format!("/{entry}"),
                svc: "orders".into(),
                ..Default::default()
            }),
        )
    }

    fn end(ts: u64, entry: &str) -> Record {
        rec(
            ts,
            entry,
            0,
            Ev::RequestEnd(ReqEnd {
                status: 200,
                dur_ms: 5,
                ..Default::default()
            }),
        )
    }

    fn log(ts: u64, entry: &str) -> Record {
        rec(
            ts,
            entry,
            1,
            Ev::Log(LogRec {
                svc: "orders".into(),
                level: Level::Info,
                msg: "hello".into(),
                fields: Default::default(),
                trace: String::new(),
                logger: String::new(),
                inferred: false,
                folded: false,
            }),
        )
    }

    /// `entry:ev`, with `+` for a continued record.
    fn shape(records: &[Record]) -> Vec<String> {
        records
            .iter()
            .map(|r| {
                let json = serde_json::to_value(r).unwrap();
                let mark = if r.continued { "+" } else { "" };
                format!("{}:{}{mark}", r.entry, json["ev"].as_str().unwrap())
            })
            .collect()
    }

    #[test]
    fn overlapping_entries_come_out_one_after_the_other() {
        let mut s = Serializer::new();
        for r in [
            start(1000, "a"),
            start(1001, "b"),
            log(1002, "b"),
            log(1003, "a"),
            end(1004, "b"),
            end(1005, "a"),
        ] {
            s.push(r);
        }
        assert_eq!(
            shape(&s.drain(2000)),
            [
                "a:request.start",
                "a:log",
                "a:request.end",
                "b:request.start",
                "b:log",
                "b:request.end",
            ]
        );
        assert!(s.is_idle());
    }

    #[test]
    fn the_oldest_unfinished_entry_streams_live() {
        let mut s = Serializer::new();
        s.push(start(1000, "a"));
        // Not at once: it may yet turn out to be a one-liner.
        assert!(s.drain(1000).is_empty());
        assert_eq!(shape(&s.drain(1150)), ["a:request.start"]);
        s.push(start(1001, "b"));
        s.push(end(1002, "b"));
        // `b` is done, but `a` began first and hasn't used up its budget.
        assert!(s.drain(1160).is_empty());
        s.push(log(1200, "a"));
        assert_eq!(shape(&s.drain(1200)), ["a:log"]);
        s.push(end(1300, "a"));
        assert_eq!(
            shape(&s.drain(1400)),
            ["a:request.end", "b:request"],
            "a is settled, so b follows — whole, as one line"
        );
    }

    #[test]
    fn a_finished_entry_waits_a_moment_for_stragglers() {
        let mut s = Serializer::new();
        s.push(start(1000, "a"));
        s.push(end(1010, "a"));
        s.push(start(1020, "b"));
        s.push(end(1021, "b"));
        // `a` is written at once; `b` waits until `a` has settled.
        assert_eq!(shape(&s.drain(1030)), ["a:request"]);
        s.push(log(1040, "a"));
        assert_eq!(shape(&s.drain(1100)), ["a:log", "b:request"]);
    }

    #[test]
    fn an_entry_that_blocks_too_long_steps_aside_and_continues_later() {
        let mut s = Serializer::new();
        s.push(start(1000, "slow"));
        assert_eq!(shape(&s.drain(1200)), ["slow:request.start"]);
        s.push(start(1500, "b"));
        s.push(end(1510, "b"));
        assert!(s.drain(1600).is_empty(), "within the hold budget");

        let out = s.drain(2600);
        assert_eq!(shape(&out), ["slow:still_running", "b:request"]);
        assert_eq!(out[0].ev, Ev::StillRunning { after_ms: 1600 });

        // What `slow` says next is led by its opening record, marked continued.
        s.push(log(3000, "slow"));
        s.push(end(3100, "slow"));
        assert_eq!(
            shape(&s.drain(3200)),
            ["slow:request.start+", "slow:log", "slow:request.end"]
        );
        assert!(s.is_idle());
    }

    #[test]
    fn an_entry_that_stepped_aside_gets_no_second_budget() {
        let mut s = Serializer::new();
        s.push(start(1000, "slow"));
        s.push(start(1001, "b"));
        s.push(end(1002, "b"));
        s.drain(1200);
        s.drain(2300);
        // `slow` is at the head again, with `c` waiting behind it.
        s.push(log(3000, "slow"));
        s.push(start(3001, "c"));
        s.push(end(3002, "c"));
        assert_eq!(
            shape(&s.drain(3100)),
            [
                "slow:request.start+",
                "slow:log",
                "slow:still_running",
                "c:request"
            ]
        );
    }

    #[test]
    fn a_line_for_an_entry_already_written_is_a_continued_block() {
        let mut s = Serializer::new();
        s.push(start(1000, "a"));
        s.push(end(1010, "a"));
        assert_eq!(shape(&s.drain(1100)), ["a:request"]);
        s.push(log(1500, "a"));
        assert_eq!(shape(&s.drain(1500)), ["a:request.start+", "a:log"]);
    }

    #[test]
    fn loose_lines_are_written_as_they_come() {
        let mut s = Serializer::new();
        let note = |ts| {
            rec(
                ts,
                "run",
                0,
                Ev::Note {
                    level: Level::Info,
                    text: "hello".into(),
                },
            )
        };
        s.push(note(1000));
        assert_eq!(shape(&s.drain(1000)), ["run:note"]);
        s.push(note(1001));
        assert_eq!(shape(&s.drain(1001)), ["run:note"]);
    }

    #[test]
    fn a_startup_with_only_folded_output_collapses_and_keeps_its_lines() {
        let mut s = Serializer::new();
        s.push(rec(
            1000,
            "startup/users/1",
            0,
            Ev::StartupStart(StartupStart {
                svc: "users".into(),
                ..Default::default()
            }),
        ));
        s.push(rec(
            1100,
            "startup/users/1",
            1,
            Ev::Output(OutputRec {
                svc: "users".into(),
                line: "listening".into(),
                stderr: false,
                build: false,
                inferred: false,
                folded: true,
            }),
        ));
        s.push(rec(
            1900,
            "startup/users/1",
            0,
            Ev::StartupEnd {
                svc: "users".into(),
                end: StartupEnd {
                    ok: true,
                    dur_ms: 900,
                    lines: 1,
                    ..Default::default()
                },
            },
        ));
        // Held behind nothing, but never streamed: it arrives whole.
        let out = s.finish();
        assert_eq!(
            shape(&out),
            ["startup/users/1:startup", "startup/users/1:output"]
        );
    }

    #[test]
    fn finishing_writes_out_what_is_still_running() {
        let mut s = Serializer::new();
        s.push(start(1000, "a"));
        s.push(start(1001, "b"));
        s.push(log(1002, "b"));
        assert_eq!(shape(&s.drain(1200)), ["a:request.start"]);
        assert_eq!(shape(&s.finish()), ["b:request.start", "b:log"]);
    }
}
