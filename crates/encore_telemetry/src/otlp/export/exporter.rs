//! Delivery to one destination: its queue, batching and retries.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::sync::{Notify, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::{Batch, Destination, ExportError, ExportLoss, OtlpBatch};

/// How an [`Exporter`] queues, batches and retries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportConfig {
    /// Items queued; a batch that does not fit is dropped. A batch reaching
    /// an empty queue always fits.
    pub queue_items: usize,
    /// Items per export. Queued batches are merged up to it; a larger one is
    /// exported whole.
    pub batch_items: usize,
    /// How long the oldest queued batch waits for more.
    pub flush_interval: Duration,
    /// How long one attempt may take.
    pub timeout: Duration,
    /// Attempts after the first, for retryable failures.
    pub retries: u32,
    /// The first retry's delay, doubling for each next one.
    pub initial_backoff: Duration,
    /// The longest delay before a retry, including one the destination asks
    /// for.
    pub max_backoff: Duration,
    /// How long a batch may take from being sent to being delivered,
    /// queueing and retries included; what is undelivered then is dropped.
    /// None: no limit.
    pub deadline: Option<Duration>,
}

impl Default for ExportConfig {
    fn default() -> Self {
        ExportConfig {
            queue_items: 32 * 1024,
            batch_items: 512,
            flush_interval: Duration::from_secs(1),
            timeout: Duration::from_secs(10),
            retries: 3,
            initial_backoff: Duration::from_millis(500),
            max_backoff: Duration::from_secs(5),
            deadline: None,
        }
    }
}

/// What exporters did, counted as it happens. One may be shared by several
/// exporters.
#[derive(Debug, Default)]
pub struct ExportCounters {
    batches: AtomicU64,
    items: AtomicU64,
    retries: AtomicU64,
    failures: AtomicU64,
    queue_full: AtomicU64,
    dropped: AtomicU64,
    downstream_rejected_spans: AtomicU64,
    downstream_rejected_log_records: AtomicU64,
    downstream_rejected_data_points: AtomicU64,
}

/// A snapshot of [`ExportCounters`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExportStats {
    /// Exports delivered.
    pub batches: u64,
    /// Items delivered.
    pub items: u64,
    /// Attempts after a retryable failure.
    pub retries: u64,
    /// Exports given up on, after retries or at a final failure.
    pub failures: u64,
    /// Batches dropped for a full queue.
    pub queue_full: u64,
    /// Items dropped, for a full queue or a failure.
    pub dropped: u64,
    /// Spans rejected by downstream receivers; included in `dropped`.
    pub downstream_rejected_spans: u64,
    /// Log records rejected by downstream receivers; included in `dropped`.
    pub downstream_rejected_log_records: u64,
    /// Metric data points rejected by downstream receivers; included in `dropped`.
    pub downstream_rejected_data_points: u64,
}

impl ExportCounters {
    pub fn snapshot(&self) -> ExportStats {
        let get = |c: &AtomicU64| c.load(Ordering::Relaxed);
        ExportStats {
            batches: get(&self.batches),
            items: get(&self.items),
            retries: get(&self.retries),
            failures: get(&self.failures),
            queue_full: get(&self.queue_full),
            dropped: get(&self.dropped),
            downstream_rejected_spans: get(&self.downstream_rejected_spans),
            downstream_rejected_log_records: get(&self.downstream_rejected_log_records),
            downstream_rejected_data_points: get(&self.downstream_rejected_data_points),
        }
    }
}

fn add(counter: &AtomicU64, n: u64) {
    counter.fetch_add(n, Ordering::Relaxed);
}

/// Why the remaining items of a batch were discarded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchDropReason {
    QueueFull,
    QueueClosed,
    Failed,
    Cancelled,
}

/// A terminal loss, excluding failures for items that will be retried.
pub enum ExportDrop<'a, B> {
    Batch {
        reason: BatchDropReason,
        batch: &'a B,
    },
    /// Items already removed from `batch`, reported separately from its remainder.
    Downstream { batch: &'a B, loss: ExportLoss },
}

type DropNotify<B> = dyn Fn(ExportDrop<'_, B>) + Send + Sync;

enum Reporting<B> {
    Counted {
        name: String,
        counters: Arc<ExportCounters>,
        failures: AtomicU64,
    },
    Uncounted(Box<DropNotify<B>>),
}

/// Delivers batches to one destination from its own task; see the
/// [module docs](super). Dropping it exports what is queued in the
/// background, as [`finish`](Self::finish) does without waiting.
pub struct Exporter<B: Batch = OtlpBatch> {
    shared: Arc<Shared<B>>,
    task: Option<JoinHandle<()>>,
    abort_on_drop: bool,
    completed: watch::Receiver<()>,
}

/// Independent cancellation and destruction observation for an owned worker.
/// Holding this control does not retain the destination after worker completion.
pub struct ExportControl<B: Batch = OtlpBatch> {
    shared: Arc<Shared<B>>,
    abort: tokio::task::AbortHandle,
    completed: watch::Receiver<()>,
}
impl<B: Batch> ExportControl<B> {
    pub fn is_completed(&self) -> bool {
        self.completed.has_changed().is_err()
    }
    /// Whether destination polling unwound. Explicit abort is not a failure.
    pub fn is_failed(&self) -> bool {
        self.shared.worker_failed.load(Ordering::Relaxed)
    }
    pub fn close(&self) {
        self.shared.lock().closed = true;
        self.shared.wake.notify_one();
        self.shared.room.notify_waiters();
    }
    pub fn abort(&self) {
        self.shared.discard_queue();
        self.shared.wake.notify_one();
        self.shared.room.notify_waiters();
        self.abort.abort();
    }
    pub fn completion(&self) -> impl std::future::Future<Output = ()> + Send + 'static + use<B> {
        let mut completed = self.completed.clone();
        async move {
            let _ = completed.changed().await;
        }
    }
}

