//! The JS bridge to the meter provider: instruments the meters of
//! `infra/internal/otel` record through, and the collector running every
//! JS thread's observable callbacks.
//!
//! A measurement crosses once, its attributes a JSON object's text (see
//! `telemetry::metrics::attributes`), its span a 25-byte context. At each
//! collection, every JS thread (the main thread and each worker) that
//! added a collector runs it on its event loop and replies with all its
//! observations at once; the collection waits for the replies a little
//! less than [`COLLECT_TIMEOUT`], going on with those it has.
//!
//! Each thread registers its own observable instruments, and identical ones
//! share an id and aggregation. So the observations of one series, an
//! instrument's with equal attributes text, are merged before the core
//! takes them: a thread's last, summed across threads. That holds for
//! gauges too: each thread observes its share, a queue it holds. A thread
//! not replying in time is taken at its last reply.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once, mpsc};
use std::time::{Duration, Instant};

use encore_sdk_core::telemetry::context::CONTEXT_BYTES_LEN;
use encore_sdk_core::telemetry::metrics::{
    Attributes, COLLECT_TIMEOUT, HostInstrument, HostMeters, InstrumentDescriptor, InstrumentKind,
    NumberKind, NumberValue, Observations,
};
use encore_sdk_core::telemetry::opentelemetry::InstrumentationScope;
use encore_sdk_core::telemetry::{SpanContext, SpanContextExt};
use napi::threadsafe_function::{
    ErrorStrategy, ThreadSafeCallContext, ThreadsafeFunction, ThreadsafeFunctionCallMode,
};
use napi::{Env, JsFunction, JsUnknown, NapiRaw, Status, sys};
use napi_derive::napi;

/// An instrument to register, in its meter's instrumentation scope.
#[napi(object)]
pub struct InstrumentOptions {
    pub scope_name: String,
    pub scope_version: Option<String>,
    pub scope_schema_url: Option<String>,
    /// 0 counter, 1 up-down counter, 2 histogram, 3 gauge, 4 observable
    /// counter, 5 observable up-down counter, 6 observable gauge.
    pub kind: u32,
    /// 0 `i64`, 1 `u64`, 2 `f64`.
    pub number: u32,
    pub name: String,
    pub unit: Option<String>,
    pub description: Option<String>,
    /// A histogram's advisory explicit bucket boundaries.
    pub boundaries: Option<Vec<f64>>,
}

/// The meter provider, as JS registers instruments with it.
#[napi]
pub struct Meters {
    meters: HostMeters,
}

impl Meters {
    pub fn new(meters: HostMeters) -> Self {
        Self { meters }
    }
}

#[napi]
impl Meters {
    /// Whether this runtime exports metrics. Fixed for the provider's lifetime.
    #[napi(getter)]
    pub fn enabled(&self) -> bool {
        self.meters.enabled()
    }

    /// Registers an instrument. One identical to another shares its
    /// aggregation; every instrument records nothing when metrics are not
    /// exported.
    #[napi]
    pub fn instrument(&self, opts: InstrumentOptions) -> napi::Result<Instrument> {
        let kind = match opts.kind {
            0 => InstrumentKind::Counter,
            1 => InstrumentKind::UpDownCounter,
            2 => InstrumentKind::Histogram,
            3 => InstrumentKind::Gauge,
            4 => InstrumentKind::ObservableCounter,
            5 => InstrumentKind::ObservableUpDownCounter,
            6 => InstrumentKind::ObservableGauge,
            other => return Err(invalid_arg(format!("unknown instrument kind {other}"))),
        };
        let number = match opts.number {
            0 => NumberKind::I64,
            1 => NumberKind::U64,
            2 => NumberKind::F64,
            other => return Err(invalid_arg(format!("unknown number type {other}"))),
        };
        let mut scope = InstrumentationScope::builder(opts.scope_name);
        if let Some(version) = opts.scope_version.filter(|v| !v.is_empty()) {
            scope = scope.with_version(version);
        }
        if let Some(url) = opts.scope_schema_url.filter(|u| !u.is_empty()) {
            scope = scope.with_schema_url(url);
        }
        let d = InstrumentDescriptor {
            kind,
            number,
            name: opts.name,
            unit: opts.unit.unwrap_or_default(),
            description: opts.description.unwrap_or_default(),
            boundaries: opts.boundaries,
        };
        Ok(Instrument {
            inner: self.meters.instrument(scope.build(), &d),
        })
    }

