//! The console writer: log records printed on a process's output, for the
//! log collector to read.
//!
//! Rust programs (Rust SDK apps, the supervisor, the gateway, the infra
//! proxy) print the Encore log format ([`Encoder::Json`]); the log collector
//! converts it for the deploy target. `ENCORE_LOG_FORMAT`
//! ([`Encoder::with_env`]) overrides it for a process run by hand.
//!
//! # Writer
//!
//! [`ConsoleWriter::emit`] takes a [`Record`], runs the
//! context hook on it, and either hands it to the attached sink
//! ([`ConsoleWriter::attach`], e.g. a log collector in the same process) or
//! encodes it and writes the line to the output (stderr by default). The
//! encoder and the [`Delivery`] are fixed when the writer is made; the sink
//! can change at any time.
//!
//! # Lossy
//!
//! With [`Delivery::Queued`], the default, the caller never waits on the
//! output: lines go to a bounded queue a writer thread drains, and a full
//! queue drops the line and counts it ([`ConsoleWriter::dropped`]). An output
//! nobody reads costs lines, never a stalled caller. [`ConsoleWriter::flush`]
//! waits, bounded, for the queue to drain, for the way out of the process;
//! [`ConsoleWriter::flush_on_panic`] does so before a panic is reported.
//! With [`Delivery::Direct`], every line is written on the calling thread,
//! in order with the process's other output.
//!
//! # Fork
//!
//! A forked child gets a queue and a writer thread of its own on its first
//! line; the lines its parent had queued are the parent's to print. Stderr
//! is written without std's lock, so a child forked while the parent wrote
//! cannot find it held. An output given to [`ConsoleWriter::with_output`] is
//! shared with the parent. A fork waits for the writer's locks, an output's
//! included, to be released, so the child never inherits one held.
//!
//! # Context hook
//!
//! [`ConsoleWriter::with_context`] sets a function that fills a record from
//! the caller's context before it is handed on: the current span's ids, or
//! anything else. It runs on the calling thread, with no lock held.
//!
//! # Adapters
//!
//! - feature `console-tracing`: [`tracing::Layer`], a `tracing_subscriber` layer
//!   writing events.
//! - feature `console-testing`: [`testing::Shared`], an output tests read back.

use std::collections::VecDeque;
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::{Duration, Instant};

pub use crate::log_format::{Encoder, Record, Severity, TraceContext};

#[cfg(feature = "console-tracing")]
pub mod tracing;

#[cfg(any(test, feature = "console-testing"))]
pub mod testing;

/// How many lines wait for the output, by default, before more are dropped.
pub const DEFAULT_CAPACITY: usize = 4096;

/// Fills a record from the caller's context.
pub type ContextHook = Box<dyn Fn(&mut Record) + Send + Sync>;

/// Takes records instead of the output.
pub type Sink = Arc<dyn Fn(Record) + Send + Sync>;

/// Where a line is written from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Delivery {
    /// A writer thread; the caller never waits, and a full queue drops.
    #[default]
    Queued,
    /// The calling thread, waiting while the output does.
    Direct,
}

/// Prints log records on an output in a console encoder. See the crate docs.
pub struct ConsoleWriter {
    encoder: Encoder,
    delivery: Delivery,
    sink: RwLock<Option<Sink>>,
    context: Option<ContextHook>,
    /// Given by [`with_output`](Self::with_output); `None` is stderr.
    output: Option<Arc<Output>>,
    local: Mutex<Local>,
    capacity: usize,
    dropped: AtomicU64,
}

/// What belongs to the process the writer runs in, made again in a forked
/// child.
struct Local {
    /// [`fork::generation`] when made.
    generation: u64,
    output: Arc<Output>,
    /// Started on the first queued line, so a writer that never queues
    /// starts no thread.
    queue: Option<Arc<Queue>>,
}

impl ConsoleWriter {
    /// Printing on stderr in `encoder`, queued.
    pub fn new(encoder: Encoder) -> Self {
        fork::watch();
        ConsoleWriter {
            encoder,
            delivery: Delivery::default(),
            sink: RwLock::new(None),
            context: None,
            output: None,
            local: Mutex::new(Local {
                generation: fork::generation(),
                output: Arc::new(Output::stderr()),
                queue: None,
            }),
            capacity: DEFAULT_CAPACITY,
            dropped: AtomicU64::new(0),
        }
    }

