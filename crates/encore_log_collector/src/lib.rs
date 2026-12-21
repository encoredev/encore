//! The log collector: every app log leaves through it.
//!
//! It reads the process log files, in [CRI format](encore_log_files::format_line), of a
//! directory, takes records directly from components in its own process, and
//! hands both, as [`Entry`]s, to its [`Sink`]s. A supervisor runs it with a
//! [`ConsoleSink`] reprinting records on the container's output and an
//! [`OtlpSink`] per telemetry destination; the daemon with its own sink.
//!
//! ```text
//! <dir>/<unit>.log ─ poll ─▶ CRI lines ─▶ P/F joined ─▶ records ─┐
//! InProcessTx ─ try_send ─▶ queue ─────────────────────────────────┴─▶ batches ─▶ queue per sink ─▶ Sink
//! ```
//!
//! - **Files.** Every [poll interval](LogCollectorConfig::poll_interval) the
//!   directory is listed, and each file named by
//!   [`file_name`](encore_log_files::file_name) is followed by a
//!   [`Follower`](encore_log_files::Follower), its name mapped back to its
//!   unit. Files present at the first listing start at the
//!   [`StartPosition`]; later ones at their start. A file whose path stays
//!   missing while its handle is at its end is closed after a few polls, so
//!   a deleted file's space is freed.
//!   A file has a read budget per poll; while one has more, polls follow
//!   at once.
//! - **Rotation.** When the path names another file than the handle's (or
//!   the file shrank), the handle's file is read to its end, then the files
//!   rotated after it, in [rotation order](encore_log_files::rotated_files),
//!   each found by its id, then the new file from its start. Each run of
//!   rotated files removed before they were read counts once in
//!   [`rotated_lost`](Stats::rotated_lost). Rotated files are read only to
//!   finish a handle already open.
//! - **Lines.** Each line is [`parse_line`](encore_log_files::parse_line)d;
//!   a line that is not one is counted and skipped. A stream's `P` pieces are
//!   joined with the `F` line ending them, up to
//!   [`max_line`](LogCollectorConfig::max_line) bytes a record; pieces no `F`
//!   line ended are emitted when the file is closed, at shutdown or once
//!   it is gone, or after 5 s with no more of them read. Pieces are joined
//!   per stream, not per writer: the writers sharing a file (a process, its
//!   restarts, its lifecycle commands) are not told apart, so another's line
//!   on the same stream between a `P` piece and its `F` line is glued to the
//!   pieces.
//! - **Records.** Each line is [parsed](encore_telemetry::log_format::parse) and
//!   labeled with its unit as `service`. A record keeps its own time; one
//!   without takes the CRI read time. Records are never sampled.
//! - **Console.** The console sink prints a record in its encoder. A line
//!   that is not a JSON object prints as its message, without a level.
//! - **In process.** [`InProcessTx::send`] queues a record without waiting;
//!   a full queue drops and counts it. A bounded round of them is taken
//!   between two polls, so neither starves the other. Such records are printed on stderr,
//!   where the console writer prints, and keep the service they carry.
//! - **Sinks.** Records go out in batches of up to
//!   [`batch_records`](LogCollectorConfig::batch_records), at least every
//!   poll. Each sink has its own task and bounded queue: a full queue drops
//!   the batch for that sink and counts its records, so a slow sink holds up
//!   neither reading nor its siblings. An OTLP sink hands its records to an
//!   [`Exporter`](encore_telemetry::otlp::export::Exporter), which batches, retries
//!   failed exports, and drops what still fails, counted as the sink's.
//! - **Sync.** [`Syncer::sync`] reads every file to its end now and waits
//!   for the sinks to write and flush what it read, so a caller can order
//!   its own output after a process's last lines. [`Syncer::read`] waits
//!   for the reading only, enough to order in-process records after them.
//! - **Shutdown.** [`LogCollectorHandle::shutdown`], once the processes have
//!   stopped, takes the queued in-process records, reads every file up to
//!   its length then, and waits for the sinks to write and flush, all within
//!   a deadline. Files are read off the async workers and handed over in
//!   bounded chunks; reading stops once the deadline passes, and the lines
//!   left are counted in [`unread_lines`](Stats::unread_lines).
//!   [`LogCollectorHandle::drain`] splits one budget between waiting for the
//!   processes' output to reach the files and the shutdown;
//!   [`Drained::losses`] names what was lost.

mod config;
mod entry;
mod join;
mod sink;
mod stats;
mod tail;