    /// Adds this JS thread's collector, which a collection calls on the
    /// thread's event loop with a [`CollectReply`] to send every
    /// observation of the thread's observable instruments with. Does not
    /// keep the thread alive.
    #[napi(ts_args_type = "collect: (reply: CollectReply) => void")]
    pub fn add_collector(&self, env: Env, collect: JsFunction) -> napi::Result<()> {
        let mut tsfn: ThreadsafeFunction<CollectReply, ErrorStrategy::Fatal> = collect
            .create_threadsafe_function(0, |ctx: ThreadSafeCallContext<CollectReply>| {
                Ok(vec![ctx.value])
            })?;
        tsfn.unref(&env)?;
        lock(&COLLECTORS).push(Arc::new(ThreadCollector::new(Box::new(tsfn))));
        static SET: Once = Once::new();
        SET.call_once(|| self.meters.set_collector(collect_all));
        Ok(())
    }
}

/// A registered instrument.
#[napi]
pub struct Instrument {
    inner: HostInstrument,
}

#[napi]
impl Instrument {
    /// Identifies an observable instrument's observations.
    #[napi(getter)]
    pub fn id(&self) -> u32 {
        self.inner.id()
    }

    /// Records `value` with `attrs`, a JSON object's text, taken in the
    /// span `span` (a 25-byte context). A measurement the instrument cannot
    /// take is dropped.
    #[napi(ts_args_type = "value: number, attrs?: string, span?: Buffer")]
    pub fn record(
        &self,
        env: Env,
        value: f64,
        attrs: Option<JsUnknown>,
        span: Option<JsUnknown>,
    ) -> napi::Result<()> {
        let span = match &span {
            Some(span) => buffer(&env, span).and_then(SpanContext::from_bytes),
            None => None,
        };
        let value = NumberValue::F64(value);
        match attrs {
            Some(attrs) => with_utf8(&env, &attrs, |attrs| {
                self.inner
                    .record(value, Attributes::Encoded(attrs), span.as_ref())
            }),
            None => {
                self.inner
                    .record(value, Attributes::Encoded(&[]), span.as_ref());
                Ok(())
            }
        }
    }
}

/// How large an attributes text is read without allocating.
const STACK_TEXT: usize = 512;

/// Calls `f` with the UTF-8 bytes of `value`, a string; with none for
/// anything else.
fn with_utf8(env: &Env, value: &JsUnknown, f: impl FnOnce(&[u8])) -> napi::Result<()> {
    let (env, value) = (env.raw(), unsafe { value.raw() });
    let mut stack = [0u8; STACK_TEXT];
    let mut len = 0usize;
    // SAFETY: `stack` is writable for its length; napi writes at most its
    // length less one bytes, then a NUL.
    let status = unsafe {
        sys::napi_get_value_string_utf8(
            env,
            value,
            stack.as_mut_ptr().cast(),
            stack.len(),
            &mut len,
        )
    };
    match status {
        sys::Status::napi_ok => {}
        sys::Status::napi_string_expected => {
            f(&[]);
            return Ok(());
        }
        status => return Err(napi::Error::new(Status::from(status), "reading attributes")),
    }
    // A character that does not fit is left out whole: up to 4 bytes.
    if len + 4 < STACK_TEXT {
        f(&stack[..len]);
        return Ok(());
    }
    // Possibly cut short: read its length, then all of it.
    // SAFETY: a null buffer asks for the length alone.
    let status =
        unsafe { sys::napi_get_value_string_utf8(env, value, std::ptr::null_mut(), 0, &mut len) };
    if status != sys::Status::napi_ok {
        return Err(napi::Error::new(Status::from(status), "reading attributes"));
    }
    let mut heap = vec![0u8; len + 1];
    // SAFETY: `heap` is writable for its length.
    let status = unsafe {
        sys::napi_get_value_string_utf8(env, value, heap.as_mut_ptr().cast(), heap.len(), &mut len)
    };
    if status != sys::Status::napi_ok {
        return Err(napi::Error::new(Status::from(status), "reading attributes"));
    }
    f(&heap[..len]);
    Ok(())
}

