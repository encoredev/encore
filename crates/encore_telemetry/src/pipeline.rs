//! The telemetry pipeline: the OTel trace API and payload events,
//! implemented over OTLP items queued for an exporter.

use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::SystemTime;

use opentelemetry::trace::{
    Event, Link, SpanBuilder, SpanContext, SpanId, SpanKind, Status, TraceContextExt, TraceFlags,
    TraceId, TraceState,
};
use opentelemetry::{Context, InstrumentationScope, KeyValue};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::batch::BatchConfig;
use super::encode::{finished_span, log_record, Item, LogItem, SpanData, SpanItem};
use super::export::{CollectingExporter, Exporter};
use super::ids::{mono_nanos, random_span_id, random_trace_id, unix_nanos, wall_clock_nanos};
use super::limits::Limits;
use super::logs::{current_trace_context, LogRecord};
use super::resource::Resource;
use super::sampling::{HeadSampler, TraceRoot};
use super::semconv;

/// The instrumentation scope of SDK spans and payload events.
pub const SCOPE_NAME: &str = crate::scope::SDK;

const MAX_INTERNED_SCOPES: usize = 256;

/// The per-process telemetry pipeline, an OTel [`TracerProvider`]. Spans and
/// payload events queue separately, each drained by its own export worker.
/// Cheap to clone.
///
/// [`TracerProvider`]: opentelemetry::trace::TracerProvider
#[derive(Debug, Clone)]
pub struct Pipeline {
    inner: Arc<Inner>,
    payload_scope: Arc<InstrumentationScope>,
}

#[derive(Debug)]
struct Inner {
    spans: Sink,
    payloads: Sink,
    resource: Resource,
    sdk_scope: Arc<InstrumentationScope>,
    /// Host scopes, interned up to [`MAX_INTERNED_SCOPES`].
    scopes: std::sync::Mutex<Vec<Arc<InstrumentationScope>>>,
    limits: Limits,
    /// Decides the traces this process roots.
    head: HeadSampler,
    /// Where the workers export, which counts its own drops.
    exporter: Option<WorkerExporter>,
    dropped: AtomicU64,
    closed: AtomicBool,
    shutdown: CancellationToken,
    workers: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// What every span started in a context gets of it, if set.
    context_attributes: std::sync::OnceLock<ContextAttributesHook>,
}

struct ContextAttributesHook(ContextAttributes);

impl std::fmt::Debug for ContextAttributesHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ContextAttributes")
    }
}

/// The attributes a span gets of the context it starts in: the runtime's
/// Request Context fields declared with `trace`.
pub type ContextAttributes = Arc<dyn Fn(&Context) -> Vec<KeyValue> + Send + Sync>;

struct WorkerExporter(Arc<dyn Exporter>);

impl std::fmt::Debug for WorkerExporter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Exporter")
    }
}

#[derive(Debug)]
enum Sink {
    None,
    Queue(Queue),
    Collect(Arc<CollectingExporter>),
}

fn encore_scope(name: &'static str) -> Arc<InstrumentationScope> {
    Arc::new(
        InstrumentationScope::builder(name)
            .with_version(env!("CARGO_PKG_VERSION"))
            .build(),
    )
}

/// A queue to an export worker, and what wakes the worker early: enough
/// queued to fill the batch it is gathering. Otherwise the worker sleeps until
/// its batch's timeout, so recording an item does not wake it each time.
#[derive(Debug)]
struct Queue {
    tx: mpsc::Sender<Item>,
    wake: Arc<BatchWake>,
}

/// How a worker gathering a batch is woken once enough is queued to fill it.
#[derive(Debug)]
struct BatchWake {
    notify: tokio::sync::Notify,
    /// The items the worker's batch still needs; `usize::MAX` while it is
    /// not waiting for more.
    needed: std::sync::atomic::AtomicUsize,
}