// Fields drop in order: completion closes after task-owned batches and destination.
struct Worker<B: Batch> {
    shared: Arc<Shared<B>>,
    destination: Arc<dyn Destination<B>>,
    _completed: watch::Sender<()>,
}

impl<B: Batch> Drop for Worker<B> {
    fn drop(&mut self) {
        self.shared
            .worker_failed
            .store(std::thread::panicking(), Ordering::Relaxed);
        self.shared.discard_queue();
        self.shared.room.notify_waiters();
    }
}

struct Shared<B> {
    config: ExportConfig,
    queue: Mutex<Queue<B>>,
    /// Something was queued, or the queue closed.
    wake: Notify,
    /// Items left the queue, or the queue closed.
    room: Notify,
    reporting: Reporting<B>,
    worker_failed: AtomicBool,
}

struct Queue<B> {
    entries: VecDeque<Entry<B>>,
    /// Items in `entries`.
    items: usize,
    closed: bool,
    /// The last batch sent was dropped.
    dropping: bool,
}

enum Entry<B> {
    Batch {
        batch: B,
        queued: Instant,
    },
    /// Answered once everything queued before it is exported or dropped.
    Flush(oneshot::Sender<()>),
}

impl<B: Batch> Exporter<B> {
    /// Start exporting to `destination`, counting into `counters`. Must be
    /// called within a Tokio runtime.
    pub fn spawn(
        destination: Arc<dyn Destination<B>>,
        config: ExportConfig,
        counters: Arc<ExportCounters>,
    ) -> Self {
        let reporting = Reporting::Counted {
            name: destination.name().to_owned(),
            counters,
            failures: AtomicU64::new(0),
        };
        Self::spawn_inner(destination, config, reporting)
    }

    /// Export without counters or exporter logs. `on_drop` runs synchronously
    /// on the sender, worker, or cancelling thread; it must not block or panic.
    pub fn spawn_uncounted(
        destination: Arc<dyn Destination<B>>,
        config: ExportConfig,
        on_drop: impl Fn(ExportDrop<'_, B>) + Send + Sync + 'static,
    ) -> Self {
        Self::spawn_inner(destination, config, Reporting::Uncounted(Box::new(on_drop)))
    }

    fn spawn_inner(
        destination: Arc<dyn Destination<B>>,
        config: ExportConfig,
        reporting: Reporting<B>,
    ) -> Self {
        let shared = Arc::new(Shared {
            config: ExportConfig {
                batch_items: config.batch_items.max(1),
                ..config
            },
            queue: Mutex::new(Queue {
                entries: VecDeque::new(),
                items: 0,
                closed: false,
                dropping: false,
            }),
            wake: Notify::new(),
            room: Notify::new(),
            reporting,
            worker_failed: AtomicBool::new(false),
        });
        let (done, completed) = watch::channel(());
        // Capture ownership before spawning, including when the task is never polled.
        let worker = Worker {
            shared: shared.clone(),
            destination,
            _completed: done,
        };
        let task = tokio::spawn(run(worker));
        Exporter {
            shared,
            task: Some(task),
            abort_on_drop: false,
            completed,
        }
    }

    /// Controls this worker independently of the sender's lifetime.
    pub fn control(&self) -> ExportControl<B> {
        ExportControl {
            shared: self.shared.clone(),
            abort: self.task.as_ref().expect("worker owned").abort_handle(),
            completed: self.completed.clone(),
        }
    }

    /// Queue `batch` without waiting. `false` when it was dropped: the queue
    /// is full, or the exporter is finishing.
    pub fn send(&self, batch: B) -> bool {
        let n = batch.len();
        if n == 0 {
            return true;
        }
        let shared = &self.shared;
        let queue = shared.lock();
        if queue.closed || !shared.fits(&queue, n) {
            shared.refuse(queue, &batch, n);
            return false;
        }
        shared.push(queue, batch, n);
        true
    }

    /// Queue `batch`, waiting while the queue has no room for it. `false`
    /// when it was dropped: the exporter is finishing. Dropping the future
    /// before enqueueing reports cancellation to an uncounted exporter's callback.
    pub fn send_wait(&self, batch: B) -> impl std::future::Future<Output = bool> + '_ {
        let shared = &self.shared;
        let mut pending = PendingSend {
            shared,
            batch: Some(batch),
        };
        async move {
            let n = pending.batch.as_ref().expect("pending batch").len();
            if n == 0 {
                pending.batch.take();
                return true;
            }
            loop {
                let room = shared.room.notified();
                tokio::pin!(room);
                room.as_mut().enable();
                {
                    let queue = shared.lock();
                    if queue.closed {
                        shared.refuse(queue, &pending.batch.take().expect("pending batch"), n);
                        return false;
                    }
                    if shared.fits(&queue, n) {
                        shared.push(queue, pending.batch.take().expect("pending batch"), n);
                        return true;
                    }
                }
                room.await;
            }
        }
    }