/// The bytes of `value`, a Buffer of a span context's length; none for
/// anything else.
fn buffer<'a>(env: &Env, value: &'a JsUnknown) -> Option<&'a [u8]> {
    let mut data = std::ptr::null_mut();
    let mut len = 0usize;
    // SAFETY: both out pointers are writable.
    let status = unsafe { sys::napi_get_buffer_info(env.raw(), value.raw(), &mut data, &mut len) };
    if status != sys::Status::napi_ok || data.is_null() || len != CONTEXT_BYTES_LEN {
        return None;
    }
    // SAFETY: napi reported `len` readable bytes at `data`, which `value`
    // keeps alive while borrowed.
    Some(unsafe { std::slice::from_raw_parts(data.cast::<u8>(), len) })
}

/// Every JS thread's collector.
static COLLECTORS: Mutex<Vec<Arc<ThreadCollector>>> = Mutex::new(Vec::new());

/// How long a collection waits for the JS threads' replies, within the
/// time it waits for the host.
const COLLECT_WITHIN: Duration = COLLECT_TIMEOUT.saturating_sub(Duration::from_millis(100));

struct ThreadCollector {
    call: Box<dyn Call>,
    /// Called and not replied: not called again until it has.
    busy: Arc<AtomicBool>,
    /// Its thread has exited.
    closed: AtomicBool,
    /// Its last reply in time, standing in for a collection it misses: a
    /// series summed across threads does not drop, as a restart would.
    last: Mutex<Batch>,
}

impl ThreadCollector {
    fn new(call: Box<dyn Call>) -> Self {
        Self {
            call,
            busy: Arc::new(AtomicBool::new(false)),
            closed: AtomicBool::new(false),
            last: Mutex::new(Batch::new()),
        }
    }
}

/// Queues a call of a JS thread's collector.
trait Call: Send + Sync {
    /// [`Status::Ok`] when queued; otherwise `reply` may be leaked,
    /// never dropped.
    fn queue(&self, reply: CollectReply) -> Status;
}

impl Call for ThreadsafeFunction<CollectReply, ErrorStrategy::Fatal> {
    fn queue(&self, reply: CollectReply) -> Status {
        self.call(reply, ThreadsafeFunctionCallMode::NonBlocking)
    }
}

/// One JS thread's observations.
type Batch = Vec<(u32, f64, String)>;

/// A reply: the index of the collector called, and its observations.
type Reply = (usize, Batch);

/// Calls each JS thread's collector and records the observations of those
/// replying in time.
fn collect_all(out: &mut Observations) {
    for (id, value, attrs) in gather(&COLLECTORS, COLLECT_WITHIN) {
        out.observe(
            id,
            NumberValue::F64(value),
            Attributes::Encoded(attrs.as_bytes()),
        );
    }
}

/// Calls each of `collectors`, merging the observations of those replying
/// within `within` with the last replies of those not.
fn gather(collectors: &Mutex<Vec<Arc<ThreadCollector>>>, within: Duration) -> Batch {
    let deadline = Instant::now() + within;
    let collectors = {
        let mut list = lock(collectors);
        list.retain(|c| !c.closed.load(Ordering::Acquire));
        list.clone()
    };
    let (tx, rx) = mpsc::channel::<Reply>();
    let mut pending = vec![false; collectors.len()];
    for (i, c) in collectors.iter().enumerate() {
        if c.busy.swap(true, Ordering::AcqRel) {
            continue;
        }
        let reply = CollectReply {
            index: i,
            deadline,
            tx: Mutex::new(Some(tx.clone())),
            busy: c.busy.clone(),
        };
        match c.call.queue(reply) {
            Status::Ok => pending[i] = true,
            status => {
                // Not queued: never replied.
                c.busy.store(false, Ordering::Release);
                if status == Status::Closing {
                    c.closed.store(true, Ordering::Release);
                }
            }
        }
    }
    drop(tx);
    let mut batches: Vec<Option<Batch>> = collectors.iter().map(|_| None).collect();
    while pending.contains(&true) {
        let Ok((i, batch)) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        else {
            log::warn!(
                "metrics: a JavaScript thread did not run its observable callbacks within {within:?}; collecting without its observations"
            );
            break;
        };
        if !std::mem::replace(&mut pending[i], false) {
            continue;
        }
        *lock(&collectors[i].last) = batch.clone();
        batches[i] = Some(batch);
    }
    let batches = batches
        .into_iter()
        .zip(&collectors)
        .filter_map(|(batch, c)| {
            batch.or_else(|| (!c.closed.load(Ordering::Acquire)).then(|| lock(&c.last).clone()))
        });
    merge(batches)
}