impl Queue {
    /// A queue to a worker that batches as `cfg` says, and the worker's end.
    fn new(cfg: &BatchConfig) -> (Self, mpsc::Receiver<Item>, Arc<BatchWake>) {
        let (tx, rx) = mpsc::channel(cfg.queue_capacity.max(1));
        let wake = Arc::new(BatchWake {
            notify: tokio::sync::Notify::new(),
            needed: std::sync::atomic::AtomicUsize::new(usize::MAX),
        });
        (
            Queue {
                tx,
                wake: wake.clone(),
            },
            rx,
            wake,
        )
    }
}

impl Pipeline {
    /// A pipeline that records nothing, every trace it roots sampled. Spans
    /// still get IDs and clocks, so context propagates.
    pub fn noop() -> Self {
        Self::unexported(1.0)
    }

    /// A pipeline that exports nothing, for a process with no telemetry
    /// destination. Spans still get IDs, clocks, and the sampled flag `head`
    /// decides for the traces it roots, so context propagates.
    pub fn unexported(head: impl Into<HeadSampler>) -> Self {
        Self::with_sinks(
            Sink::None,
            Sink::None,
            None,
            Resource::default(),
            Limits::default(),
            head.into(),
        )
    }

    /// A pipeline exporting to `exporter` from workers on `handle`: spans
    /// batched per `batch`, payload events per `payload_batch`. `head`
    /// decides which traces it roots are recorded (see [`crate::sampling`]).
    pub fn start(
        resource: Resource,
        exporter: Arc<dyn Exporter>,
        handle: &tokio::runtime::Handle,
        limits: Limits,
        head: impl Into<HeadSampler>,
        batch: BatchConfig,
        payload_batch: BatchConfig,
    ) -> Self {
        let (spans, spans_rx, spans_wake) = Queue::new(&batch);
        let (payloads, payloads_rx, payloads_wake) = Queue::new(&payload_batch);
        let pipeline = Self::with_sinks(
            Sink::Queue(spans),
            Sink::Queue(payloads),
            Some(exporter.clone()),
            resource,
            limits,
            head.into(),
        );
        let worker = |rx, wake, cfg| {
            handle.spawn(run(
                rx,
                wake,
                exporter.clone(),
                pipeline.inner.resource.clone(),
                pipeline.inner.shutdown.clone(),
                cfg,
            ))
        };
        let workers = vec![
            worker(spans_rx, spans_wake, batch),
            worker(payloads_rx, payloads_wake, payload_batch),
        ];
        *pipeline.inner.workers.lock().expect("worker lock poisoned") = workers;
        pipeline
    }

    /// Stops intake for every clone, exports everything queued, and waits
    /// until the exporter delivered or dropped it. Later calls return at
    /// once.
    pub async fn shutdown(&self) {
        self.inner.closed.store(true, Ordering::Release);
        self.inner.shutdown.cancel();
        let workers =
            std::mem::take(&mut *self.inner.workers.lock().expect("worker lock poisoned"));
        for worker in workers {
            _ = worker.await;
        }
    }

    /// A pipeline that hands every item to the returned exporter
    /// synchronously, without a queue or worker.
    pub fn for_test() -> (Self, Arc<CollectingExporter>) {
        Self::for_test_with_head_ratio(1.0)
    }

    /// [`Self::for_test`] recording the traces it roots that `head`
    /// decides to: a ratio, or a [`HeadSampler`].
    pub fn for_test_with_head_ratio(
        head: impl Into<HeadSampler>,
    ) -> (Self, Arc<CollectingExporter>) {
        Self::for_test_with_resource(Resource::default(), head)
    }

    /// [`Self::for_test_with_head_ratio`] describing its process as
    /// `resource`.
    pub fn for_test_with_resource(
        resource: Resource,
        head: impl Into<HeadSampler>,
    ) -> (Self, Arc<CollectingExporter>) {
        let exporter = Arc::new(CollectingExporter::default());
        let pipeline = Self::with_sinks(
            Sink::Collect(exporter.clone()),
            Sink::Collect(exporter.clone()),
            None,
            resource,
            Limits::default(),
            head.into(),
        );
        (pipeline, exporter)
    }