    /// Export what is queued now, without waiting for more, and wait until
    /// it is delivered or dropped.
    pub async fn flush(&self) {
        let (tx, rx) = oneshot::channel();
        {
            let mut queue = self.shared.lock();
            if queue.closed {
                return;
            }
            queue.entries.push_back(Entry::Flush(tx));
        }
        self.shared.wake.notify_one();
        let _ = rx.await;
    }

    /// The shared counter snapshot, or zeroes for an uncounted exporter.
    pub fn stats(&self) -> ExportStats {
        match &self.shared.reporting {
            Reporting::Counted { counters, .. } => counters.snapshot(),
            Reporting::Uncounted(_) => ExportStats::default(),
        }
    }

    /// Waits until the task's exports, batches and destination have been dropped.
    /// Independent of this owner; cancellation of the wait does not cancel the task.
    pub fn completion(&self) -> impl std::future::Future<Output = ()> + Send + 'static + use<B> {
        let mut completed = self.completed.clone();
        async move {
            let _ = completed.changed().await;
        }
    }

    /// Export everything queued, then stop. Later sends are dropped.
    /// Cancelling this wait aborts the exporter task and discards queued batches.
    pub fn finish(mut self) -> impl std::future::Future<Output = ()> {
        self.abort_on_drop = true;
        async move {
            self.close();
            if let Some(task) = self.task.as_mut() {
                let _ = task.await;
            }
            self.task.take();
        }
    }

    /// Abort active exports and discard queued batches. Task cancellation is asynchronous.
    pub fn abort(&self) {
        self.shared.discard_queue();
        self.shared.wake.notify_one();
        self.shared.room.notify_waiters();
        if let Some(task) = &self.task {
            task.abort();
        }
    }

    fn close(&self) {
        self.shared.lock().closed = true;
        self.shared.wake.notify_one();
        self.shared.room.notify_waiters();
    }
}

impl<B: Batch> Drop for Exporter<B> {
    fn drop(&mut self) {
        if self.abort_on_drop {
            self.abort();
        } else {
            self.close();
        }
    }
}

struct PendingSend<'a, B: Batch> {
    shared: &'a Shared<B>,
    batch: Option<B>,
}

impl<B: Batch> Drop for PendingSend<'_, B> {
    fn drop(&mut self) {
        if let Some(batch) = &self.batch {
            // Counted callers still own cancellation of their send_wait futures.
            self.shared.notify_batch(BatchDropReason::Cancelled, batch);
        }
    }
}

impl<B: Batch> Shared<B> {
    fn counters(&self, batch: &B) -> Option<Arc<ExportCounters>> {
        match &self.reporting {
            Reporting::Counted { counters, .. } => {
                Some(batch.counters().unwrap_or_else(|| counters.clone()))
            }
            Reporting::Uncounted(_) => None,
        }
    }

    fn notify_batch(&self, reason: BatchDropReason, batch: &B) {
        let Reporting::Uncounted(notify) = &self.reporting else {
            return;
        };
        if !batch.is_empty() {
            notify(ExportDrop::Batch { reason, batch });
        }
    }

    fn discard_queue(&self) {
        let entries = {
            let mut queue = self.lock();
            queue.closed = true;
            queue.items = 0;
            std::mem::take(&mut queue.entries)
        };
        for entry in entries {
            if let Entry::Batch { batch, .. } = entry {
                if let Some(counters) = self.counters(&batch) {
                    add(&counters.dropped, batch.len() as u64);
                } else {
                    self.notify_batch(BatchDropReason::Cancelled, &batch);
                }
            }
        }
    }

    fn lock(&self) -> MutexGuard<'_, Queue<B>> {
        self.queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Whether `n` more items fit; any number fits an empty queue.
    fn fits(&self, queue: &Queue<B>, n: usize) -> bool {
        queue.items == 0 || queue.items + n <= self.config.queue_items
    }

    fn refuse(&self, mut queue: MutexGuard<'_, Queue<B>>, batch: &B, n: usize) {
        if let Reporting::Counted { name, counters, .. } = &self.reporting {
            let per_batch = batch.counters();
            let counters = per_batch.as_deref().unwrap_or(counters);
            add(&counters.queue_full, 1);
            add(&counters.dropped, n as u64);
            if !std::mem::replace(&mut queue.dropping, true) {
                tracing::warn!(destination = %name, "export queue full; dropping");
            }
        } else {
            let reason = if queue.closed {
                BatchDropReason::QueueClosed
            } else {
                BatchDropReason::QueueFull
            };
            drop(queue);
            self.notify_batch(reason, batch);
        }
    }

    fn push(&self, mut queue: MutexGuard<'_, Queue<B>>, batch: B, n: usize) {
        if let Reporting::Counted { name, .. } = &self.reporting
            && std::mem::replace(&mut queue.dropping, false)
        {
            tracing::info!(destination = %name, "export queue keeping up again");
        }
        queue.items += n;
        queue.entries.push_back(Entry::Batch {
            batch,
            queued: Instant::now(),
        });
        drop(queue);
        self.wake.notify_one();
    }
}