    /// Printing on `output` instead of stderr.
    pub fn with_output(mut self, output: impl Write + Send + 'static) -> Self {
        let output = Arc::new(Output::new(Box::new(output)));
        self.output = Some(output.clone());
        self.local_mut().output = output;
        self
    }

    /// Queueing up to `capacity` lines.
    pub fn with_capacity(mut self, capacity: usize) -> Self {
        self.capacity = capacity;
        self
    }

    /// Writing from `delivery`.
    pub fn with_delivery(mut self, delivery: Delivery) -> Self {
        self.delivery = delivery;
        self
    }

    /// Filling each record with `hook` first.
    pub fn with_context(mut self, hook: impl Fn(&mut Record) + Send + Sync + 'static) -> Self {
        self.context = Some(Box::new(hook));
        self
    }

    /// Hand records to `sink` instead of printing them.
    pub fn attach(&self, sink: impl Fn(Record) + Send + Sync + 'static) {
        let _fork = fork::Guard::new();
        *self.sink.write().unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(sink));
    }

    /// Print records again.
    pub fn detach(&self) {
        let _fork = fork::Guard::new();
        *self.sink.write().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// How many lines a full queue has dropped.
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Print `record`, or hand it to the sink. Holds no lock while the hook,
    /// the sink or the encoder runs, so any of them may emit again.
    pub fn emit(&self, mut record: Record) {
        if let Some(hook) = &self.context {
            hook(&mut record);
        }
        let sink = {
            let _fork = fork::Guard::new();
            self.sink
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        };
        if let Some(sink) = sink {
            sink(record);
            return;
        }
        let Some(line) = self.encoder.encode_owned(record) else {
            return;
        };
        self.deliver(line);
    }

    /// [`Self::emit`], with `raw` attributes besides the record's own: JSON
    /// text, written as it is, without parsing it first. Only for a writer
    /// printing the Encore log format with nothing to change the record (no
    /// sink nor context hook), and attributes that fit beside the record's
    /// ([`raw_attrs_fit`](crate::log_format::raw_attrs_fit)). Reports
    /// whether it emitted the record: if not, the caller emits it with the
    /// attributes parsed.
    pub fn emit_with_raw(
        &self,
        record: Record,
        raw: &[(&str, &serde_json::value::RawValue)],
    ) -> bool {
        if self.context.is_some() || !crate::log_format::raw_attrs_fit(&record, raw) {
            return false;
        }
        let has_sink = {
            let _fork = fork::Guard::new();
            self.sink
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .is_some()
        };
        if has_sink || !matches!(self.encoder, Encoder::Json) {
            return false;
        }
        if let Some(line) = self.encoder.encode_with_raw(record, raw) {
            self.deliver(line);
        }
        true
    }

    /// Writes or queues `line`, as the writer delivers.
    fn deliver(&self, line: Vec<u8>) {
        match self.delivery {
            Delivery::Direct => {
                let output = self.local().output.clone();
                output.write(&[line]);
            }
            Delivery::Queued => {
                if !self.queue().push(line) {
                    self.dropped.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }

    /// Wait up to `timeout` for the queued lines to be written. `false` when
    /// some were still waiting.
    pub fn flush(&self, timeout: Duration) -> bool {
        let queue = self.local().queue.clone();
        match queue {
            Some(queue) => queue.wait_empty(timeout),
            None => true,
        }
    }

    /// Before the panic hook already set reports a panic, wait up to
    /// `timeout` for the queued lines, so they print before it and are not
    /// lost when the panic ends the process.
    pub fn flush_on_panic(self: &Arc<Self>, timeout: Duration) {
        let writer = self.clone();
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            writer.flush(timeout);
            previous(info);
        }));
    }

    /// This process's output and queue, made again after a fork.
    fn local(&self) -> LocalGuard<'_> {
        let fork = fork::Guard::new();
        let mut local = self.local.lock().unwrap_or_else(PoisonError::into_inner);
        let generation = fork::generation();
        if local.generation != generation {
            let fresh = Local {
                generation,
                output: self
                    .output
                    .clone()
                    .unwrap_or_else(|| Arc::new(Output::stderr())),
                queue: None,
            };
            // The parent's: their locks may be held by threads this process
            // does not have, so they are neither used nor dropped.
            std::mem::forget(std::mem::replace(&mut *local, fresh));
        }
        LocalGuard { local, _fork: fork }
    }

    fn local_mut(&mut self) -> &mut Local {
        self.local.get_mut().unwrap_or_else(PoisonError::into_inner)
    }

    fn queue(&self) -> Arc<Queue> {
        let mut local = self.local();
        let output = local.output.clone();
        local
            .queue
            .get_or_insert_with(|| Queue::spawn(output, self.capacity))
            .clone()
    }
}