    fn with_sinks(
        spans: Sink,
        payloads: Sink,
        exporter: Option<Arc<dyn Exporter>>,
        resource: Resource,
        limits: Limits,
        head: HeadSampler,
    ) -> Self {
        Pipeline {
            payload_scope: encore_scope(crate::scope::RUNTIME),
            inner: Arc::new(Inner {
                spans,
                payloads,
                resource,
                sdk_scope: encore_scope(SCOPE_NAME),
                scopes: std::sync::Mutex::new(Vec::new()),
                limits,
                head,
                exporter: exporter.map(WorkerExporter),
                dropped: AtomicU64::new(0),
                closed: AtomicBool::new(false),
                shutdown: CancellationToken::new(),
                workers: std::sync::Mutex::new(Vec::new()),
                context_attributes: std::sync::OnceLock::new(),
            }),
        }
    }

    /// Has every span the pipeline's tracers start in a context get the
    /// attributes `attributes` says of it, before the span's own, which win.
    /// Set once; later calls are ignored.
    pub fn set_context_attributes(&self, attributes: ContextAttributes) {
        let _ = self
            .inner
            .context_attributes
            .set(ContextAttributesHook(attributes));
    }

    /// Whether spans are dropped: they still get IDs and clocks.
    pub fn is_noop(&self) -> bool {
        matches!(self.inner.spans, Sink::None)
    }

    /// Whether payload events are exported: whenever spans are.
    pub fn exports_payloads(&self) -> bool {
        !matches!(self.inner.payloads, Sink::None)
    }

    pub fn resource(&self) -> &Resource {
        &self.inner.resource
    }

    pub fn limits(&self) -> &Limits {
        &self.inner.limits
    }

    /// What decides the traces this pipeline roots.
    pub fn head_sampler(&self) -> &HeadSampler {
        &self.inner.head
    }

    /// A tracer with the `encore.sdk` instrumentation scope.
    pub fn tracer(&self) -> Tracer {
        Tracer {
            pipeline: self.clone(),
            scope: self.inner.sdk_scope.clone(),
        }
    }

    /// A tracer with the instrumentation scope `name` and `version` (empty:
    /// none), for host spans.
    pub fn scoped_tracer(&self, name: &str, version: &str) -> Tracer {
        Tracer {
            pipeline: self.clone(),
            scope: self.scope(name, version),
        }
    }

    /// Uses `encore.sdk` rather than `encore.runtime` for this pipeline handle's payloads.
    pub fn with_sdk_payload_scope(mut self) -> Self {
        self.payload_scope = self.inner.sdk_scope.clone();
        self
    }

    /// Queues a payload event in its trace context, or the current span's.
    /// Dropped without a trace, or in an unsampled one.
    pub fn emit_payload_event(&self, mut record: LogRecord) {
        if matches!(self.inner.payloads, Sink::None) {
            return;
        }
        let Some(trace) = record.trace_context.or_else(current_trace_context) else {
            return;
        };
        if trace.trace_flags.is_some_and(|f| !f.is_sampled()) {
            return;
        }
        record.trace_context = Some(trace);
        record.event_name = Some(semconv::event::ENCORE_PAYLOAD.into());
        let record = log_record(record, wall_clock_nanos(), &self.inner.limits);
        self.inner.send(Item::Log(LogItem {
            scope: self.payload_scope.clone(),
            record,
        }));
    }

