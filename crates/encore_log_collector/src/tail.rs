//! Following the process log files of a directory. Blocking file I/O; the
//! collector runs it off the async workers.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use encore_log_files::{self as log_files, Follower, Lines, Stream};
use tokio::sync::mpsc;

use crate::config::StartPosition;
use crate::entry::Entry;
use crate::join::Joiner;
use crate::stats::{Counters, add};

/// Bytes read from one file per poll; the rest waits for the next.
const READ_BUDGET: u64 = 4 << 20;

/// How long a stream's pieces wait for the `F` line ending them, with
/// nothing more of them read, before they are emitted as a line.
const PIECE_IDLE: Duration = Duration::from_secs(5);

/// Entries handed to the collector's task at once.
const HANDOFF: usize = 1024;

/// Where reads put their entries: handed to the collector's task in chunks
/// of [`HANDOFF`], waiting while it is behind.
pub(crate) struct Out {
    entries: Vec<Entry>,
    tx: mpsc::Sender<Vec<Entry>>,
    /// Set once reading is abandoned.
    abandon: Arc<AtomicBool>,
}

impl Out {
    pub(crate) fn new(tx: mpsc::Sender<Vec<Entry>>, abandon: Arc<AtomicBool>) -> Self {
        Out {
            entries: Vec::new(),
            tx,
            abandon,
        }
    }

    fn push(&mut self, entry: Entry) {
        self.entries.push(entry);
        if self.entries.len() >= HANDOFF {
            self.hand_off();
        }
    }

    /// Hand over what is held. Dropped once the collector's task is gone.
    pub(crate) fn hand_off(&mut self) {
        if !self.entries.is_empty() {
            let _ = self.tx.blocking_send(std::mem::take(&mut self.entries));
        }
    }

    /// Reading is abandoned, or the collector's task stopped taking
    /// entries.
    fn cancelled(&self) -> bool {
        self.abandon.load(Ordering::Relaxed) || self.tx.is_closed()
    }
}

pub(crate) struct Tailer {
    dir: PathBuf,
    start: StartPosition,
    max_line: usize,
    piece_idle: Duration,
    /// The directory has been listed once.
    listed: bool,
    /// Files are read only up to their length when finishing started.
    finishing: bool,
    /// By file name.
    files: BTreeMap<String, Followed>,
    counters: Arc<Counters>,
    /// Called at named points of reading, to change files in between.
    #[cfg(test)]
    hook: Option<Hook>,
}

#[cfg(test)]
type Hook = Box<dyn FnMut(&str) + Send>;

impl Tailer {
    pub(crate) fn new(
        dir: PathBuf,
        start: StartPosition,
        max_line: usize,
        counters: Arc<Counters>,
    ) -> Self {
        Tailer {
            dir,
            start,
            max_line,
            piece_idle: PIECE_IDLE,
            listed: false,
            finishing: false,
            files: BTreeMap::new(),
            counters,
            #[cfg(test)]
            hook: None,
        }
    }

    /// Read what the files gained since the last poll, up to a budget per
    /// file, into `out`. `true` when a file has more.
    pub(crate) fn poll(&mut self, out: &mut Out) -> bool {
        self.list();
        let mut more = false;
        for f in self.files.values_mut() {
            if out.cancelled() {
                break;
            }
            let mut cx = Cx {
                counters: &self.counters,
                finishing: self.finishing,
                now: Instant::now(),
                piece_idle: self.piece_idle,
                out: &mut *out,
            };
            more |= f.poll(&mut cx);
        }
        self.let_go(out);
        more
    }

    /// Close the files [gone](Follower::gone), emitting their pieces no `F`
    /// line ended. A file at the path later is followed anew.
    fn let_go(&mut self, out: &mut Out) {
        let gone: Vec<String> = self
            .files
            .iter()
            .filter(|(_, f)| f.follower.gone())
            .map(|(name, _)| name.clone())
            .collect();
        for name in gone {
            let Some(mut f) = self.files.remove(&name) else {
                continue;
            };
            let mut cx = Cx {
                counters: &self.counters,
                finishing: self.finishing,
                now: Instant::now(),
                piece_idle: self.piece_idle,
                out: &mut *out,
            };
            f.close(&mut cx);
        }
    }