pub use config::{
    ConfigError, LogCollectorConfig, NamedDestination, StartPosition, destinations_from_proto,
};
pub use entry::Entry;
pub use sink::{ConsoleSink, OtlpSink, Sink, log_record};
pub use stats::{Drained, SinkStats, Stats};

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use encore_telemetry::log_format::{Encoder, Record};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::sink::SinkTx;
use crate::stats::{Counters, add};
use crate::tail::{Out, Tailer};

/// In-process records taken between two reads of the files.
const IN_PROCESS_ROUND: usize = 1024;

/// Chunks of read entries queued for the collector's task.
const HANDOFF_QUEUE: usize = 4;

/// Sync requests queued for the collector's task.
const SYNC_QUEUE: usize = 16;

/// How long a shutdown past its deadline may take counting the lines it
/// left unread.
pub const UNREAD_COUNT: Duration = Duration::from_secs(1);

/// A sync request: answered with a barrier per sink.
type SyncReply = oneshot::Sender<Vec<oneshot::Receiver<()>>>;

/// Runs a log collector.
pub struct LogCollector;

impl LogCollector {
    /// Start collecting `config.dir` into a console sink in
    /// `config.encoder` (none when off), an [`OtlpSink`] per destination,
    /// then `sinks`. Must be called within a Tokio runtime.
    pub fn spawn(
        config: LogCollectorConfig,
        sinks: Vec<Box<dyn Sink>>,
    ) -> (LogCollectorHandle, InProcessTx) {
        let mut all: Vec<Box<dyn Sink>> = Vec::new();
        if config.encoder != Encoder::Off {
            all.push(Box::new(ConsoleSink::stdio(config.encoder.clone())));
        }
        for (name, destination) in &config.destinations {
            let sink = OtlpSink::new(format!("otlp:{name}"), destination.clone(), config.export())
                .with_resource(config.resource.clone());
            all.push(Box::new(sink));
        }
        all.extend(sinks);

        let mut txs = Vec::new();
        let mut workers = Vec::new();
        let mut sink_counters = Vec::new();
        for sink in all {
            let (tx, counter, task) = sink::spawn(sink, config.sink_queue, config.flush_interval);
            txs.push(tx);
            sink_counters.push(counter);
            workers.push(task);
        }
        let counters = Arc::new(Counters {
            sinks: sink_counters,
            ..Default::default()
        });

        let (records_tx, records_rx) = mpsc::channel(config.in_process_queue.max(1));
        let (sync_tx, sync_rx) = mpsc::channel(SYNC_QUEUE);
        let (stop_tx, stop_rx) = oneshot::channel();
        let tailer = Tailer::new(
            config.dir.clone(),
            config.start,
            config.max_line,
            counters.clone(),
        );
        let abandon = Arc::new(AtomicBool::new(false));
        let reader = Reader {
            sinks: txs,
            pending: Vec::new(),
            batch_records: config.batch_records.max(1),
            counters: counters.clone(),
            abandon: abandon.clone(),
            workers: config.workers.clone(),
        };
        let reader =
            tokio::spawn(reader.run(tailer, records_rx, sync_rx, config.poll_interval, stop_rx));

        let handle = LogCollectorHandle {
            stop: Some(stop_tx),
            sync: sync_tx,
            reader,
            workers,
            counters: counters.clone(),
            abandon,
        };
        let tx = InProcessTx {
            tx: records_tx,
            counters,
        };
        (handle, tx)
    }
}

/// A running collector. Dropping it stops the collector as
/// [`shutdown`](Self::shutdown) does, without a deadline or waiting.
pub struct LogCollectorHandle {
    stop: Option<oneshot::Sender<()>>,
    sync: mpsc::Sender<SyncReply>,
    reader: JoinHandle<()>,
    workers: Vec<JoinHandle<()>>,
    counters: Arc<Counters>,
    abandon: Arc<AtomicBool>,
}

impl LogCollectorHandle {
    pub fn stats(&self) -> Stats {
        self.counters.snapshot()
    }

    pub fn syncer(&self) -> Syncer {
        Syncer {
            tx: self.sync.clone(),
        }
    }

    /// Take the queued in-process records, read every file up to its length
    /// now, and wait for the sinks to write and flush everything. What is
    /// not done within `deadline` is abandoned, reads included: the lines
    /// left in the files are counted in [`Stats::unread_lines`], for up to
    /// [`UNREAD_COUNT`] more. Later in-process records are dropped.
    pub async fn shutdown(mut self, deadline: Duration) -> Stats {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        let done = async {
            let _ = (&mut self.reader).await;
            for worker in &mut self.workers {
                let _ = worker.await;
            }
        };
        if tokio::time::timeout(deadline, done).await.is_err() {
            tracing::warn!(?deadline, "log collector did not drain in time");
            self.abandon.store(true, Ordering::Relaxed);
            for worker in &self.workers {
                worker.abort();
            }
            // A sink may have timed out after we already joined the reader.
            if !self.reader.is_finished()
                && tokio::time::timeout(UNREAD_COUNT, &mut self.reader)
                    .await
                    .is_err()
            {
                self.reader.abort();
            }
        }
        self.stats()
    }