    /// The scope `name` and `version` (empty: none), interned.
    fn scope(&self, name: &str, version: &str) -> Arc<InstrumentationScope> {
        let version = (!version.is_empty()).then_some(version);
        let mut scopes = self.inner.scopes.lock().expect("scopes lock poisoned");
        let found = scopes
            .iter()
            .find(|s| s.name() == name && s.version() == version);
        match found {
            Some(s) => s.clone(),
            None => {
                let mut b = InstrumentationScope::builder(name.to_owned());
                if let Some(v) = version {
                    b = b.with_version(v.to_owned());
                }
                let s = Arc::new(b.build());
                if scopes.len() < MAX_INTERNED_SCOPES {
                    scopes.push(s.clone());
                }
                s
            }
        }
    }

    /// The number of items dropped: by a full queue of this pipeline, or by
    /// its exporter (see [`Exporter::dropped`]).
    pub fn dropped(&self) -> u64 {
        let exporter = self.inner.exporter.as_ref().map_or(0, |e| e.0.dropped());
        self.inner.dropped.load(Ordering::Relaxed) + exporter
    }
}

impl opentelemetry::trace::TracerProvider for Pipeline {
    type Tracer = Tracer;

    fn tracer_with_scope(&self, scope: InstrumentationScope) -> Tracer {
        Tracer {
            pipeline: self.clone(),
            scope: Arc::new(scope),
        }
    }
}

/// An OTel [`Tracer`] recording into a [`Pipeline`] under one
/// instrumentation scope. Cheap to clone.
///
/// [`Tracer`]: opentelemetry::trace::Tracer
#[derive(Debug, Clone)]
pub struct Tracer {
    pipeline: Pipeline,
    scope: Arc<InstrumentationScope>,
}

impl Tracer {
    pub fn pipeline(&self) -> &Pipeline {
        &self.pipeline
    }

    pub fn scope(&self) -> &InstrumentationScope {
        &self.scope
    }

    /// What a trace a span of the OTel API roots starts at: `endpoint` of
    /// the service the head sampler says this process hosts, else unknown.
    fn api_root<'a>(&'a self, endpoint: Option<&'a str>) -> TraceRoot<'a> {
        match self.pipeline.inner.head.service() {
            Some(service) => TraceRoot::Endpoint { service, endpoint },
            None => TraceRoot::Unknown,
        }
    }

    /// [`build_with_context`](opentelemetry::trace::Tracer::build_with_context),
    /// a new trace's sampled flag decided by the rule for `root`.
    pub fn build_with_root(
        &self,
        builder: SpanBuilder,
        parent_cx: &Context,
        root: TraceRoot<'_>,
    ) -> Span {
        let head = &self.pipeline.inner.head;
        self.build(builder, parent_cx, |trace_id| head.flags(trace_id, root))
    }

    /// [`build_with_context`](opentelemetry::trace::Tracer::build_with_context),
    /// a new trace sampled whatever the head sampler's rules say. Under a
    /// valid parent the span follows the parent's flags all the same.
    pub fn build_sampled(&self, builder: SpanBuilder, parent_cx: &Context) -> Span {
        self.build_with_sampling(builder, parent_cx, true)
    }

    /// A new trace with the chosen sampled bit, ignoring head rules.
    /// A valid parent still supplies its context and flags.
    pub fn build_with_sampling(
        &self,
        builder: SpanBuilder,
        parent_cx: &Context,
        sampled: bool,
    ) -> Span {
        self.build(builder, parent_cx, |_| {
            if sampled { TraceFlags::SAMPLED } else { TraceFlags::NOT_SAMPLED }
        })
    }