    /// Read every file up to its length now, then emit the pieces no `F`
    /// line ended. Files rotated after one are read up to their length
    /// when opened. Once `out` is cancelled, counts the lines left unread
    /// instead.
    pub(crate) fn finish(&mut self, out: &mut Out) {
        self.finishing = true;
        for f in self.files.values_mut() {
            f.follower.limit();
        }
        self.at("finishing");
        self.list();
        for f in self.files.values_mut() {
            if out.cancelled() {
                break;
            }
            let mut cx = Cx {
                counters: &self.counters,
                finishing: true,
                now: Instant::now(),
                piece_idle: self.piece_idle,
                out: &mut *out,
            };
            f.poll(&mut cx);
            // Its rest is counted below, a line read in part included.
            if cx.out.cancelled() {
                break;
            }
            f.close(&mut cx);
        }
        if out.cancelled() {
            self.count_unread();
        }
    }

    /// Count the lines between each file's handle and its limit, without
    /// reading them as lines.
    fn count_unread(&mut self) {
        let mut unread = 0;
        for f in self.files.values_mut() {
            match f.follower.count_unread() {
                Ok(n) => unread += n,
                Err(err) => {
                    add(&self.counters.read_errors, 1);
                    let path = f.follower.path().display();
                    tracing::warn!(path = %path, %err, "counting unread process log lines failed");
                }
            }
        }
        add(&self.counters.unread_lines, unread);
    }

    /// Start following the files that appeared.
    fn list(&mut self) {
        let from_end = !self.listed && self.start == StartPosition::End;
        self.listed = true;
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return,
            Err(err) => {
                self.read_error("list", &self.dir, &err);
                return;
            }
        };
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if self.files.contains_key(&name) {
                continue;
            }
            let Some(unit) = log_files::unit_name(&name) else {
                continue;
            };
            let path = entry.path();
            match Follower::open(&path, from_end) {
                Ok(mut follower) => {
                    if self.finishing {
                        follower.limit();
                    }
                    let joiner = Joiner::new(self.max_line);
                    self.files.insert(
                        name,
                        Followed {
                            unit,
                            follower,
                            joiner,
                        },
                    );
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => self.read_error("open", &path, &err),
            }
        }
    }

    fn read_error(&self, op: &str, path: &Path, err: &io::Error) {
        add(&self.counters.read_errors, 1);
        tracing::warn!(path = %path.display(), op, %err, "reading process log files failed");
    }

    #[cfg(test)]
    fn at(&mut self, point: &str) {
        if let Some(hook) = &mut self.hook {
            hook(point);
        }
    }

    #[cfg(not(test))]
    fn at(&mut self, _: &str) {}
}

/// What reading a file needs besides the file.
struct Cx<'a> {
    counters: &'a Counters,
    /// No budget; files opened are read up to their length when opened.
    finishing: bool,
    /// When the poll started.
    now: Instant,
    piece_idle: Duration,
    out: &'a mut Out,
}

/// One unit's files, and the pieces of its lines.
struct Followed {
    unit: String,
    follower: Follower,
    joiner: Joiner,
}

impl Followed {
    /// Read on, then emit the pieces idle past their timeout. `true` when
    /// the budget ran out.
    fn poll(&mut self, cx: &mut Cx<'_>) -> bool {
        let budget = (!cx.finishing).then_some(READ_BUDGET);
        let more = self
            .follower
            .poll(budget, &mut reader(&self.unit, &mut self.joiner, cx));
        self.count_losses(cx);
        if more {
            return true;
        }
        let unit = &self.unit;
        let out = &mut *cx.out;
        self.joiner
            .expire(cx.now, cx.piece_idle, |time, stream, content, id| {
                out.push(process_entry(unit, stream, time, content, id))
            });
        false
    }