/// What the task does next.
enum Next<B> {
    /// A batch, and its oldest part's deadline.
    Export(B, Option<Instant>),
    /// A batch past its deadline before it was exported.
    Expire(B),
    Answer(oneshot::Sender<()>),
    Wait(Option<Instant>),
    Stop,
}

async fn run<B: Batch>(worker: Worker<B>) {
    let shared = &worker.shared;
    let destination = &worker.destination;
    loop {
        match next(shared) {
            Next::Export(batch, deadline) => {
                deliver(shared, destination.as_ref(), batch, deadline).await
            }
            Next::Expire(batch) => {
                if let Some(counters) = shared.counters(&batch) {
                    let n = batch.len() as u64;
                    give_up(shared, &counters, &ExportError::Timeout, n, n);
                } else {
                    shared.notify_batch(BatchDropReason::Failed, &batch);
                }
            }
            Next::Answer(done) => {
                let _ = done.send(());
            }
            Next::Wait(deadline) => {
                let sleep = async {
                    match deadline {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    _ = shared.wake.notified() => {}
                    _ = sleep => {}
                }
            }
            Next::Stop => return,
        }
    }
}

/// Take the next export or flush from the queue, or say how long to wait.
fn next<B: Batch>(shared: &Shared<B>) -> Next<B> {
    let config = &shared.config;
    let mut queue = shared.lock();
    let oldest = match queue.entries.front() {
        None if queue.closed => return Next::Stop,
        None => return Next::Wait(None),
        Some(Entry::Flush(_)) => {
            let Some(Entry::Flush(done)) = queue.entries.pop_front() else {
                unreachable!()
            };
            return Next::Answer(done);
        }
        Some(Entry::Batch { queued, .. }) => *queued,
    };
    let deadline = config.deadline.map(|d| oldest + d);
    if deadline.is_some_and(|at| Instant::now() >= at) {
        let Some(Entry::Batch { batch, .. }) = queue.entries.pop_front() else {
            unreachable!()
        };
        queue.items -= batch.len();
        drop(queue);
        shared.room.notify_waiters();
        return Next::Expire(batch);
    }
    let due = oldest + config.flush_interval;
    let flushing = queue.entries.iter().any(|e| matches!(e, Entry::Flush(_)));
    let ready =
        queue.closed || flushing || queue.items >= config.batch_items || Instant::now() >= due;
    if !ready {
        return Next::Wait(Some(deadline.map_or(due, |at| at.min(due))));
    }
    let Some(Entry::Batch { mut batch, .. }) = queue.entries.pop_front() else {
        unreachable!()
    };
    let mut items = batch.len();
    while let Some(Entry::Batch { batch: more, .. }) = queue.entries.front() {
        if items + more.len() > config.batch_items || !batch.can_append(more) {
            break;
        }
        let Some(Entry::Batch { batch: more, .. }) = queue.entries.pop_front() else {
            unreachable!()
        };
        items += more.len();
        batch.append(more);
    }
    queue.items -= items;
    drop(queue);
    shared.room.notify_waiters();
    Next::Export(batch, deadline)
}

struct DeliveryAccounting<'a, B: Batch> {
    shared: &'a Shared<B>,
    batch: B,
    counted: Option<CountedDelivery>,
    loss: ExportLoss,
    done: bool,
}

struct CountedDelivery {
    counters: Arc<ExportCounters>,
    total: u64,
    dropped: u64,
}

impl<B: Batch> DeliveryAccounting<'_, B> {
    fn record_loss(&mut self) {
        let loss = std::mem::take(&mut self.loss);
        if let Some(counted) = &mut self.counted {
            let counters = &counted.counters;
            add(&counters.downstream_rejected_spans, loss.spans);
            add(&counters.downstream_rejected_log_records, loss.log_records);
            add(&counters.downstream_rejected_data_points, loss.data_points);
            counted.dropped += self.batch.take_dropped() as u64 + loss.total();
        } else if let (Reporting::Uncounted(notify), true) =
            (&self.shared.reporting, loss.total() != 0)
        {
            notify(ExportDrop::Downstream {
                batch: &self.batch,
                loss,
            });
        }
    }

    fn complete(&mut self, error: Option<&ExportError>) {
        self.done = true;
        if let Some(counted) = &self.counted {
            let counters = &counted.counters;
            add(&counters.dropped, counted.dropped);
            let total = counted.total.saturating_sub(counted.dropped);
            if let Some(err) = error {
                give_up(self.shared, counters, err, total, self.batch.len() as u64);
            } else {
                add(&counters.batches, 1);
                add(&counters.items, total);
            }
        } else if error.is_some() {
            self.shared
                .notify_batch(BatchDropReason::Failed, &self.batch);
        }
    }
}

impl<B: Batch> Drop for DeliveryAccounting<'_, B> {
    fn drop(&mut self) {
        if !self.done {
            self.record_loss();
            if let Some(counted) = &self.counted {
                let lost = counted.dropped.saturating_add(self.batch.len() as u64);
                add(&counted.counters.items, counted.total.saturating_sub(lost));
                add(&counted.counters.dropped, lost);
            } else {
                self.shared
                    .notify_batch(BatchDropReason::Cancelled, &self.batch);
            }
        }
    }
}

