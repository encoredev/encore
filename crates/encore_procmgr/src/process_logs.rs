//! Process log files: each unit's stdout and stderr, written to a file in
//! [CRI format](encore_log_files::format_line), the only place process
//! output goes.
//!
//! Configured with [`SupervisorConfig::process_logs`](crate::SupervisorConfig::process_logs).
//! Every unit gets one file, `<dir>/<`[`log_files::file_name`]`>`, that both its
//! streams write to, interleaved in read order; restarts append to it, and so
//! do its lifecycle commands (`ExecStartPre`, `ExecStop`, …). A
//! reader tails the file at its own pace, so it never back-pressures a
//! process.
//!
//! - **Lines.** Each stream is split at `\n`; a `\r` before it is dropped. A
//!   line longer than [`MAX_LINE`] is written as `P` pieces of that size and an
//!   `F` rest. Bytes left without a newline when the stream ends are written
//!   as an `F` line, so a reader never holds them for a later line.
//! - **Writing.** File I/O runs on one writer thread per manager, never on an
//!   async worker. A pipe's pump splits each read into lines and queues them
//!   as one batch; the writer writes a batch in one `write` as soon as it
//!   takes it, so a reader sees a line right after its newline was read.
//!   Nothing is buffered across reads. The queue holds [`WRITE_QUEUE`]
//!   batches; when it is full the pump drops the batch, counts its lines, and
//!   keeps draining the pipe.
//! - **Rotation.** A unit's [`Writer`] rotates its file by size
//!   ([`ProcessLogs::max_bytes`]), keeping [`ProcessLogs::keep`] rotated
//!   files, numbered so a reader sees whether it missed one.
//! - **Errors.** A failed open or write never stops a pipe from draining: the
//!   batch's lines are dropped and counted in
//!   [`StatusSnapshot::dropped_log_lines`](crate::StatusSnapshot::dropped_log_lines),
//!   the first failure in a row is logged, and the next read retries. A line
//!   torn by a failed write damages that line only, after a restart or in a
//!   later run too; see [`Writer`].
//! - **Lifetime.** File pumps drain until EOF, so an orphaned child's output
//!   still reaches its file.
//!   [`Manager::drain_logs`](crate::Manager::drain_logs) waits, bounded, for
//!   the pumps to end and the writer to write what they queued, so a reader
//!   finishing after it misses nothing written; lines left unwritten then are
//!   counted as dropped.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime};

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use encore_log_files::{self as log_files, Stream, Writer};

use crate::state::InstanceId;
use crate::unit::UnitName;

/// What separates a unit's name from an instance's id in the name an instance
/// of a unit whose instances overlap writes its process log file under (see
/// [`instance_log_name`]). Not a character a unit's name may hold: a
/// configuration with one is refused
/// ([`ManagerError::InvalidUnitName`](crate::ManagerError::InvalidUnitName)).
pub const INSTANCE_MARK: char = '#';

/// The name instance `instance` of `unit` writes its process log file under,
/// when the unit's instances overlap (it is not
/// [exclusive](crate::Unit::exclusive)): `<unit>#<instance>`, so that two
/// overlapping instances' output is not interleaved in one file. An exclusive
/// unit's instances all write the unit's own file.
pub fn instance_log_name(unit: &UnitName, instance: InstanceId) -> UnitName {
    UnitName::from(format!("{unit}{INSTANCE_MARK}{instance}"))
}

/// The longest line written whole; longer ones are split into `P` pieces.
pub const MAX_LINE: usize = 64 * 1024;

/// Read buffer size for an output pipe.
const OUTPUT_CHUNK: usize = 8192;

/// Batches queued for the writer thread before pumps drop them. A batch is one
/// read's lines: at most [`OUTPUT_CHUNK`] plus [`MAX_LINE`] bytes.
pub const WRITE_QUEUE: usize = 512;