impl Drop for ConsoleWriter {
    /// Lets the writer thread exit once it has written what is queued.
    fn drop(&mut self) {
        if let Some(queue) = &self.local().queue {
            queue.close();
        }
    }
}

/// The writer's lock and its [`fork::Guard`], released in that order.
struct LocalGuard<'a> {
    local: MutexGuard<'a, Local>,
    _fork: fork::Guard,
}

impl std::ops::Deref for LocalGuard<'_> {
    type Target = Local;

    fn deref(&self) -> &Local {
        &self.local
    }
}

impl std::ops::DerefMut for LocalGuard<'_> {
    fn deref_mut(&mut self) -> &mut Local {
        &mut self.local
    }
}

/// Counting forks, so a writer can tell it runs in a child, and keeping a
/// fork from happening while one of a writer's locks is held.
mod fork {
    use std::sync::atomic::{AtomicU64, Ordering};

    static FORKS: AtomicU64 = AtomicU64::new(0);

    /// How many forks lead to this process.
    pub fn generation() -> u64 {
        FORKS.load(Ordering::Relaxed)
    }

    /// Held, shared, around every use of a lock a forked child may take: a
    /// fork waits for all of them to be released and holds off new ones
    /// until it is done. Never held twice on one thread.
    #[cfg(unix)]
    pub struct Guard(());

    #[cfg(unix)]
    struct Lock(std::cell::UnsafeCell<libc::pthread_rwlock_t>);

    // SAFETY: a pthread rwlock is made to be shared between threads.
    #[cfg(unix)]
    unsafe impl Sync for Lock {}

    #[cfg(unix)]
    static LOCK: Lock = Lock(std::cell::UnsafeCell::new(libc::PTHREAD_RWLOCK_INITIALIZER));

    #[cfg(unix)]
    impl Guard {
        pub fn new() -> Self {
            // SAFETY: `LOCK` is initialized and lives forever; failure
            // (EAGAIN at the reader limit) leaves it unlocked, as `drop`
            // then expects of no one.
            let held = unsafe { libc::pthread_rwlock_rdlock(LOCK.0.get()) } == 0;
            assert!(held, "console writer fork lock");
            Guard(())
        }
    }

    #[cfg(unix)]
    impl Drop for Guard {
        fn drop(&mut self) {
            // SAFETY: this thread holds `LOCK` shared.
            unsafe { libc::pthread_rwlock_unlock(LOCK.0.get()) };
        }
    }

    /// Count forks, and hold the lock across them, from now on.
    #[cfg(unix)]
    pub fn watch() {
        static WATCH: std::sync::Once = std::sync::Once::new();
        extern "C" fn prepare() {
            // SAFETY: `LOCK` is initialized and lives forever.
            unsafe { libc::pthread_rwlock_wrlock(LOCK.0.get()) };
        }
        extern "C" fn parent() {
            // SAFETY: the forking thread holds `LOCK` from `prepare`.
            unsafe { libc::pthread_rwlock_unlock(LOCK.0.get()) };
        }
        extern "C" fn child() {
            FORKS.fetch_add(1, Ordering::Relaxed);
            // Made again rather than unlocked: the parent's waiters are part
            // of its state, and the child has none of them.
            // SAFETY: the child's only thread is this one, so no one else
            // uses `LOCK`.
            unsafe { LOCK.0.get().write(libc::PTHREAD_RWLOCK_INITIALIZER) };
        }
        WATCH.call_once(|| {
            // SAFETY: the handlers touch only an atomic and `LOCK`.
            unsafe { libc::pthread_atfork(Some(prepare), Some(parent), Some(child)) };
        });
    }

    #[cfg(not(unix))]
    pub struct Guard(());