    fn build(
        &self,
        builder: SpanBuilder,
        parent_cx: &Context,
        new_trace_flags: impl FnOnce(TraceId) -> TraceFlags,
    ) -> Span {
        let now_unix = wall_clock_nanos();
        let now_mono = mono_nanos();
        // A supplied start time maps back onto the monotonic clock, so the
        // duration covers the time since that start.
        let (start_unix_nanos, start_mono_nanos) = match builder.start_time {
            None => (now_unix, now_mono),
            Some(t) => {
                let t = unix_nanos(t);
                (t, now_mono.saturating_sub(now_unix.saturating_sub(t)))
            }
        };
        let (ctx, parent_span_id) = start_context(parent_cx, new_trace_flags);
        let start = SpanStart {
            ctx,
            start_unix_nanos,
            start_mono_nanos,
        };
        let mut attrs = builder.attributes.unwrap_or_default();
        if let Some(hook) = self.pipeline.inner.context_attributes.get() {
            let inherited: Vec<_> = (hook.0)(parent_cx)
                .into_iter()
                .filter(|kv| !attrs.iter().any(|own| own.key == kv.key))
                .collect();
            if !inherited.is_empty() {
                attrs.splice(0..0, inherited);
            }
        }
        let data = SpanData {
            name: builder.name,
            kind: builder.span_kind,
            attrs,
            events: builder.events.unwrap_or_default(),
            links: builder.links.unwrap_or_default(),
            status: Status::Unset,
        };
        Span {
            tracer: self.clone(),
            start,
            parent_span_id,
            data,
            ended: false,
        }
    }

    fn send(&self, span: crate::otlp::trace::v1::Span) {
        self.pipeline.inner.send(Item::Span(SpanItem {
            scope: self.scope.clone(),
            span,
        }));
    }
}

impl opentelemetry::trace::Tracer for Tracer {
    type Span = Span;

    /// Starts a span under `parent_cx`. An unsampled span is non-recording
    /// but has IDs, so context propagates. A new trace is sampled by the
    /// rule for the endpoint of the service this process hosts (see
    /// [`HeadSampler::with_service`]).
    fn build_with_context(&self, builder: SpanBuilder, parent_cx: &Context) -> Span {
        let endpoint = root_endpoint(&builder, parent_cx);
        let root = self.api_root(endpoint.as_deref());
        self.build_with_root(builder, parent_cx, root)
    }
}

/// The context of a span started under `parent_cx`, and its parent's span ID:
/// a child of `parent_cx`'s span when it is valid (keeping its trace ID,
/// flags, and tracestate), otherwise the root of a new trace, its flags
/// from `new_trace_flags`.
fn start_context(
    parent_cx: &Context,
    new_trace_flags: impl FnOnce(TraceId) -> TraceFlags,
) -> (SpanContext, Option<SpanId>) {
    let parent = parent_cx.span();
    let parent = Some(parent.span_context()).filter(|c| c.is_valid());
    let (trace_id, flags, trace_state, parent_span_id) = match parent {
        Some(p) => (
            p.trace_id(),
            p.trace_flags(),
            p.trace_state().clone(),
            Some(p.span_id()),
        ),
        None => {
            let trace_id = random_trace_id();
            (trace_id, new_trace_flags(trace_id), TraceState::NONE, None)
        }
    };
    let ctx = SpanContext::new(trace_id, random_span_id(), flags, false, trace_state);
    (ctx, parent_span_id)
}

/// The endpoint a span built from `builder` names (`encore.endpoint.name`),
/// when it roots a trace.
// TODO: SDKs set `encore.endpoint.name` on the spans their API frameworks root.
fn root_endpoint(builder: &SpanBuilder, parent_cx: &Context) -> Option<String> {
    if parent_cx.span().span_context().is_valid() {
        return None;
    }
    let attrs = builder.attributes.as_ref()?;
    let attr = attrs
        .iter()
        .find(|kv| kv.key.as_str() == semconv::attr::ENCORE_ENDPOINT_NAME)?;
    match &attr.value {
        opentelemetry::Value::String(s) => Some(s.as_str().to_owned()),
        _ => None,
    }
}

/// A started span's identity and clocks: what a host keeps between start
/// and end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpanStart {
    pub ctx: SpanContext,
    pub start_unix_nanos: u64,
    /// Monotonic reading corresponding to `start_unix_nanos`; the duration
    /// is measured on the monotonic clock from here.
    pub start_mono_nanos: u64,
}