    /// Done with the file: its last line, then the pieces no `F` line
    /// ended.
    fn close(&mut self, cx: &mut Cx<'_>) {
        self.follower
            .end(&mut reader(&self.unit, &mut self.joiner, cx));
        let unit = &self.unit;
        self.joiner.finish(|time, stream, content, id| {
            cx.out.push(process_entry(unit, stream, time, content, id))
        });
    }

    fn count_losses(&mut self, cx: &Cx<'_>) {
        let losses = self.follower.take_losses();
        add(&cx.counters.rotated_lost, losses.rotated_lost);
        add(&cx.counters.cri_errors, losses.overlong);
        add(&cx.counters.read_errors, losses.read_errors);
    }
}

fn reader<'a>(unit: &'a str, joiner: &'a mut Joiner, cx: &'a mut Cx<'_>) -> Reader<'a> {
    Reader {
        unit,
        joiner,
        counters: cx.counters,
        now: cx.now,
        out: &mut *cx.out,
    }
}

/// Parses the lines a [`Follower`] reads, joins their pieces, and puts the
/// records out.
struct Reader<'a> {
    unit: &'a str,
    joiner: &'a mut Joiner,
    counters: &'a Counters,
    now: Instant,
    out: &'a mut Out,
}

impl Lines for Reader<'_> {
    fn line(&mut self, line: &[u8]) {
        add(&self.counters.lines_read, 1);
        let Some(parsed) = log_files::parse_line(line) else {
            add(&self.counters.cri_errors, 1);
            return;
        };
        let unit = self.unit;
        let out = &mut *self.out;
        self.joiner.push(
            parsed,
            parsed.instance,
            self.now,
            |time, stream, content, id| out.push(process_entry(unit, stream, time, content, id)),
        );
    }

    fn stopped(&self) -> bool {
        self.out.cancelled()
    }
}