    #[cfg(not(unix))]
    impl Guard {
        pub fn new() -> Self {
            Guard(())
        }
    }

    #[cfg(not(unix))]
    pub fn watch() {}
}

/// Where lines are written, from the writer thread or a caller.
struct Output {
    /// Spins briefly before it parks: callers writing at once take turns at
    /// it, and a parked one wakes far later than the write takes.
    out: parking_lot::Mutex<Box<dyn Write + Send>>,
    /// A forked child writes to it too: written under a [`fork::Guard`].
    shared: bool,
}

impl Output {
    fn new(out: Box<dyn Write + Send>) -> Self {
        Output {
            out: parking_lot::Mutex::new(out),
            shared: true,
        }
    }

    /// Made again in a forked child, so a fork need not wait for a write.
    fn stderr() -> Self {
        Output {
            out: parking_lot::Mutex::new(Box::new(Stderr)),
            shared: false,
        }
    }

    /// Errors are dropped: there is nowhere left to report them.
    fn write(&self, lines: &[Vec<u8>]) {
        let _fork = self.shared.then(fork::Guard::new);
        let mut out = self.out.lock();
        for line in lines {
            let _ = out.write_all(line);
        }
        let _ = out.flush();
    }
}

/// Stderr, unbuffered and without std's lock, which a forked child could
/// inherit held.
struct Stderr;

impl Write for Stderr {
    #[cfg(unix)]
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        // SAFETY: `buf` is valid for `buf.len()` bytes; fd 2 is not owned.
        let n = unsafe { libc::write(libc::STDERR_FILENO, buf.as_ptr().cast(), buf.len()) };
        if n < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(n as usize)
        }
    }

    #[cfg(not(unix))]
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        std::io::stderr().write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A bounded queue of lines and the thread writing them.
struct Queue {
    state: Mutex<QueueState>,
    /// Signalled when lines arrive or the queue closes.
    ready: Condvar,
    /// Signalled when the thread has written everything queued.
    idle: Condvar,
    capacity: usize,
}

#[derive(Default)]
struct QueueState {
    lines: VecDeque<Vec<u8>>,
    /// The thread is writing lines it took.
    writing: bool,
    closed: bool,
}

impl Queue {
    fn spawn(output: Arc<Output>, capacity: usize) -> Arc<Self> {
        let queue = Arc::new(Queue {
            state: Mutex::default(),
            ready: Condvar::new(),
            idle: Condvar::new(),
            capacity,
        });
        let worker = queue.clone();
        let spawned = std::thread::Builder::new()
            .name("encore-console".into())
            .spawn(move || worker.run(&output));
        if spawned.is_err() {
            // No thread to drain it: every line is dropped.
            queue.lock().closed = true;
        }
        queue
    }

    fn lock(&self) -> MutexGuard<'_, QueueState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `false` when the line was dropped.
    fn push(&self, line: Vec<u8>) -> bool {
        let mut state = self.lock();
        if state.closed || state.lines.len() >= self.capacity {
            return false;
        }
        state.lines.push_back(line);
        drop(state);
        self.ready.notify_one();
        true
    }

    fn close(&self) {
        self.lock().closed = true;
        self.ready.notify_one();
    }