/// Where and how process log files are written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessLogs {
    /// The directory of the files; created if missing.
    pub dir: PathBuf,
    /// The size a file is rotated at.
    pub max_bytes: u64,
    /// How many rotated files to keep beside the current one.
    pub keep: usize,
}

impl ProcessLogs {
    /// Files in `dir`, rotated at 10 MiB, keeping two rotated files.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        ProcessLogs {
            dir: dir.into(),
            max_bytes: 10 * 1024 * 1024,
            keep: 2,
        }
    }

    /// The path of `unit`'s current file.
    pub fn path(&self, unit: &UnitName) -> PathBuf {
        self.dir.join(log_files::file_name(unit.as_str()))
    }
}

/// The process log files of a manager, one per unit, their writer thread, and
/// their shared drop count. Owned by the actor.
pub(crate) struct LogFiles {
    config: ProcessLogs,
    files: Mutex<HashMap<UnitName, Weak<Mutex<Writer>>>>,
    queue: SyncSender<Job>,
    dropped: Arc<AtomicU64>,
    /// Lines queued and not yet written.
    queued: Arc<AtomicU64>,
    /// Pumps not yet at their pipe's end.
    pumps: Arc<watch::Sender<usize>>,
}

impl LogFiles {
    /// Starts the writer thread. It ends once these files and every pump
    /// writing to them are gone.
    pub(crate) fn new(config: ProcessLogs) -> Self {
        let (queue, jobs) = mpsc::sync_channel(WRITE_QUEUE);
        let files = Self::with_queue(config, queue);
        let queued = files.queued.clone();
        let dropped = files.dropped.clone();
        std::thread::Builder::new()
            .name("process-logs".into())
            .spawn(move || write_batches(jobs, &queued, &dropped))
            .expect("spawn the process log writer thread");
        files
    }

    fn with_queue(config: ProcessLogs, queue: SyncSender<Job>) -> Self {
        LogFiles {
            config,
            files: Mutex::new(HashMap::new()),
            queue,
            dropped: Arc::new(AtomicU64::new(0)),
            queued: Arc::new(AtomicU64::new(0)),
            pumps: Arc::new(watch::channel(0).0),
        }
    }

    /// Drain `reader`, `stream` of a process, into `file` until EOF. The
    /// task ends at EOF.
    pub(crate) fn spawn_pump<R>(
        &self,
        reader: R,
        stream: Stream,
        file: LogFileHandle,
    ) -> JoinHandle<()>
    where
        R: AsyncRead + Unpin + Send + 'static,
    {
        self.pumps.send_modify(|n| *n += 1);
        let done = PumpDone(self.pumps.clone());
        tokio::spawn(async move {
            let _done = done;
            pump_to_file(reader, stream, file).await;
        })
    }

    /// Waits, up to `timeout`, for the pumps to end, then for the writer to
    /// write every batch queued; lines still unwritten count as dropped. See
    /// [`Manager::drain_logs`](crate::Manager::drain_logs).
    pub(crate) async fn drain(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let mut pumps = self.pumps.subscribe();
        let _ = tokio::time::timeout_at(deadline, pumps.wait_for(|n| *n == 0)).await;
        if !written(&self.queue, deadline).await {
            let unwritten = self.queued.load(Ordering::Relaxed);
            self.dropped.fetch_add(unwritten, Ordering::Relaxed);
        }
    }

    /// Lines dropped on write errors so far.
    pub(crate) fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// `unit`'s file, shared by every pump writing to it — both streams, an
    /// earlier incarnation's still draining, and lifecycle commands'. Opened
    /// by the writer thread.
    pub(crate) fn file(&self, unit: &UnitName) -> LogFileHandle {
        let file = self.log_file(unit);
        LogFileHandle {
            instance: None,
            path: self.config.path(unit),
            file,
            queue: self.queue.clone(),
            dropped: self.dropped.clone(),
            queued: self.queued.clone(),
        }
    }