/// An OTel [`Span`] holding all its state; the pipeline keeps none. Ending
/// queues the finished span. Dropping ends it.
///
/// [`Span`]: opentelemetry::trace::Span
#[derive(Debug)]
pub struct Span {
    tracer: Tracer,
    start: SpanStart,
    parent_span_id: Option<SpanId>,
    data: SpanData,
    ended: bool,
}

impl Span {
    /// Hands the span to a host without ending it: the host ends it with
    /// [`Self::resume`].
    pub fn into_start(mut self) -> SpanStart {
        self.ended = true;
        self.start.clone()
    }

    /// A span started earlier and handed to a host with
    /// [`Self::into_start`], with the data the host recorded. `tracer` has
    /// the scope the span started under.
    #[allow(clippy::too_many_arguments)]
    pub fn resume(
        tracer: &Tracer,
        start: SpanStart,
        name: impl Into<Cow<'static, str>>,
        kind: SpanKind,
        parent_span_id: Option<SpanId>,
        attrs: Vec<KeyValue>,
        links: Vec<Link>,
        events: Vec<Event>,
        status: Status,
    ) -> Span {
        Span {
            tracer: tracer.clone(),
            start,
            parent_span_id,
            data: SpanData {
                name: name.into(),
                kind: Some(kind),
                attrs,
                events,
                links,
                status,
            },
            ended: false,
        }
    }

    pub fn start(&self) -> &SpanStart {
        &self.start
    }

    pub fn parent_span_id(&self) -> Option<SpanId> {
        self.parent_span_id
    }

    /// Ends the span at `end_unix_nanos`, or at the time the monotonic clock
    /// measured since start.
    fn finish(&mut self, end_unix_nanos: Option<u64>) {
        if self.ended {
            return;
        }
        self.ended = true;
        let pipeline = &self.tracer.pipeline;
        if pipeline.is_noop() || !self.start.ctx.is_sampled() {
            return;
        }
        let start = &self.start;
        let end_unix_nanos = end_unix_nanos.unwrap_or_else(|| {
            start
                .start_unix_nanos
                .saturating_add(mono_nanos().saturating_sub(start.start_mono_nanos))
        });
        let span = finished_span(
            &start.ctx,
            self.parent_span_id,
            start.start_unix_nanos,
            end_unix_nanos,
            std::mem::take(&mut self.data),
            &pipeline.inner.limits,
        );
        self.tracer.send(span);
    }
}

impl opentelemetry::trace::Span for Span {
    fn add_event_with_timestamp<T>(
        &mut self,
        name: T,
        timestamp: SystemTime,
        attributes: Vec<KeyValue>,
    ) where
        T: Into<Cow<'static, str>>,
    {
        if self.is_recording() {
            self.data
                .events
                .push(Event::new(name, timestamp, attributes, 0));
        }
    }

    fn span_context(&self) -> &SpanContext {
        &self.start.ctx
    }

    /// Whether the span is sampled and not ended.
    fn is_recording(&self) -> bool {
        !self.ended && self.start.ctx.is_sampled()
    }

    /// Sets `attribute`, replacing one with the same key.
    fn set_attribute(&mut self, attribute: KeyValue) {
        if !self.is_recording() {
            return;
        }
        match self.data.attrs.iter_mut().find(|a| a.key == attribute.key) {
            Some(existing) => *existing = attribute,
            None => self.data.attrs.push(attribute),
        }
    }

    /// Sets the status. `Ok` is final; `Unset` changes nothing.
    fn set_status(&mut self, status: Status) {
        if !self.is_recording() || self.data.status == Status::Ok || status == Status::Unset {
            return;
        }
        self.data.status = status;
    }

    fn update_name<T>(&mut self, new_name: T)
    where
        T: Into<Cow<'static, str>>,
    {
        if self.is_recording() {
            self.data.name = new_name.into();
        }
    }