    /// Shut down once the processes writing the files have stopped, within
    /// `budget`. `drain`, given half of it, waits for their output to be in
    /// the files and returns the lines lost writing them; the collector then
    /// [`shutdown`](Self::shutdown)s in what is left, at least the other
    /// half.
    pub async fn drain<F>(self, budget: Duration, drain: impl FnOnce(Duration) -> F) -> Drained
    where
        F: Future<Output = u64>,
    {
        let start = tokio::time::Instant::now();
        let share = budget / 2;
        let process_lines = drain(share).await;
        let left = budget.saturating_sub(start.elapsed()).max(budget - share);
        let stats = self.shutdown(left).await;
        Drained {
            stats,
            process_lines,
        }
    }
}

/// Waits for the collector to catch up with the files. Cloneable.
#[derive(Clone)]
pub struct Syncer {
    tx: mpsc::Sender<SyncReply>,
}

impl Syncer {
    /// Read every file to its end now, and wait for the sinks to write and
    /// flush what was read. A sink whose queue is full is not waited for.
    /// Returns at once once the collector stopped.
    pub async fn sync(&self) {
        let (reply, rx) = oneshot::channel();
        if self.tx.send(reply).await.is_err() {
            return;
        }
        let Ok(barriers) = rx.await else {
            return;
        };
        for barrier in barriers {
            let _ = barrier.await;
        }
    }

    /// Read every file to its end now. Returns once what was read is queued
    /// for the sinks, ahead of the in-process records sent after, without
    /// waiting for the sinks. Returns at once once the collector stopped.
    pub async fn read(&self) {
        let (reply, rx) = oneshot::channel();
        if self.tx.send(reply).await.is_err() {
            return;
        }
        let _ = rx.await;
    }
}

/// Hands records to the collector from its own process. Cloneable.
#[derive(Clone)]
pub struct InProcessTx {
    tx: mpsc::Sender<Record>,
    counters: Arc<Counters>,
}

impl InProcessTx {
    /// Queue `record` without waiting. `false` when it was dropped: the queue
    /// is full or the collector stopped.
    pub fn send(&self, record: Record) -> bool {
        let sent = self.tx.try_send(record).is_ok();
        if !sent {
            add(&self.counters.in_process_dropped, 1);
        }
        sent
    }
}

/// The collector's task: reads, and batches for the sinks.
struct Reader {
    sinks: Vec<SinkTx>,
    pending: Vec<Entry>,
    batch_records: usize,
    counters: Arc<Counters>,
    /// Set when shutdown's deadline passed: reading stops.
    abandon: Arc<AtomicBool>,
    /// [`LogCollectorConfig::workers`].
    workers: std::collections::HashMap<String, (String, String)>,
}