    fn log_file(&self, unit: &UnitName) -> Arc<Mutex<Writer>> {
        let mut files = lock(&self.files);
        if let Some(file) = files.get(unit).and_then(Weak::upgrade) {
            return file;
        }
        files.retain(|_, file| file.strong_count() > 0);
        let file = Writer::new(
            self.config.path(unit),
            self.config.max_bytes,
            self.config.keep,
        );
        let file = Arc::new(Mutex::new(file));
        files.insert(unit.clone(), Arc::downgrade(&file));
        file
    }
}

/// A pump's way to `unit`'s file: the file and the writer thread's queue.
#[derive(Clone)]
pub(crate) struct LogFileHandle {
    pub(crate) instance: Option<Arc<str>>,
    path: PathBuf,
    file: Arc<Mutex<Writer>>,
    queue: SyncSender<Job>,
    dropped: Arc<AtomicU64>,
    queued: Arc<AtomicU64>,
}

/// One process's output on its way to its file: the pumps of its pipes.
pub(crate) struct Output {
    pumps: Vec<JoinHandle<()>>,
    queue: SyncSender<Job>,
}

impl Output {
    pub(crate) fn new(file: &LogFileHandle) -> Self {
        Output {
            pumps: Vec::new(),
            queue: file.queue.clone(),
        }
    }

    pub(crate) fn push(&mut self, pump: JoinHandle<()>) {
        self.pumps.push(pump);
    }

    /// Waits, up to `timeout`, for the pipes to end and what was read from
    /// them to be written. A pipe another process holds open runs out the
    /// timeout.
    pub(crate) async fn written(self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let ended = tokio::time::timeout_at(deadline, async {
            for pump in self.pumps {
                let _ = pump.await;
            }
        })
        .await;
        if ended.is_ok() {
            written(&self.queue, deadline).await;
        }
    }
}

/// Whether the writer has written every batch queued on `queue` so far by
/// `deadline`.
async fn written(queue: &SyncSender<Job>, deadline: Instant) -> bool {
    let (done, written) = oneshot::channel();
    let mut job = Job::Sync(done);
    loop {
        match queue.try_send(job) {
            Ok(()) => break,
            Err(TrySendError::Full(back)) if Instant::now() < deadline => {
                job = back;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Err(_) => return false,
        }
    }
    matches!(tokio::time::timeout_at(deadline, written).await, Ok(Ok(())))
}

/// Counts a pump out when its task ends, or is dropped.
struct PumpDone(Arc<watch::Sender<usize>>);

impl Drop for PumpDone {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n -= 1);
    }
}

/// What the writer thread is handed, in order.
enum Job {
    Write(Batch),
    /// Answered once every job before it is done.
    Sync(oneshot::Sender<()>),
}

/// One read's lines, for the writer thread.
struct Batch {
    instance: Option<Arc<str>>,
    file: Arc<Mutex<Writer>>,
    time: SystemTime,
    stream: Stream,
    /// The lines' contents, back to back.
    bytes: Vec<u8>,
    /// Each line's end in `bytes`, and whether it is a `P` piece.
    ends: Vec<(usize, bool)>,
}

impl Batch {
    fn push(&mut self, content: &[u8], partial: bool) {
        self.bytes.extend_from_slice(content);
        self.ends.push((self.bytes.len(), partial));
    }

    /// Write the lines in one write; the lines dropped on errors.
    fn write(&self) -> u64 {
        let mut file = lock(&self.file);
        let before = file.dropped();
        let mut start = 0;
        for &(end, partial) in &self.ends {
            file.tagged_line(
                self.time,
                self.stream,
                partial,
                &self.bytes[start..end],
                self.instance.as_deref(),
            );
            start = end;
        }
        file.flush();
        file.dropped() - before
    }
}