    fn wait_empty(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self.lock();
        while state.writing || !state.lines.is_empty() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            state = self
                .idle
                .wait_timeout(state, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        true
    }

    fn run(&self, output: &Output) {
        let mut state = self.lock();
        loop {
            if state.lines.is_empty() {
                state.writing = false;
                self.idle.notify_all();
                if state.closed {
                    return;
                }
                state = self
                    .ready
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
                continue;
            }
            let lines: Vec<_> = state.lines.drain(..).collect();
            state.writing = true;
            drop(state);
            output.write(&lines);
            state = self.lock();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::console::testing::Shared;

    fn record(body: &str) -> Record {
        Record {
            severity: Some(Severity::Info),
            body: Some(body.into()),
            ..Default::default()
        }
    }

    fn messages(out: &Shared) -> Vec<serde_json::Value> {
        out.lines().iter().map(|l| l["message"].clone()).collect()
    }

    #[test]
    fn queued_lines_print_in_order() {
        let out = Shared::default();
        let writer = ConsoleWriter::new(Encoder::Json).with_output(out.clone());
        for n in 0..100 {
            writer.emit(record(&n.to_string()));
        }
        assert!(writer.flush(Duration::from_secs(5)));
        let want: Vec<serde_json::Value> = (0..100).map(|n| n.to_string().into()).collect();
        assert_eq!(messages(&out), want);
        assert_eq!(writer.dropped(), 0);
    }

    #[test]
    fn a_full_queue_drops_without_waiting() {
        let out = Shared::default();
        let writer = ConsoleWriter::new(Encoder::Json)
            .with_output(out.clone())
            .with_capacity(2);
        let stuck = out.0.lock().unwrap();
        // The thread takes the first line and waits on the output; two more
        // fill the queue.
        writer.emit(record("taken"));
        let start = Instant::now();
        while !writer.queue().lock().writing && start.elapsed() < Duration::from_secs(5) {
            std::thread::yield_now();
        }
        for _ in 0..5 {
            writer.emit(record("more"));
        }
        assert_eq!(writer.dropped(), 3);
        assert!(!writer.flush(Duration::from_millis(10)));
        drop(stuck);
        assert!(writer.flush(Duration::from_secs(5)));
        assert_eq!(out.lines().len(), 3);
    }

    #[test]
    fn direct_lines_print_on_the_calling_thread() {
        let out = Shared::default();
        let writer = ConsoleWriter::new(Encoder::Json)
            .with_output(out.clone())
            .with_delivery(Delivery::Direct);
        writer.emit(record("now"));
        assert_eq!(messages(&out), ["now"]);
        assert!(writer.local().queue.is_none(), "no thread started");
    }

    #[test]
    fn off_prints_nothing() {
        let out = Shared::default();
        let writer = ConsoleWriter::new(Encoder::Off)
            .with_output(out.clone())
            .with_delivery(Delivery::Direct);
        writer.emit(record("off"));
        assert!(out.lines().is_empty());
    }

    #[test]
    fn records_go_to_the_attached_sink_and_to_the_output_otherwise() {
        let out = Shared::default();
        let writer = ConsoleWriter::new(Encoder::Json)
            .with_output(out.clone())
            .with_delivery(Delivery::Direct);
        let taken = Arc::new(Mutex::new(Vec::new()));
        writer.emit(record("before"));
        let sink = taken.clone();
        writer.attach(move |r: Record| sink.lock().unwrap().push(r.body.unwrap()));
        writer.emit(record("during"));
        writer.detach();
        writer.emit(record("after"));
        assert_eq!(messages(&out), ["before", "after"]);
        assert_eq!(*taken.lock().unwrap(), ["during"]);
    }

    #[test]
    fn the_sink_may_detach_and_emit() {
        let out = Shared::default();
        let writer = Arc::new(
            ConsoleWriter::new(Encoder::Json)
                .with_output(out.clone())
                .with_delivery(Delivery::Direct),
        );
        let inner = Arc::downgrade(&writer);
        writer.attach(move |r: Record| {
            let writer = inner.upgrade().unwrap();
            writer.detach();
            writer.emit(Record {
                body: Some(format!("re-emitted {}", r.body.unwrap())),
                ..r
            });
        });
        writer.emit(record("first"));
        assert_eq!(messages(&out), ["re-emitted first"]);
    }

    #[test]
    fn the_context_hook_fills_records() {
        let out = Shared::default();
        let writer = ConsoleWriter::new(Encoder::Json)
            .with_output(out.clone())
            .with_delivery(Delivery::Direct)
            .with_context(|r| {
                r.trace.get_or_insert(TraceContext {
                    trace_id: [1; 16],
                    span_id: [2; 8],
                    sampled: None,
                });
            });
        writer.emit(record("in a span"));
        let [line] = out.lines().try_into().unwrap();
        assert_eq!(line["trace_id"], "01".repeat(16));
        assert_eq!(line["span_id"], "02".repeat(8));
    }

    #[test]
    fn dropping_the_writer_writes_what_is_queued() {
        let out = Shared::default();
        let writer = ConsoleWriter::new(Encoder::Json).with_output(out.clone());
        writer.emit(record("last"));
        let queue = writer.queue();
        drop(writer);
        assert!(queue.wait_empty(Duration::from_secs(5)));
        assert_eq!(messages(&out), ["last"]);
    }
}