/// Export `batch`, retrying retryable failures until `deadline`; count what
/// is delivered or dropped.
async fn deliver<B: Batch>(
    shared: &Shared<B>,
    destination: &dyn Destination<B>,
    batch: B,
    deadline: Option<Instant>,
) {
    let config = &shared.config;
    let counted = shared.counters(&batch).map(|counters| CountedDelivery {
        counters,
        total: batch.len() as u64,
        dropped: 0,
    });
    let mut accounting = DeliveryAccounting {
        shared,
        batch,
        counted,
        loss: ExportLoss::default(),
        done: false,
    };
    let mut attempt = 0;
    let mut backoff = config.initial_backoff;
    let err = loop {
        let mut until = Instant::now() + config.timeout;
        if let Some(deadline) = deadline {
            until = until.min(deadline);
        }
        let result = match tokio::time::timeout_at(
            until,
            destination.export_with_loss(&mut accounting.batch, &mut accounting.loss),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err(ExportError::Timeout),
        };
        accounting.record_loss();
        match result {
            Ok(()) => {
                accounting.complete(None);
                return;
            }
            Err(err)
                if err.is_retryable()
                    && attempt < config.retries
                    && !accounting.batch.is_empty() =>
            {
                let delay = err.retry_after().unwrap_or(backoff).min(config.max_backoff);
                if deadline.is_some_and(|at| Instant::now() + delay >= at) {
                    break err;
                }
                attempt += 1;
                if let Some(counted) = &accounting.counted {
                    add(&counted.counters.retries, 1);
                }
                if let Reporting::Counted { name, .. } = &shared.reporting {
                    tracing::debug!(destination = %name, %err, ?delay, "export failed; retrying");
                }
                backoff = (backoff * 2).min(config.max_backoff);
                tokio::time::sleep(delay).await;
            }
            Err(err) => break err,
        }
    };
    accounting.complete(Some(&err));
}