/// The writer thread: write each batch as it arrives, until every sender is
/// gone, counting its lines out of `queued`, and those dropped into
/// `dropped`.
fn write_batches(jobs: Receiver<Job>, queued: &AtomicU64, dropped: &AtomicU64) {
    while let Ok(job) = jobs.recv() {
        match job {
            Job::Write(batch) => {
                dropped.fetch_add(batch.write(), Ordering::Relaxed);
                queued.fetch_sub(batch.ends.len() as u64, Ordering::Relaxed);
            }
            Job::Sync(done) => {
                let _ = done.send(());
            }
        }
    }
}

/// Drain one of a child's output streams into its process log file until EOF.
/// Never waits on the writer thread.
pub(crate) async fn pump_to_file<R: AsyncRead + Unpin>(
    mut reader: R,
    stream: Stream,
    file: LogFileHandle,
) {
    let mut buf = vec![0; OUTPUT_CHUNK];
    let mut lines = Lines::default();
    let mut queue = Queue {
        file,
        stream,
        full: false,
    };
    loop {
        let n = match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break, // EOF; read errors end the stream too
            Ok(n) => n,
        };
        let mut batch = queue.batch();
        lines.push(&buf[..n], |content, partial| batch.push(content, partial));
        queue.send(batch);
    }
    let mut batch = queue.batch();
    lines.finish(|content, partial| batch.push(content, partial));
    queue.send(batch);
}

/// One pump's end of the writer thread's queue.
struct Queue {
    file: LogFileHandle,
    stream: Stream,
    /// The last batch was dropped; later drops are not logged.
    full: bool,
}

impl Queue {
    fn batch(&self) -> Batch {
        Batch {
            instance: self.file.instance.clone(),
            file: self.file.file.clone(),
            time: SystemTime::now(),
            stream: self.stream,
            bytes: Vec::new(),
            ends: Vec::new(),
        }
    }

    /// Queue `batch`, or drop and count its lines if the queue is full.
    fn send(&mut self, batch: Batch) {
        if batch.ends.is_empty() {
            return;
        }
        let lines = batch.ends.len() as u64;
        self.file.queued.fetch_add(lines, Ordering::Relaxed);
        match self.file.queue.try_send(Job::Write(batch)) {
            Ok(()) => self.full = false,
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                self.file.queued.fetch_sub(lines, Ordering::Relaxed);
                self.file.dropped.fetch_add(lines, Ordering::Relaxed);
                if !self.full {
                    let path = self.file.path.display();
                    tracing::warn!(path = %path, "process log writer behind; dropping lines");
                    self.full = true;
                }
            }
        }
    }
}

/// Splits a byte stream into CRI lines: `(content, partial)`.
#[derive(Default)]
struct Lines {
    /// The current line's bytes not yet emitted, at most [`MAX_LINE`].
    buf: Vec<u8>,
}

impl Lines {
    fn push(&mut self, mut chunk: &[u8], mut emit: impl FnMut(&[u8], bool)) {
        while let Some(newline) = chunk.iter().position(|&b| b == b'\n') {
            let line = if self.buf.is_empty() {
                &chunk[..newline]
            } else {
                self.buf.extend_from_slice(&chunk[..newline]);
                &self.buf[..]
            };
            let mut line = line.strip_suffix(b"\r").unwrap_or(line);
            while line.len() > MAX_LINE {
                emit(&line[..MAX_LINE], true);
                line = &line[MAX_LINE..];
            }
            emit(line, false);
            self.buf.clear();
            chunk = &chunk[newline + 1..];
        }
        while self.buf.len() + chunk.len() > MAX_LINE {
            let take = MAX_LINE - self.buf.len();
            if self.buf.is_empty() {
                emit(&chunk[..take], true);
            } else {
                self.buf.extend_from_slice(&chunk[..take]);
                emit(&self.buf, true);
                self.buf.clear();
            }
            chunk = &chunk[take..];
        }
        self.buf.extend_from_slice(chunk);
    }