    fn add_link(&mut self, span_context: SpanContext, attributes: Vec<KeyValue>) {
        if self.is_recording() && span_context.is_valid() {
            self.data.links.push(Link::new(span_context, attributes, 0));
        }
    }

    /// Ends the span, timed on the monotonic clock.
    fn end(&mut self) {
        self.finish(None);
    }

    fn end_with_timestamp(&mut self, timestamp: SystemTime) {
        self.finish(Some(unix_nanos(timestamp)));
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        self.finish(None);
    }
}

/// Unset on `Ok`, an error with the error's message on `Err`.
pub fn result_status<T, E: std::fmt::Display>(result: &Result<T, E>) -> Status {
    match result {
        Ok(_) => Status::Unset,
        Err(err) => Status::error(err.to_string()),
    }
}

impl Inner {
    fn send(&self, item: Item) {
        let sink = match item {
            Item::Span(_) => &self.spans,
            Item::Log(_) => &self.payloads,
        };
        match sink {
            Sink::None => {}
            Sink::Collect(exporter) => exporter.push(item),
            Sink::Queue(queue) => {
                if self.closed.load(Ordering::Acquire) {
                    return;
                }
                let tx = &queue.tx;
                if tx.try_send(item).is_ok() {
                    let queued = tx.max_capacity() - tx.capacity();
                    if queued >= queue.wake.needed.load(Ordering::SeqCst) {
                        queue.wake.notify.notify_one();
                    }
                } else {
                    let dropped = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
                    // Rate-limit the warning: log at powers of two.
                    if dropped.is_power_of_two() {
                        tracing::warn!("telemetry queue full: {dropped} items dropped so far");
                    }
                }
            }
        }
    }
}

/// Hands the exporter batches of up to `max_batch_items`, each waiting at
/// most `batch_timeout` after its first item. On shutdown exports everything
/// queued, flushes the exporter, and returns.
///
/// Only a batch's first item wakes the worker: then it sleeps until the
/// batch's timeout, taking what was queued meanwhile, unless `wake` says
/// enough to fill it is queued before that.
async fn run(
    mut rx: mpsc::Receiver<Item>,
    wake: Arc<BatchWake>,
    exporter: Arc<dyn Exporter>,
    resource: Resource,
    shutdown: CancellationToken,
    cfg: BatchConfig,
) {
    let max = cfg.max_batch_items.max(1);
    loop {
        let mut batch = Vec::new();
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            item = rx.recv() => match item {
                Some(item) => batch.push(item),
                None => break,
            },
        }
        let deadline = tokio::time::Instant::now() + cfg.batch_timeout;
        let mut stop = false;
        loop {
            // What was queued meanwhile, without waiting.
            while batch.len() < max {
                match rx.try_recv() {
                    Ok(item) => batch.push(item),
                    Err(mpsc::error::TryRecvError::Empty) => break,
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        stop = true;
                        break;
                    }
                }
            }
            if stop || batch.len() >= max {
                break;
            }
            // Said before looking again, so an item queued meanwhile either
            // is seen here or wakes the worker.
            let needed = max - batch.len();
            wake.needed.store(needed, Ordering::SeqCst);
            if rx.len() >= needed {
                continue;
            }
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => { stop = true; break; }
                () = wake.notify.notified() => {}
                _ = tokio::time::sleep_until(deadline) => {
                    while batch.len() < max {
                        match rx.try_recv() {
                            Ok(item) => batch.push(item),
                            Err(_) => break,
                        }
                    }
                    break;
                }
            }
        }
        wake.needed.store(usize::MAX, Ordering::SeqCst);
        exporter.export(&resource, batch);
        if stop {
            break;
        }
    }

    loop {
        let mut batch = Vec::new();
        while batch.len() < cfg.max_batch_items {
            match rx.try_recv() {
                Ok(item) => batch.push(item),
                Err(_) => break,
            }
        }
        if batch.is_empty() {
            break;
        }
        exporter.export(&resource, batch);
    }
    exporter.flush().await;
}
