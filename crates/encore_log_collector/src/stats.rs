//! Collector counters.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// What a collector has done since it started. Loss shows in
/// `cri_errors`, `read_errors`, `rotated_lost`, `unread_lines`,
/// `in_process_dropped`, and each sink's `dropped`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stats {
    /// CRI lines read from process log files.
    pub lines_read: u64,
    /// Records handed to the sinks, from files and in process. Each sink
    /// gets them all, less its `dropped`.
    pub records: u64,
    /// Lines lost for not being CRI lines, or for running past 2 MiB
    /// without a newline.
    pub cri_errors: u64,
    /// Failed lists, opens, stats, seeks, and reads of the directory or a
    /// file; what they would have read may be lost. Each is logged.
    pub read_errors: u64,
    /// Times rotation got ahead of the collector: a run of rotated files
    /// was removed before it was read.
    pub rotated_lost: u64,
    /// Lines left in the files when shutdown's deadline passed: counted,
    /// not read.
    pub unread_lines: u64,
    /// In-process records dropped on a full queue or after shutdown.
    pub in_process_dropped: u64,
    /// Per sink, in the order they run: the console sink, the OTLP sinks,
    /// then the sinks passed in.
    pub sinks: Vec<SinkStats>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SinkStats {
    /// `console`, `otlp:<destination>`, or the sink's own.
    pub name: String,
    /// Records the sink lost: dropped on its full queue, or by the sink
    /// itself (a console write not taken, a failed export).
    pub dropped: u64,
}

/// What [`drain`](crate::LogCollectorHandle::drain) ended with.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Drained {
    pub stats: Stats,
    /// Lines the processes printed that were not written to the files.
    pub process_lines: u64,
}

impl Drained {
    /// What was lost, one message each.
    pub fn losses(&self) -> Vec<String> {
        let s = &self.stats;
        let mut out = Vec::new();
        let mut lost = |n: u64, message: String| {
            if n > 0 {
                out.push(message);
            }
        };
        let n = self.process_lines;
        lost(n, format!("{n} lines not written to the process log files"));
        lost(
            s.cri_errors,
            format!("{} lines unreadable in the process log files", s.cri_errors),
        );
        lost(
            s.read_errors,
            format!("{} errors reading the process log files", s.read_errors),
        );
        lost(
            s.rotated_lost,
            format!(
                "process log files rotated away unread {} times",
                s.rotated_lost
            ),
        );
        lost(
            s.unread_lines,
            format!(
                "{} lines left unread in the process log files",
                s.unread_lines
            ),
        );
        lost(
            s.in_process_dropped,
            format!(
                "{} in-process records dropped on a full queue",
                s.in_process_dropped
            ),
        );
        for sink in &s.sinks {
            lost(
                sink.dropped,
                format!("{} records dropped by {}", sink.dropped, sink.name),
            );
        }
        out
    }
}

#[derive(Debug, Default)]
pub(crate) struct Counters {
    pub lines_read: AtomicU64,
    pub records: AtomicU64,
    pub cri_errors: AtomicU64,
    pub read_errors: AtomicU64,
    pub rotated_lost: AtomicU64,
    pub unread_lines: AtomicU64,
    pub in_process_dropped: AtomicU64,
    pub sinks: Vec<Arc<SinkCounter>>,
}

#[derive(Debug)]
pub(crate) struct SinkCounter {
    pub name: String,
    pub dropped: AtomicU64,
}

pub(crate) fn add(counter: &AtomicU64, n: u64) {
    counter.fetch_add(n, Ordering::Relaxed);
}

impl Counters {
    pub(crate) fn snapshot(&self) -> Stats {
        let get = |c: &AtomicU64| c.load(Ordering::Relaxed);
        Stats {
            lines_read: get(&self.lines_read),
            records: get(&self.records),
            cri_errors: get(&self.cri_errors),
            read_errors: get(&self.read_errors),
            rotated_lost: get(&self.rotated_lost),
            unread_lines: get(&self.unread_lines),
            in_process_dropped: get(&self.in_process_dropped),
            sinks: self
                .sinks
                .iter()
                .map(|s| SinkStats {
                    name: s.name.clone(),
                    dropped: get(&s.dropped),
                })
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn losses_name_each_loss() {
        let drained = Drained {
            stats: Stats {
                lines_read: 9,
                records: 9,
                cri_errors: 1,
                read_errors: 2,
                rotated_lost: 3,
                unread_lines: 4,
                in_process_dropped: 5,
                sinks: vec![
                    SinkStats {
                        name: "console".into(),
                        dropped: 0,
                    },
                    SinkStats {
                        name: "otlp:x".into(),
                        dropped: 6,
                    },
                ],
            },
            process_lines: 7,
        };
        assert_eq!(
            drained.losses(),
            [
                "7 lines not written to the process log files",
                "1 lines unreadable in the process log files",
                "2 errors reading the process log files",
                "process log files rotated away unread 3 times",
                "4 lines left unread in the process log files",
                "5 in-process records dropped on a full queue",
                "6 records dropped by otlp:x",
            ]
        );
        assert!(Drained::default().losses().is_empty());
    }
}