    /// Emit what is left of an ended stream as a full line: the stream ended,
    /// so nothing follows it.
    fn finish(&mut self, mut emit: impl FnMut(&[u8], bool)) {
        if !self.buf.is_empty() {
            emit(&self.buf, false);
            self.buf.clear();
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(chunks: &[&[u8]]) -> Vec<(Vec<u8>, bool)> {
        let mut lines = Lines::default();
        let mut out = Vec::new();
        for chunk in chunks {
            lines.push(chunk, |c, p| out.push((c.to_vec(), p)));
        }
        lines.finish(|c, p| out.push((c.to_vec(), p)));
        out
    }

    fn full(s: &[u8]) -> (Vec<u8>, bool) {
        (s.to_vec(), false)
    }

    #[test]
    fn splits_lines_across_chunks() {
        assert_eq!(
            split(&[b"a\nb", b"c\r\n\nd\re\n"]),
            vec![full(b"a"), full(b"bc"), full(b""), full(b"d\re")]
        );
    }

    #[test]
    fn trailing_fragment_is_full() {
        // The stream ended, so its rest is a complete record; a `P` would be
        // joined with the next incarnation's first line.
        assert_eq!(split(&[b"a\nrest"]), vec![full(b"a"), full(b"rest")]);
        assert_eq!(split(&[b""]), vec![]);
        let mut long = vec![b'x'; MAX_LINE + 3];
        assert_eq!(
            split(&[&long]),
            vec![(vec![b'x'; MAX_LINE], true), full(b"xxx")]
        );
        long.truncate(MAX_LINE);
        assert_eq!(split(&[&long]), vec![full(&long)]);
    }

    #[test]
    fn long_lines_are_split_into_pieces() {
        let long = vec![b'x'; MAX_LINE * 2 + 5];
        let mut input = long.clone();
        input.push(b'\n');
        let expected = vec![
            (vec![b'x'; MAX_LINE], true),
            (vec![b'x'; MAX_LINE], true),
            full(b"xxxxx"),
        ];
        // In one chunk, and byte by byte across many.
        assert_eq!(split(&[&input]), expected);
        let bytes: Vec<&[u8]> = input.chunks(1000).collect();
        assert_eq!(split(&bytes), expected);
    }

    #[test]
    fn a_line_of_exactly_max_is_full() {
        let mut input = vec![b'x'; MAX_LINE];
        input.push(b'\n');
        assert_eq!(split(&[&input]), vec![(vec![b'x'; MAX_LINE], false)]);
        let halves: Vec<&[u8]> = input.chunks(MAX_LINE / 2).collect();
        assert_eq!(split(&halves), vec![(vec![b'x'; MAX_LINE], false)]);
    }

    #[test]
    fn units_share_one_file_per_name() {
        let dir = tempfile::tempdir().unwrap();
        let files = LogFiles::new(ProcessLogs::new(dir.path()));
        let a = files.file(&UnitName::new("svc"));
        let b = files.file(&UnitName::new("svc"));
        assert!(Arc::ptr_eq(&a.file, &b.file));
        drop((a, b));
        let c = files.file(&UnitName::new("other"));
        assert_eq!(lock(&files.files).len(), 1);
        drop(c);
    }

    #[tokio::test]
    async fn a_full_queue_drops_lines_without_waiting() {
        let dir = tempfile::tempdir().unwrap();
        // A writer that never takes a batch: one fits, the rest are dropped.
        let (queue, _batches) = mpsc::sync_channel(1);
        let files = LogFiles::with_queue(ProcessLogs::new(dir.path()), queue);
        let input: Vec<u8> = (0..3000)
            .flat_map(|i| format!("line-{i:04}\n").into_bytes())
            .collect();
        let queued = input[..OUTPUT_CHUNK]
            .iter()
            .filter(|&&b| b == b'\n')
            .count() as u64;

        let pump = pump_to_file(
            &input[..],
            Stream::Stdout,
            files.file(&UnitName::new("svc")),
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), pump)
            .await
            .expect("the pump should not wait for the writer");
        assert_eq!(files.dropped(), 3000 - queued);
    }
}