fn process_entry(
    unit: &str,
    stream: Stream,
    time: SystemTime,
    content: &[u8],
    id: Option<&str>,
) -> Entry {
    let mut entry = Entry::from_line(unit, stream, time, content);
    entry.service_instance_id = id.map(Box::from);
    entry
}

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::time::SystemTime;

    use encore_log_files::{GONE_POLLS, Stream};

    use super::*;

    fn tailer(dir: &Path) -> Tailer {
        Tailer::new(
            dir.to_path_buf(),
            StartPosition::Beginning,
            1 << 20,
            Arc::new(Counters::default()),
        )
    }

    /// The bodies of the records `f` reads.
    fn bodies(t: &mut Tailer, f: impl FnOnce(&mut Tailer, &mut Out)) -> Vec<String> {
        let (tx, mut rx) = mpsc::channel(1 << 10);
        let mut out = Out::new(tx, Arc::default());
        f(t, &mut out);
        out.hand_off();
        drop(out);
        let mut bodies = Vec::new();
        while let Some(entries) = rx.blocking_recv() {
            bodies.extend(entries.into_iter().map(|e| e.record.body.unwrap()));
        }
        bodies
    }

    /// The bodies of the records one poll reads.
    fn poll(t: &mut Tailer) -> Vec<String> {
        bodies(t, |t, out| {
            t.poll(out);
        })
    }

    fn append(path: &Path, partial: bool, lines: &[&str]) {
        let mut buf = Vec::new();
        for line in lines {
            log_files::format_line(
                &mut buf,
                SystemTime::now(),
                Stream::Stdout,
                partial,
                line.as_bytes(),
            );
        }
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap()
            .write_all(&buf)
            .unwrap();
    }

    fn write(path: &Path, lines: &[&str]) {
        append(path, false, lines);
    }

    /// `a.log`'s path, its first file read by a poll.
    fn following(t: &mut Tailer, dir: &Path) -> PathBuf {
        let path = dir.join("a.log");
        write(&path, &["x"]);
        assert_eq!(poll(t), ["x"]);
        path
    }

    fn finish(t: &mut Tailer) -> Vec<String> {
        bodies(t, |t, out| t.finish(out))
    }

    #[test]
    fn finishing_reads_files_to_their_length_when_it_started() {
        let dir = tempfile::tempdir().unwrap();
        let mut t = tailer(dir.path());
        let path = following(&mut t, dir.path());
        write(&path, &["y"]);
        let p = path.clone();
        t.hook = Some(Box::new(move |at| {
            if at == "finishing" {
                write(&p, &["late"]);
            }
        }));
        assert_eq!(finish(&mut t), ["y"]);
    }

    #[test]
    fn a_deleted_file_is_let_go() {
        let dir = tempfile::tempdir().unwrap();
        let mut t = tailer(dir.path());
        let path = following(&mut t, dir.path());
        append(&path, true, &["unended"]);
        assert!(poll(&mut t).is_empty());
        std::fs::remove_file(&path).unwrap();
        let mut got = Vec::new();
        for _ in 0..GONE_POLLS {
            got.extend(poll(&mut t));
        }
        assert_eq!(got, ["unended"]);
        assert!(t.files.is_empty());

        write(&path, &["new"]);
        assert_eq!(poll(&mut t), ["new"]);
    }

    #[test]
    fn entries_are_handed_off_in_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let lines: Vec<String> = (0..2500).map(|i| i.to_string()).collect();
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        write(&dir.path().join("a.log"), &lines);
        let mut t = tailer(dir.path());
        let (tx, mut rx) = mpsc::channel(8);
        let mut out = Out::new(tx, Arc::default());
        t.poll(&mut out);
        out.hand_off();
        drop(out);
        let mut sizes = Vec::new();
        while let Some(entries) = rx.blocking_recv() {
            sizes.push(entries.len());
        }
        assert_eq!(sizes, [1024, 1024, 452]);
    }

    #[test]
    fn reading_stops_once_the_collector_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir.path().join("a.log"), &["x"; 1000]);
        let mut t = tailer(dir.path());
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        let mut out = Out::new(tx, Arc::default());
        t.finish(&mut out);
        assert_eq!(t.counters.snapshot().lines_read, 0);
    }

    #[test]
    fn pieces_idle_past_the_timeout_are_a_line() {
        let dir = tempfile::tempdir().unwrap();
        let mut t = tailer(dir.path());
        let path = following(&mut t, dir.path());
        append(&path, true, &["half"]);
        assert!(poll(&mut t).is_empty(), "waits for its F line");
        t.piece_idle = Duration::ZERO;
        assert_eq!(poll(&mut t), ["half"]);
        write(&path, &["next"]);
        assert_eq!(poll(&mut t), ["next"]);
    }

    #[test]
    fn lines_that_are_not_cri_lines_are_counted() {
        let dir = tempfile::tempdir().unwrap();
        let mut t = tailer(dir.path());
        let path = following(&mut t, dir.path());
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"not a line\n")
            .unwrap();
        write(&path, &["y"]);
        assert_eq!(poll(&mut t), ["y"]);
        let stats = t.counters.snapshot();
        assert_eq!((stats.lines_read, stats.cri_errors), (3, 1));
    }

    /// Rotated files removed while open: readable on Unix only.
    #[cfg(unix)]
    #[test]
    fn rotated_files_removed_unread_are_counted() {
        let dir = tempfile::tempdir().unwrap();
        let mut t = tailer(dir.path());
        let path = following(&mut t, dir.path());
        for (n, line) in ["y", "z", "w", "v"].into_iter().enumerate() {
            std::fs::rename(&path, log_files::rotated_path(&path, n as u64 + 1)).unwrap();
            if n >= 2 {
                std::fs::remove_file(log_files::rotated_path(&path, n as u64 - 1)).unwrap();
            }
            write(&path, &[line]);
        }
        assert_eq!(poll(&mut t), ["z", "w", "v"]);
        assert_eq!(t.counters.snapshot().rotated_lost, 1);
    }
}