/// Each series' observation, in the order first observed: within a
/// thread's batch its last, across batches their sum.
fn merge(batches: impl IntoIterator<Item = Batch>) -> Batch {
    let mut out: Batch = Vec::new();
    let mut at: HashMap<(u32, String), usize> = HashMap::new();
    for batch in batches {
        let mut own: HashMap<usize, f64> = HashMap::new();
        for (id, value, attrs) in batch {
            let i = *at.entry((id, attrs)).or_insert_with_key(|(id, attrs)| {
                out.push((*id, 0.0, attrs.clone()));
                out.len() - 1
            });
            own.insert(i, value);
        }
        for (i, value) in own {
            out[i].1 += value;
        }
    }
    out
}

/// What a JS thread's collector replies with, once.
#[napi]
pub struct CollectReply {
    index: usize,
    deadline: Instant,
    tx: Mutex<Option<mpsc::Sender<Reply>>>,
    busy: Arc<AtomicBool>,
}

/// How much earlier than its collection's deadline a reply is due.
const SEND_MARGIN: Duration = Duration::from_millis(20);

#[napi]
impl CollectReply {
    /// The milliseconds left to send in: the collection goes on without
    /// what is sent later.
    #[napi(getter)]
    pub fn timeout(&self) -> f64 {
        let left = self.deadline.saturating_duration_since(Instant::now());
        left.saturating_sub(SEND_MARGIN).as_secs_f64() * 1000.0
    }

    /// Sends the thread's observations: the `i`th is `values[i]` for the
    /// observable instrument `ids[i]`, with the attributes `attrs[i]`, a
    /// JSON object's text. Later calls do nothing.
    #[napi]
    pub fn send(&self, ids: Vec<u32>, values: Vec<f64>, attrs: Vec<String>) {
        let batch = ids
            .into_iter()
            .zip(values)
            .zip(attrs)
            .map(|((id, value), attrs)| (id, value, attrs))
            .collect();
        self.reply(batch);
    }
}

impl CollectReply {
    fn reply(&self, batch: Batch) {
        if let Some(tx) = lock(&self.tx).take() {
            _ = tx.send((self.index, batch));
            self.busy.store(false, Ordering::Release);
        }
    }
}