/// Counts an export of `total` items given up on, `left` of them
/// undelivered; a destination may have added items it held.
fn give_up<B>(
    shared: &Shared<B>,
    counters: &ExportCounters,
    err: &ExportError,
    total: u64,
    left: u64,
) {
    add(&counters.failures, 1);
    add(&counters.items, total.saturating_sub(left));
    add(&counters.dropped, left);
    // Rate-limit the warning: log at powers of two.
    if let Reporting::Counted { name, failures, .. } = &shared.reporting {
        let failures = failures.fetch_add(1, Ordering::Relaxed) + 1;
        if failures.is_power_of_two() {
            tracing::warn!(destination = %name, %err, dropped = left, failures, "export failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex as StdMutex;

    use async_trait::async_trait;

    use super::*;

    /// Items are numbers; a batch is a list of them.
    #[derive(Debug, Default, Clone, PartialEq)]
    struct Numbers(Vec<u32>);

    impl Batch for Numbers {
        fn len(&self) -> usize {
            self.0.len()
        }

        fn append(&mut self, other: Self) {
            self.0.extend(other.0);
        }
    }

    /// Records exports; fails the first `failures` attempts with `error`.
    struct Recording {
        exports: StdMutex<Vec<Vec<u32>>>,
        attempts: AtomicU64,
        failures: u64,
        error: fn() -> ExportError,
        /// Delivers one item before failing.
        partial: bool,
        /// Adds two items it held before failing.
        grow: bool,
    }

    impl Recording {
        fn new() -> Arc<Self> {
            Self::failing(0, || ExportError::Timeout)
        }

        fn failing(failures: u64, error: fn() -> ExportError) -> Arc<Self> {
            Arc::new(Recording {
                exports: StdMutex::new(Vec::new()),
                attempts: AtomicU64::new(0),
                failures,
                error,
                partial: false,
                grow: false,
            })
        }

        fn exports(&self) -> Vec<Vec<u32>> {
            self.exports.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl Destination<Numbers> for Recording {
        fn name(&self) -> &str {
            "recording"
        }

        async fn export(&self, batch: &mut Numbers) -> Result<(), ExportError> {
            let attempt = self.attempts.fetch_add(1, Ordering::Relaxed);
            if attempt < self.failures {
                if self.partial {
                    self.exports.lock().unwrap().push(vec![batch.0.remove(0)]);
                }
                if self.grow {
                    batch.0.extend([100, 101]);
                }
                return Err((self.error)());
            }
            self.exports
                .lock()
                .unwrap()
                .push(std::mem::take(&mut batch.0));
            Ok(())
        }
    }

    fn config() -> ExportConfig {
        ExportConfig {
            queue_items: 100,
            batch_items: 3,
            flush_interval: Duration::from_secs(1),
            timeout: Duration::from_secs(1),
            retries: 2,
            initial_backoff: Duration::from_millis(100),
            max_backoff: Duration::from_millis(400),
            deadline: None,
        }
    }

    fn spawn(dest: &Arc<Recording>, config: ExportConfig) -> Exporter<Numbers> {
        Exporter::spawn(dest.clone(), config, Arc::default())
    }

    fn unavailable() -> ExportError {
        ExportError::Grpc(tonic::Status::unavailable("down"))
    }

    #[tokio::test]
    async fn a_panicking_worker_closes_its_sender_and_discards_queued_batches() {
        struct Panics {
            started: Arc<Notify>,
            trigger: Arc<Notify>,
        }
        #[async_trait]
        impl Destination<Numbers> for Panics {
            fn name(&self) -> &str {
                "panics"
            }
            async fn export(&self, _: &mut Numbers) -> Result<(), ExportError> {
                self.started.notify_one();
                self.trigger.notified().await;
                panic!("destination panic");
            }
        }
        let started = Arc::new(Notify::new());
        let trigger = Arc::new(Notify::new());
        let exporter = Exporter::spawn(
            Arc::new(Panics {
                started: started.clone(),
                trigger: trigger.clone(),
            }),
            ExportConfig {
                batch_items: 1,
                ..config()
            },
            Arc::default(),
        );
        let control = exporter.control();
        exporter.send(Numbers(vec![1]));
        started.notified().await;
        exporter.send(Numbers(vec![2]));
        trigger.notify_one();
        control.completion().await;
        assert!(control.is_failed());
        assert_eq!(exporter.stats().dropped, 2);
        assert!(!exporter.send(Numbers(vec![3])));
    }

    #[tokio::test(start_paused = true)]
    async fn independent_control_closes_and_observes_destination_destruction() {
        let dest = Recording::new();
        let weak = Arc::downgrade(&dest);
        let exporter = spawn(&dest, config());
        exporter.send(Numbers(vec![1]));
        let control = exporter.control();
        control.close();
        control.completion().await;
        assert_eq!(dest.exports(), [vec![1]]);
        drop(dest);
        assert!(weak.upgrade().is_none());
        assert!(control.is_completed());
        assert!(!exporter.send(Numbers(vec![2])));
    }

    #[tokio::test(start_paused = true)]
    async fn independent_control_aborts_a_detached_sdk_drain() {
        let dest = Recording::new();
        let weak = Arc::downgrade(&dest);
        let counters = Arc::new(ExportCounters::default());
        let exporter = Exporter::spawn(dest.clone(), config(), counters.clone());
        exporter.send(Numbers(vec![1]));
        let control = exporter.control();
        drop(exporter);
        drop(dest);
        control.abort();
        control.completion().await;
        assert!(weak.upgrade().is_none());
        assert!(control.is_completed());
        assert_eq!(counters.snapshot().dropped, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn abort_accounts_for_items_acknowledged_before_a_stalled_attempt() {
        struct Stalled(tokio::sync::Notify);
        #[async_trait]
        impl Destination<Numbers> for Stalled {
            fn name(&self) -> &str {
                "stalled"
            }
            async fn export(&self, batch: &mut Numbers) -> Result<(), ExportError> {
                batch.0.remove(0);
                self.0.notify_one();
                std::future::pending().await
            }
        }
        let dest = Arc::new(Stalled(tokio::sync::Notify::new()));
        let counters = Arc::new(ExportCounters::default());
        let exporter = Exporter::spawn(dest.clone(), config(), counters.clone());
        assert!(exporter.send(Numbers(vec![1, 2, 3])));
        dest.0.notified().await;
        assert!(exporter.send(Numbers(vec![4, 5])));
        let control = exporter.control();
        exporter.abort();
        control.abort();
        control.completion().await;
        let counts = counters.snapshot();
        assert_eq!(counts.items, 1);
        assert_eq!(counts.dropped, 4);
        assert_eq!(counts.failures, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn merges_up_to_batch_items_and_waits_for_more() {
        let dest = Recording::new();
        let exporter = spawn(&dest, config());
        for n in 1..=4 {
            assert!(exporter.send(Numbers(vec![n])));
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(dest.exports(), [vec![1, 2, 3]], "a full batch goes at once");

        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(
            dest.exports(),
            [vec![1, 2, 3], vec![4]],
            "the rest after the interval"
        );

        assert!(exporter.send(Numbers(vec![5, 6, 7, 8])));
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(dest.exports()[2], [5, 6, 7, 8], "a larger batch goes whole");
        let stats = exporter.stats();
        assert_eq!((stats.batches, stats.items), (3, 8));
    }

    #[tokio::test(start_paused = true)]
    async fn flush_exports_what_is_queued_and_waits() {
        let dest = Recording::new();
        let exporter = spawn(&dest, config());
        exporter.send(Numbers(vec![1]));
        exporter.flush().await;
        assert_eq!(dest.exports(), [vec![1]]);
        exporter.flush().await;
        assert_eq!(dest.exports(), [vec![1]]);
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_finish_releases_active_export_and_queued_batches() {
        struct Blocked(Arc<Notify>);
        #[async_trait]
        impl Destination<Numbers> for Blocked {
            fn name(&self) -> &str {
                "blocked"
            }
            async fn export(&self, _batch: &mut Numbers) -> Result<(), ExportError> {
                self.0.notify_one();
                std::future::pending().await
            }
        }
        let started = Arc::new(Notify::new());
        let destination = Arc::new(Blocked(started.clone()));
        let weak = Arc::downgrade(&destination);
        let exporter = Exporter::spawn(
            destination,
            ExportConfig {
                batch_items: 1,
                timeout: Duration::from_secs(60),
                ..config()
            },
            Arc::default(),
        );
        exporter.send(Numbers(vec![1]));
        started.notified().await;
        exporter.send(Numbers(vec![2]));
        let completed = exporter.completion();
        assert!(
            tokio::time::timeout(Duration::from_millis(10), exporter.finish())
                .await
                .is_err()
        );
        completed.await;
        assert!(
            weak.upgrade().is_none(),
            "cancelled finish must not detach exports"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_unpolled_finish_discards_queued_batches() {
        let dest = Recording::new();
        let exporter = spawn(&dest, config());
        exporter.send(Numbers(vec![1]));
        let completed = exporter.completion();
        drop(exporter.finish());
        completed.await;
        assert!(dest.exports().is_empty());
        assert_eq!(Arc::strong_count(&dest), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_exporter_still_drains_in_background() {
        let dest = Recording::new();
        let exporter = spawn(&dest, config());
        exporter.send(Numbers(vec![1]));
        let completed = exporter.completion();
        drop(exporter);
        completed.await;
        assert_eq!(dest.exports(), [vec![1]]);
    }

    #[tokio::test(start_paused = true)]
    async fn finish_exports_everything() {
        let dest = Recording::new();
        let exporter = spawn(&dest, config());
        for n in 1..=4 {
            exporter.send(Numbers(vec![n]));
        }
        exporter.finish().await;
        assert_eq!(dest.exports(), [vec![1, 2, 3], vec![4]]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_queue_drops_and_counts() {
        let dest = Recording::new();
        let exporter = spawn(
            &dest,
            ExportConfig {
                queue_items: 4,
                batch_items: 10,
                ..config()
            },
        );
        assert!(exporter.send(Numbers(vec![1, 2, 3])));
        assert!(!exporter.send(Numbers(vec![4, 5])));
        assert!(exporter.send(Numbers(vec![6])));
        exporter.flush().await;
        assert_eq!(dest.exports(), [vec![1, 2, 3, 6]]);
        assert!(
            exporter.send(Numbers((0..20).collect())),
            "an empty queue takes any batch"
        );
        let stats = exporter.stats();
        assert_eq!((stats.queue_full, stats.dropped), (1, 2));
    }

    #[tokio::test(start_paused = true)]
    async fn send_wait_waits_for_room() {
        let dest = Recording::new();
        let exporter = spawn(
            &dest,
            ExportConfig {
                queue_items: 4,
                batch_items: 2,
                ..config()
            },
        );
        for n in 0..4 {
            assert!(exporter.send_wait(Numbers(vec![2 * n, 2 * n + 1])).await);
        }
        exporter.finish().await;
        assert_eq!(
            dest.exports(),
            [vec![0, 1], vec![2, 3], vec![4, 5], vec![6, 7]]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn retries_with_backoff_until_delivered() {
        let dest = Recording::failing(2, unavailable);
        let exporter = spawn(&dest, config());
        let start = Instant::now();
        exporter.send(Numbers(vec![1]));
        exporter.flush().await;
        assert_eq!(dest.exports(), [vec![1]]);
        // 100 ms, then 200 ms.
        assert_eq!(start.elapsed(), Duration::from_millis(300));
        let stats = exporter.stats();
        assert_eq!((stats.retries, stats.failures, stats.dropped), (2, 0, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn gives_up_after_the_retries() {
        let dest = Recording::failing(10, unavailable);
        let exporter = spawn(&dest, config());
        exporter.send(Numbers(vec![1, 2]));
        exporter.flush().await;
        assert!(dest.exports().is_empty());
        assert_eq!(dest.attempts.load(Ordering::Relaxed), 3);
        let stats = exporter.stats();
        assert_eq!((stats.retries, stats.failures, stats.dropped), (2, 1, 2));
    }

    #[tokio::test(start_paused = true)]
    async fn a_final_failure_is_not_retried() {
        let dest = Recording::failing(1, || ExportError::Custom("broken".into()));
        let exporter = spawn(&dest, config());
        exporter.send(Numbers(vec![1]));
        exporter.flush().await;
        assert_eq!(dest.attempts.load(Ordering::Relaxed), 1);
        assert_eq!(exporter.stats().dropped, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn items_a_destination_adds_count_dropped_with_its_batch() {
        let dest = Arc::new(Recording {
            grow: true,
            ..Arc::into_inner(Recording::failing(1, || {
                ExportError::Custom("broken".into())
            }))
            .unwrap()
        });
        let exporter = spawn(&dest, config());
        exporter.send(Numbers(vec![1]));
        tokio::time::timeout(Duration::from_secs(5), exporter.flush())
            .await
            .expect("the exporter stopped");
        let stats = exporter.stats();
        assert_eq!((stats.items, stats.dropped), (0, 3));
    }

    #[tokio::test(start_paused = true)]
    async fn the_asked_delay_is_honored_up_to_the_max() {
        fn after(secs: u64) -> ExportError {
            ExportError::HttpStatus {
                status: reqwest::StatusCode::TOO_MANY_REQUESTS,
                retry_after: Some(Duration::from_secs(secs)),
            }
        }
        let dest = Recording::failing(1, || after(0));
        let exporter = spawn(&dest, config());
        let start = Instant::now();
        exporter.send(Numbers(vec![1]));
        exporter.flush().await;
        assert_eq!(start.elapsed(), Duration::ZERO);

        let dest = Recording::failing(1, || after(60));
        let exporter = spawn(&dest, config());
        let start = Instant::now();
        exporter.send(Numbers(vec![1]));
        exporter.flush().await;
        assert_eq!(start.elapsed(), Duration::from_millis(400));
    }

    #[tokio::test(start_paused = true)]
    async fn a_retry_sends_only_what_was_not_delivered() {
        let dest = Arc::new(Recording {
            partial: true,
            ..Arc::into_inner(Recording::failing(1, unavailable)).unwrap()
        });
        let exporter = spawn(&dest, config());
        exporter.send(Numbers(vec![1, 2]));
        exporter.flush().await;
        assert_eq!(dest.exports(), [vec![1], vec![2]]);
        assert_eq!(exporter.stats().items, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn retries_stop_at_the_deadline() {
        let dest = Recording::failing(10, unavailable);
        let exporter = spawn(
            &dest,
            ExportConfig {
                retries: 10,
                deadline: Some(Duration::from_millis(250)),
                ..config()
            },
        );
        let start = Instant::now();
        exporter.send(Numbers(vec![1, 2]));
        exporter.flush().await;
        // At 0 and 100 ms; the next, at 300 ms, would be late.
        assert_eq!(dest.attempts.load(Ordering::Relaxed), 2);
        assert_eq!(start.elapsed(), Duration::from_millis(100));
        let stats = exporter.stats();
        assert_eq!((stats.failures, stats.dropped), (1, 2));
    }

    /// Hangs on its first export.
    struct HangingOnce(AtomicU64);

    #[async_trait]
    impl Destination<Numbers> for HangingOnce {
        fn name(&self) -> &str {
            "hanging"
        }
        async fn export(&self, _: &mut Numbers) -> Result<(), ExportError> {
            if self.0.fetch_add(1, Ordering::Relaxed) == 0 {
                std::future::pending::<()>().await;
            }
            Ok(())
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_attempt_ends_at_the_deadline_and_what_waited_past_it_is_dropped() {
        let dest = Arc::new(HangingOnce(AtomicU64::new(0)));
        let exporter: Exporter<Numbers> = Exporter::spawn(
            dest.clone(),
            ExportConfig {
                batch_items: 1,
                flush_interval: Duration::ZERO,
                timeout: Duration::from_secs(10),
                deadline: Some(Duration::from_secs(1)),
                ..config()
            },
            Arc::default(),
        );
        let start = Instant::now();
        exporter.send(Numbers(vec![1]));
        exporter.send(Numbers(vec![2]));
        exporter.flush().await;
        assert_eq!(start.elapsed(), Duration::from_secs(1));
        assert_eq!(dest.0.load(Ordering::Relaxed), 1, "the second never tried");
        let stats = exporter.stats();
        assert_eq!((stats.failures, stats.dropped, stats.retries), (2, 2, 0));

        exporter.send(Numbers(vec![3]));
        exporter.flush().await;
        assert_eq!(exporter.stats().items, 1, "later batches go on");
    }

    #[tokio::test(start_paused = true)]
    async fn a_hung_export_times_out_and_is_retried() {
        struct Hanging(AtomicU64);
        #[async_trait]
        impl Destination<Numbers> for Hanging {
            fn name(&self) -> &str {
                "hanging"
            }
            async fn export(&self, _: &mut Numbers) -> Result<(), ExportError> {
                if self.0.fetch_add(1, Ordering::Relaxed) == 0 {
                    std::future::pending::<()>().await;
                }
                Ok(())
            }
        }
        let exporter: Exporter<Numbers> = Exporter::spawn(
            Arc::new(Hanging(AtomicU64::new(0))),
            config(),
            Arc::default(),
        );
        exporter.send(Numbers(vec![1]));
        exporter.flush().await;
        let stats = exporter.stats();
        assert_eq!((stats.retries, stats.batches), (1, 1));
    }
    #[tokio::test(start_paused = true)]
    async fn auth_errors_use_the_export_retry_policy() {
        for (error, attempts, retries) in [
            (super::super::AuthError::Transient, 3, 2),
            (super::super::AuthError::Permanent, 1, 0),
            (super::super::AuthError::Signing, 1, 0),
        ] {
            struct AuthFailure {
                error: super::super::AuthError,
                calls: AtomicU64,
            }
            #[async_trait]
            impl Destination<Numbers> for AuthFailure {
                fn name(&self) -> &str {
                    "auth-failure"
                }
                async fn export(&self, _: &mut Numbers) -> Result<(), ExportError> {
                    self.calls.fetch_add(1, Ordering::SeqCst);
                    Err(self.error.into())
                }
            }
            let dest = Arc::new(AuthFailure {
                error,
                calls: AtomicU64::new(0),
            });
            let exporter = Exporter::spawn(dest.clone(), config(), Arc::default());
            exporter.send(Numbers(vec![1]));
            exporter.flush().await;
            assert_eq!(dest.calls.load(Ordering::SeqCst), attempts);
            assert_eq!(exporter.stats().retries, retries);
            assert_eq!(exporter.stats().dropped, 1);
        }
    }
}