impl Reader {
    async fn run(
        mut self,
        tailer: Tailer,
        mut records: mpsc::Receiver<Record>,
        mut syncs: mpsc::Receiver<SyncReply>,
        poll_interval: Duration,
        mut stop: oneshot::Receiver<()>,
    ) {
        let mut tailer = Some(tailer);
        let mut ticker = tokio::time::interval(poll_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // A file had more than a poll reads.
        let mut more = false;
        loop {
            let (poll, sync) =
                match next_input(&mut stop, &mut syncs, &mut ticker, more, &mut records).await {
                    Input::Stop => break,
                    Input::Sync(reply) => (true, Some(reply)),
                    Input::Poll => (true, None),
                    Input::Record(record) => {
                        self.push(Entry::in_process(record, SystemTime::now()));
                        (false, None)
                    }
                };
            // A round of in-process records at most, so files are read in
            // between.
            for _ in 1..IN_PROCESS_ROUND {
                match records.try_recv() {
                    Ok(record) => self.push(Entry::in_process(record, SystemTime::now())),
                    Err(_) => break,
                }
            }
            if poll {
                more = false;
                // A sync reads until no file has more.
                loop {
                    if let Some(t) = tailer.take()
                        && let Some((t, m)) = self.read(t, |t, out| t.poll(out)).await
                    {
                        tailer = Some(t);
                        more = m;
                    }
                    if sync.is_none() || !more {
                        break;
                    }
                }
                self.dispatch();
            }
            if let Some(reply) = sync {
                let _ = reply.send(self.sinks.iter().filter_map(SinkTx::barrier).collect());
            }
        }

        records.close();
        while let Ok(record) = records.try_recv() {
            self.push(Entry::in_process(record, SystemTime::now()));
        }
        if let Some(t) = tailer {
            self.read(t, |t, out| t.finish(out)).await;
        }
        self.dispatch();
        // Dropping `self` closes the sinks' queues.
    }

    /// Run `f` on the tailer off the async workers, taking what it reads
    /// as it reads. `None` when it panicked.
    async fn read<R: Send + 'static>(
        &mut self,
        mut tailer: Tailer,
        f: impl FnOnce(&mut Tailer, &mut Out) -> R + Send + 'static,
    ) -> Option<(Tailer, R)> {
        let (tx, mut rx) = mpsc::channel(HANDOFF_QUEUE);
        let abandon = self.abandon.clone();
        let task = tokio::task::spawn_blocking(move || {
            let mut out = Out::new(tx, abandon);
            let r = f(&mut tailer, &mut out);
            out.hand_off();
            (tailer, r)
        });
        while let Some(entries) = rx.recv().await {
            for mut entry in entries {
                self.label_worker(&mut entry);
                self.push(entry);
            }
        }
        match task.await {
            Ok(read) => Some(read),
            Err(err) => {
                tracing::error!(%err, "reading process log files failed; stopped reading");
                None
            }
        }
    }

    /// Labels a record a Worker's unit printed with its service, and the
    /// Worker's name as `encore.worker.name`.
    fn label_worker(&self, entry: &mut Entry) {
        let Some(unit) = entry.record.service.as_deref() else {
            return;
        };
        let Some((service, worker)) = self.workers.get(unit) else {
            return;
        };
        entry.record.service = Some(service.clone());
        entry.record.attrs.insert(
            encore_telemetry::semconv::attr::ENCORE_WORKER_NAME.to_string(),
            worker.clone().into(),
        );
    }

    /// Queue `entry`, sending a full batch.
    fn push(&mut self, entry: Entry) {
        self.pending.push(entry);
        if self.pending.len() >= self.batch_records {
            self.dispatch();
        }
    }

    /// Send what is pending to every sink.
    fn dispatch(&mut self) {
        for chunk in self.pending.chunks(self.batch_records) {
            let batch: Arc<[Entry]> = chunk.into();
            add(&self.counters.records, batch.len() as u64);
            for sink in &self.sinks {
                sink.send(&batch);
            }
        }
        self.pending.clear();
    }
}

/// Ready file polls take precedence over queued in-process records.
enum Input {
    Stop,
    Sync(SyncReply),
    Poll,
    Record(Record),
}

async fn next_input(
    stop: &mut oneshot::Receiver<()>,
    syncs: &mut mpsc::Receiver<SyncReply>,
    ticker: &mut tokio::time::Interval,
    more: bool,
    records: &mut mpsc::Receiver<Record>,
) -> Input {
    tokio::select! {
        biased;
        _ = stop => Input::Stop,
        Some(reply) = syncs.recv() => Input::Sync(reply),
        _ = ticker.tick(), if !more => Input::Poll,
        _ = std::future::ready(()), if more => Input::Poll,
        Some(record) = records.recv() => Input::Record(record),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn in_process_records_do_not_starve_files() {
        let (_stop_tx, mut stop) = oneshot::channel();
        let (_sync_tx, mut syncs) = mpsc::channel(1);
        let (tx, mut records) = mpsc::channel(1);
        tx.send(Record::default()).await.unwrap();
        // An overdue tick and a queued record are both ready before selection.
        let mut ticker = tokio::time::interval_at(
            tokio::time::Instant::now() - Duration::from_secs(1),
            Duration::from_secs(10),
        );

        let input = next_input(&mut stop, &mut syncs, &mut ticker, false, &mut records).await;
        assert!(matches!(input, Input::Poll));
        assert_eq!(records.len(), 1);

        // Files with more than one read budget also precede queued records,
        // even when the next scheduled tick is not due yet.
        let input = next_input(&mut stop, &mut syncs, &mut ticker, true, &mut records).await;
        assert!(matches!(input, Input::Poll));
        assert_eq!(records.len(), 1);

        let input = next_input(&mut stop, &mut syncs, &mut ticker, false, &mut records).await;
        assert!(matches!(input, Input::Record(_)));
        assert_eq!(records.len(), 0);
    }
}