impl Drop for CollectReply {
    /// Never sent: replies with nothing.
    fn drop(&mut self) {
        self.reply(Vec::new());
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn invalid_arg(msg: String) -> napi::Error {
    napi::Error::new(Status::InvalidArg, msg)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;

    /// A collector answering its `n`th call (from 0) with `answer`.
    struct Fake<F> {
        calls: AtomicUsize,
        answer: F,
    }

    impl<F: Fn(usize, CollectReply) -> Status + Send + Sync> Call for Arc<Fake<F>> {
        fn queue(&self, reply: CollectReply) -> Status {
            (self.answer)(self.calls.fetch_add(1, Ordering::Relaxed), reply)
        }
    }

    /// One fake collector, and the collector list holding it.
    fn collectors<F: Fn(usize, CollectReply) -> Status + Send + Sync + 'static>(
        answer: F,
    ) -> (Arc<Fake<F>>, Mutex<Vec<Arc<ThreadCollector>>>) {
        let fake = Arc::new(Fake {
            calls: AtomicUsize::new(0),
            answer,
        });
        let list = vec![Arc::new(ThreadCollector::new(Box::new(fake.clone())))];
        (fake, Mutex::new(list))
    }

    const WITHIN: Duration = Duration::from_millis(50);

    fn observe(reply: CollectReply, value: f64) -> Status {
        reply.send(vec![0], vec![value], vec![String::new()]);
        Status::Ok
    }

    #[test]
    fn a_dropped_reply_answers_with_nothing() {
        let (fake, list) = collectors(|_, reply| {
            drop(reply);
            Status::Ok
        });
        let start = Instant::now();
        assert_eq!(gather(&list, WITHIN), Batch::new());
        assert!(start.elapsed() < WITHIN);
        assert_eq!(gather(&list, WITHIN), Batch::new());
        assert_eq!(fake.calls.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn a_closing_thread_is_left_out() {
        let (fake, list) = collectors(|_, _| Status::Closing);
        assert_eq!(gather(&list, WITHIN), Batch::new());
        assert_eq!(gather(&list, WITHIN), Batch::new());
        assert_eq!(fake.calls.load(Ordering::Relaxed), 1);
        assert!(lock(&list).is_empty());
    }

    #[test]
    fn a_call_not_queued_is_made_again() {
        let (fake, list) = collectors(|n, reply| match n {
            0 => {
                // napi leaks the call's data.
                std::mem::forget(reply);
                Status::GenericFailure
            }
            _ => observe(reply, 1.0),
        });
        assert_eq!(gather(&list, WITHIN), Batch::new());
        assert_eq!(gather(&list, WITHIN), vec![(0, 1.0, String::new())]);
        assert_eq!(fake.calls.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn a_missed_collection_takes_the_threads_last_reply() {
        let fake = |answer: fn(usize, CollectReply) -> Status| {
            Arc::new(Fake {
                calls: AtomicUsize::new(0),
                answer,
            })
        };
        let steady = fake(|_, reply| observe(reply, 2.0));
        let slow = fake(|n, reply| match n {
            0 => observe(reply, 40.0),
            1 => {
                std::mem::forget(reply);
                Status::Ok
            }
            _ => Status::Closing,
        });
        let list = Mutex::new(vec![
            Arc::new(ThreadCollector::new(Box::new(steady))),
            Arc::new(ThreadCollector::new(Box::new(slow.clone()))),
        ]);
        assert_eq!(gather(&list, WITHIN), vec![(0, 42.0, String::new())]);
        // Missed: its last reply stands in.
        assert_eq!(gather(&list, WITHIN), vec![(0, 42.0, String::new())]);
        // Busy: missed again.
        assert_eq!(gather(&list, WITHIN), vec![(0, 42.0, String::new())]);
        assert_eq!(slow.calls.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn a_closing_threads_last_reply_is_dropped() {
        let (_, list) = collectors(|n, reply| match n {
            0 => observe(reply, 1.0),
            _ => Status::Closing,
        });
        assert_eq!(gather(&list, WITHIN), vec![(0, 1.0, String::new())]);
        assert_eq!(gather(&list, WITHIN), Batch::new());
    }

    #[test]
    fn a_late_reply_is_dropped() {
        let late = Arc::new(Mutex::new(None));
        let (fake, list) = collectors({
            let late = late.clone();
            move |n, reply| match n {
                0 => {
                    *lock(&late) = Some(reply);
                    Status::Ok
                }
                _ => observe(reply, 2.0),
            }
        });
        assert_eq!(gather(&list, WITHIN), Batch::new());
        // Not replied: not called.
        assert_eq!(gather(&list, WITHIN), Batch::new());
        assert_eq!(fake.calls.load(Ordering::Relaxed), 1);
        observe(lock(&late).take().unwrap(), 1.0);
        assert_eq!(gather(&list, WITHIN), vec![(0, 2.0, String::new())]);
        assert_eq!(fake.calls.load(Ordering::Relaxed), 2);
    }

    fn batch(items: &[(u32, f64, &str)]) -> Batch {
        items
            .iter()
            .map(|&(id, value, attrs)| (id, value, attrs.to_owned()))
            .collect()
    }

    #[test]
    fn a_reply_is_due_before_the_deadline() {
        let reply = |deadline| CollectReply {
            index: 0,
            deadline,
            tx: Mutex::new(None),
            busy: Arc::new(AtomicBool::new(true)),
        };
        let timeout = reply(Instant::now() + Duration::from_millis(500)).timeout();
        assert!(timeout > 400.0 && timeout <= 480.0, "{timeout}");
        assert_eq!(reply(Instant::now()).timeout(), 0.0);
    }

    #[test]
    fn merge_sums_a_series_across_threads() {
        let merged = merge([
            batch(&[(0, 7.0, r#"{"q":"a"}"#), (1, 40.0, "")]),
            batch(&[
                (1, 2.0, ""),
                (0, 5.0, r#"{"q":"a"}"#),
                (0, 1.0, r#"{"q":"b"}"#),
            ]),
        ]);
        assert_eq!(
            merged,
            batch(&[
                (0, 12.0, r#"{"q":"a"}"#),
                (1, 42.0, ""),
                (0, 1.0, r#"{"q":"b"}"#)
            ])
        );
    }

    #[test]
    fn merge_keeps_a_threads_last_observation_of_a_series() {
        let merged = merge([
            batch(&[(0, 1.0, ""), (0, 3.0, "")]),
            batch(&[(0, 10.0, "")]),
        ]);
        assert_eq!(merged, batch(&[(0, 13.0, "")]));
    }
}
