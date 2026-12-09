//! Each delivery has its own trace linked to the publisher. Push processing
//! continues the transport trace; pull processing starts its own. Sampling
//! follows the force attribute, publisher's sampled bit, or head rules.
//! Provider authentication and broker permissions define the trust boundary.

// Without a provider nothing delivers messages, so the delivery machinery
// below goes unused.
#![cfg_attr(
    not(any(feature = "aws", feature = "gcp", feature = "local")),
    allow(dead_code)
)]

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;

use crate::redaction::{MessageRedactor, Payload, Redactor};
use futures::FutureExt;
use futures::future::Shared;
use opentelemetry::trace::{
    Link, Span as _, SpanContext, SpanKind, TraceContextExt as _, Tracer as _,
};
use opentelemetry::{Context as OtelContext, KeyValue};
use tokio_util::sync::CancellationToken;

use crate::api;
use crate::api::APIResult;
use crate::encore::runtime::v1 as pb;
use crate::log::LogFromRust;
use crate::names::EncoreName;
#[cfg(feature = "gcp")]
use crate::pubsub::gcp;
use crate::pubsub::noop::NoopCluster;
#[cfg(feature = "local")]
use crate::pubsub::nsq;
#[cfg(feature = "aws")]
use crate::pubsub::sqs_sns;
use crate::pubsub::{
    Cluster, Message, MessageData, MessageId, OutgoingMessage, SubName, Subscription,
    SubscriptionHandler, Topic, check_batch_size, noop,
};
use crate::reqctx;
use crate::resolver::{ResourceKind, ResourceResolver};
use crate::telemetry::propagation;
use crate::telemetry::semconv::{attr, value::encore_pubsub_provider};
use crate::telemetry::{self, Span, SpanContextExt, record_api_result, result_status};

use super::push_registry::PushHandlerRegistry;

/// Cached topic instances keyed by `(name, instance id)`.
type TopicCache = Arc<RwLock<HashMap<(EncoreName, String), Arc<TopicInner>>>>;
/// Cached subscription instances keyed by `(name, instance id)`.
type SubCache = Arc<RwLock<HashMap<(SubName, String), Arc<SubscriptionObj>>>>;

pub struct Manager {
    telemetry: telemetry::Pipeline,
    redactor: Arc<Redactor>,
    topic_cfg: HashMap<EncoreName, TopicConfig>,
    sub_cfg: HashMap<SubName, SubConfig>,
    publisher_id: xid::Id,

    /// Topic/subscription caches keyed by `(name, instance id)`. In `encore test`
    /// test mode several instances of one topic coexist (each isolated by a NSQ
    /// name suffix); otherwise only the "default" instance is used.
    topics: TopicCache,
    subs: SubCache,
    push_registry: PushHandlerRegistry,
    cancel: CancellationToken,

    /// Set in test mode: resolves topic/subscription instances on demand.
    resolver: Option<Arc<dyn ResourceResolver>>,
    /// The unique instance id used for name-only (`topic(name)`/`subscription`)
    /// access in test mode, so this process gets its own isolated instance.
    /// `None` outside test mode.
    implicit_instance: Option<String>,

    /// Which process of its service this is; `None` for one hosting no one
    /// service, which consumes every subscription it handles.
    process: Option<Process>,
    handler_check: HandlerCheck,
    /// Whether a handler's context has the propagation mark
    /// (`Telemetry.check_propagation`).
    check_propagation: bool,
    /// The Request Context fields the app declares: those declared with
    /// `pubsub` are the ones messages carry.
    reqctx_fields: reqctx::Fields,
}

/// How long after the app says it has started its subscriptions they are
/// checked for handlers: a handler registers as its subscribe call first
/// runs, which may be on another thread.
pub const CHECK_HANDLERS_AFTER_START: Duration = Duration::from_secs(1);

/// How long after the runtime starts its subscriptions are checked, for an
/// app that never says it has started them.
pub const CHECK_HANDLERS_AFTER_BOOT: Duration = Duration::from_secs(30);

/// Which process of its service this is: its main process, or one of its
/// Workers (parser ADR 0014). A subscription of the service is consumed only
/// in the process it is assigned to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Process {
    /// The service the process hosts.
    pub service: String,
    /// The Worker it runs; `None` for the service's main process.
    pub worker: Option<String>,
}

impl Process {
    /// Where `sub` is consumed when it is not in this process; `None` when
    /// it is. The rule covers the subscriptions of this process's service,
    /// and those whose service the config leaves empty, as some self-hosted
    /// configs do: they are taken to be this service's. Another service's
    /// subscription is not this rule's to refuse.
    fn consumer_elsewhere(&self, sub: &pb::PubSubSubscription) -> Option<Consumer> {
        if !sub.service_name.is_empty() && sub.service_name != self.service {
            return None;
        }
        let assigned = sub.worker.as_deref().filter(|w| !w.is_empty());
        (assigned != self.worker.as_deref()).then(|| match assigned {
            Some(worker) => Consumer::Worker(worker.to_string()),
            None => Consumer::Main,
        })
    }

    /// Whether `sub` is consumed in this process.
    fn consumes(&self, sub: &pb::PubSubSubscription) -> bool {
        self.consumer_elsewhere(sub).is_none()
    }
}

/// The process of a service a subscription is assigned to.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Consumer {
    Main,
    Worker(String),
}

impl std::fmt::Display for Consumer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Consumer::Main => f.write_str("consumed by the main process"),
            Consumer::Worker(worker) => write!(f, "assigned to worker {worker:?}"),
        }
    }
}

/// Warns of the subscriptions assigned to this process that have no
/// handler: nothing handles their messages, which pile up undelivered.
#[derive(Clone)]
struct HandlerCheck(Option<Arc<HandlerCheckInner>>);

struct HandlerCheckInner {
    /// The subscriptions of the process's service assigned to it.
    hosted: Vec<SubName>,
    subs: SubCache,
    /// Those warned of already.
    warned: Mutex<HashSet<SubName>>,
    handle: tokio::runtime::Handle,
}

impl HandlerCheck {
    /// Checks after `delay`, in the background.
    fn after(&self, delay: Duration) {
        let Some(inner) = self.0.clone() else {
            return;
        };
        inner.handle.clone().spawn(async move {
            tokio::time::sleep(delay).await;
            inner.check();
        });
    }
}

impl HandlerCheckInner {
    fn check(&self) {
        for name in self.newly_unhandled() {
            tracing::warn!(
                "subscription {:?} to topic {:?} has no handler: its messages are not being \
                 handled. Check that the code declaring it is part of the service, and that \
                 the app starts its subscriptions (encore.Start() in Go, \
                 await encore.start() in Python)",
                &*name.subscription,
                &*name.topic,
            );
        }
    }

    /// The hosted subscriptions without a handler not reported before.
    fn newly_unhandled(&self) -> Vec<SubName> {
        let subs = self.subs.read().unwrap_or_else(|e| e.into_inner());
        let handled: HashSet<&SubName> = subs
            .iter()
            .filter(|(_, sub)| sub.handler.get().is_some())
            .map(|((name, _), _)| name)
            .collect();
        let mut warned = self.warned.lock().unwrap_or_else(|e| e.into_inner());
        self.hosted
            .iter()
            .filter(|name| !handled.contains(name) && warned.insert((*name).clone()))
            .cloned()
            .collect()
    }
}

#[derive(Debug)]
pub struct TopicObj {
    inner: Arc<TopicInner>,
}

#[derive(Debug)]
struct TopicInner {
    name: EncoreName,
    telemetry: telemetry::Pipeline,
    provider: Option<&'static str>,
    imp: Arc<dyn Topic>,
    ordered: bool,
    message_redactor: MessageRedactor,
    reqctx_fields: reqctx::Fields,
}

impl TopicObj {
    /// Publishes a message with its attributes. An ordered topic's message
    /// needs an ordering key, which is not empty, and an unordered topic's
    /// cannot have one.
    pub fn publish(
        &self,
        payload: Vec<u8>,
        attrs: HashMap<String, String>,
        ordering_key: Option<String>,
    ) -> impl Future<Output = anyhow::Result<MessageId>> + 'static + use<> {
        self.inner.publish(payload, attrs, ordering_key)
    }

    /// Publishes up to [`MAX_BATCH_SIZE`](crate::pubsub::MAX_BATCH_SIZE)
    /// messages, answering with each one's id, or why it was not published,
    /// in the order given. Each is held to what [`publish`](Self::publish)
    /// holds a message to.
    ///
    /// It is not atomic. The messages of one ordering key are published in
    /// the order given, and once one of them fails the later ones are not
    /// published. No messages is no call. More than
    /// [`MAX_BATCH_SIZE`](crate::pubsub::MAX_BATCH_SIZE) is an error, and
    /// none of them is published.
    pub fn publish_batch(
        &self,
        messages: Vec<OutgoingMessage>,
    ) -> impl Future<Output = anyhow::Result<Vec<anyhow::Result<MessageId>>>> + 'static + use<>
    {
        self.inner.publish_batch(messages)
    }
}

const MAX_PAYLOAD_BYTES: usize = 64 * 1024;
const MAX_PUBLISH_PAYLOAD_BYTES: usize = 256 * 1024;
const MAX_PUBLISH_PAYLOAD_EVENTS: usize = 16;

fn record_payload(
    telemetry: &telemetry::Pipeline,
    ctx: &SpanContext,
    redactor: &MessageRedactor,
    raw: &[u8],
    max_bytes: usize,
    batch_index: Option<usize>,
) -> Option<usize> {
    use opentelemetry::logs::AnyValue;
    use telemetry::{Body, LogRecord, TraceContext};

    if raw.is_empty() || !ctx.is_sampled() || !telemetry.exports_payloads() {
        return None;
    }
    let Payload::Content { body, truncated } = redactor.record(raw, max_bytes) else {
        return None;
    };
    let size = body.len();
    let body = Body::Text(String::from_utf8(body).ok()?);
    let mut attrs = vec![
        (
            attr::ENCORE_PAYLOAD_KIND.into(),
            telemetry::semconv::value::encore_payload_kind::PUBSUB_MESSAGE.into(),
        ),
        (
            attr::ENCORE_PAYLOAD_TRUNCATED.into(),
            AnyValue::Boolean(truncated),
        ),
    ];
    if let Some(index) = batch_index {
        attrs.push((
            attr::ENCORE_PAYLOAD_PUBSUB_BATCH_INDEX.into(),
            (index as i64).into(),
        ));
    }
    telemetry.emit_payload_event(LogRecord {
        body: Some(body),
        attrs,
        trace_context: Some(TraceContext {
            trace_id: ctx.trace_id(),
            span_id: ctx.span_id(),
            trace_flags: Some(ctx.trace_flags()),
        }),
        ..Default::default()
    });
    Some(size)
}

impl TopicInner {
    pub fn publish(
        &self,
        payload: Vec<u8>,
        attrs: HashMap<String, String>,
        ordering_key: Option<String>,
    ) -> impl Future<Output = anyhow::Result<MessageId>> + 'static + use<> {
        let batch = self.publish_batch(vec![OutgoingMessage {
            payload,
            attrs,
            ordering_key,
        }]);
        async move { batch.await?.pop().expect("one answer for the one message") }
    }

    pub fn publish_batch(
        &self,
        messages: Vec<OutgoingMessage>,
    ) -> impl Future<Output = anyhow::Result<Vec<anyhow::Result<MessageId>>>> + 'static + use<>
    {
        let mut messages = messages;
        for msg in &mut messages {
            self.reqctx_fields.retain_published(&mut msg.attrs);
        }
        let parent = crate::test_data::current_context();
        let telemetry = self.telemetry.clone();
        let provider = self.provider;
        let inner = self.imp.clone();
        let name = self.name.clone();
        let ordered = self.ordered;
        let message_redactor = self.message_redactor.clone();
        async move {
            let count = messages.len();
            check_batch_size(count)?;
            if count == 0 {
                return Ok(Vec::new());
            }

            let mut span_attrs = vec![KeyValue::new(attr::ENCORE_PUBSUB_TOPIC, name.to_string())];
            if let Some(provider) = provider {
                span_attrs.push(KeyValue::new(attr::ENCORE_PUBSUB_PROVIDER, provider));
            }
            // A single publish is a publish of its message, not a batch.
            let single = count == 1;
            if !single {
                span_attrs.push(KeyValue::new(
                    attr::ENCORE_PUBSUB_BATCH_MESSAGE_COUNT,
                    count as i64,
                ));
            }
            let tracer = telemetry.tracer();
            let mut span = tracer
                .span_builder(format!("publish {name}"))
                .with_kind(PUBLISH_KIND)
                .with_attributes(span_attrs)
                .start_with_context(&tracer, &parent);

            // Each delivery links to the publish span.
            let ctx = span.span_context();
            let traceparent = ctx.to_traceparent();
            let tracestate = ctx.trace_state().header();

            // A message refused here keeps its place in the answers.
            let mut results: Vec<Option<anyhow::Result<MessageId>>> = Vec::with_capacity(count);
            let mut batch = Vec::with_capacity(count);
            let mut remaining_bytes = MAX_PUBLISH_PAYLOAD_BYTES;
            let mut remaining_events = MAX_PUBLISH_PAYLOAD_EVENTS;
            for (index, msg) in messages.into_iter().enumerate() {
                if let Err(err) = check_ordering_key(&name, ordered, msg.ordering_key.as_deref()) {
                    results.push(Some(Err(err)));
                    continue;
                }
                if remaining_bytes > 0
                    && remaining_events > 0
                    && let Some(size) = record_payload(
                        &telemetry,
                        ctx,
                        &message_redactor,
                        &msg.payload,
                        MAX_PAYLOAD_BYTES.min(remaining_bytes),
                        (!single).then_some(index),
                    )
                {
                    remaining_bytes -= size;
                    remaining_events -= 1;
                }
                let mut attrs = msg.attrs;
                attrs.insert(ATTR_TRACEPARENT.to_string(), traceparent.clone());
                if !tracestate.is_empty() {
                    attrs.insert(ATTR_TRACESTATE.to_string(), tracestate.clone());
                }
                results.push(None);
                batch.push((
                    MessageData {
                        attrs,
                        raw_body: msg.payload,
                    },
                    msg.ordering_key,
                ));
            }

            let mut published = if batch.is_empty() {
                Vec::new()
            } else if single {
                let (msg, key) = batch.pop().expect("the one message");
                vec![inner.publish(msg, key).await]
            } else {
                inner.publish_batch(batch).await
            }
            .into_iter();
            for slot in results.iter_mut().filter(|r| r.is_none()) {
                *slot = Some(published.next().unwrap_or_else(|| {
                    Err(anyhow::anyhow!(
                        "the provider did not answer for the message"
                    ))
                }));
            }
            let results: Vec<_> = results.into_iter().map(Option::unwrap).collect();

            let failed = results.iter().filter(|r| r.is_err()).count();
            if single {
                if let Ok(id) = &results[0] {
                    span.set_attribute(KeyValue::new(
                        attr::ENCORE_PUBSUB_MESSAGE_ID,
                        id.to_string(),
                    ));
                }
                span.set_status(result_status(&results[0]));
            } else if failed > 0 {
                span.set_status(opentelemetry::trace::Status::error(format!(
                    "{failed} of the {count} messages were not published"
                )));
            }
            span.end();
            Ok(results)
        }
    }
}

/// Refuses a message whose ordering key does not fit its topic. Each
/// provider reads an empty key its own way: GCP as no ordering, SNS FIFO not
/// at all, the local broker as a key like any other. So it is refused too.
fn check_ordering_key(name: &EncoreName, ordered: bool, key: Option<&str>) -> anyhow::Result<()> {
    match key {
        Some(key) => {
            anyhow::ensure!(
                ordered,
                "topic {name} is not ordered, so a message cannot have an ordering key"
            );
            anyhow::ensure!(!key.is_empty(), "the ordering key cannot be empty");
        }
        None => anyhow::ensure!(
            !ordered,
            "topic {name} is ordered, so a message needs an ordering key"
        ),
    }
    Ok(())
}

#[derive(Debug)]
pub struct SubscriptionObj {
    inner: Arc<dyn Subscription>,
    telemetry: telemetry::Pipeline,
    provider: Option<&'static str>,
    service: EncoreName,
    topic: EncoreName,
    subscription: EncoreName,
    ordered: bool,
    message_redactor: MessageRedactor,
    cancel: CancellationToken,
    /// Whether a handler's context has the propagation mark.
    check_propagation: bool,
    /// The Request Context fields the app declares.
    reqctx_fields: reqctx::Fields,
    /// Set when another process of the service consumes the subscription:
    /// subscribing here does nothing.
    elsewhere: Option<Consumer>,

    handler: OnceLock<Arc<SubHandler>>,
    subscribe_fut: OnceLock<Shared<SubscribeFut>>,
}

type SubscribeFut = Pin<Box<dyn Future<Output = APIResult<()>> + Send>>;

impl SubscriptionObj {
    /// The service this subscription belongs to.
    pub fn service(&self) -> &EncoreName {
        &self.service
    }

    /// The topic this subscription consumes.
    pub fn topic(&self) -> &EncoreName {
        &self.topic
    }

    /// The subscription's own name.
    pub fn subscription(&self) -> &EncoreName {
        &self.subscription
    }

    pub async fn subscribe(
        self: &Arc<Self>,
        handler: Arc<dyn SubscriptionHandler>,
    ) -> APIResult<()> {
        let h = self.handler.get_or_init(|| {
            Arc::new(SubHandler {
                obj: self.clone(),
                handlers: RwLock::new(Vec::new()),
                counter: AtomicUsize::new(0),
                in_flight: Arc::new(InFlightTracker::new()),
            })
        });
        h.add_handler(handler);

        self.subscribe_fut
            .get_or_init(|| {
                if let Some(consumer) = &self.elsewhere {
                    tracing::debug!(
                        "not subscribing to subscription {:?} to topic {:?} in this process: \
                         it is {consumer}",
                        &*self.subscription,
                        &*self.topic,
                    );
                }
                self.inner
                    .subscribe(h.clone(), self.cancel.child_token())
                    .shared()
            })
            .clone()
            .await
    }
}

#[derive(Debug)]
pub struct SubHandler {
    obj: Arc<SubscriptionObj>,
    handlers: RwLock<Vec<Arc<dyn SubscriptionHandler>>>,
    counter: AtomicUsize,
    in_flight: Arc<InFlightTracker>,
}

/// Tracks in-flight message handlers so we can wait for them to drain.
#[derive(Debug)]
pub(super) struct InFlightTracker {
    count: AtomicUsize,
    notify: tokio::sync::Notify,
}

impl InFlightTracker {
    pub(super) fn new() -> Self {
        Self {
            count: AtomicUsize::new(0),
            notify: tokio::sync::Notify::new(),
        }
    }

    /// Counts a message as in flight until the guard is dropped.
    pub(super) fn track(self: &Arc<Self>) -> InFlightGuard {
        self.acquire();
        InFlightGuard(self.clone())
    }

    // Ordering rationale:
    // - acquire: Relaxed — just a counter bump, no data to synchronize.
    //   If a spawned handler task hasn't been polled when drain() runs,
    //   drain may return early (count is still 0). This is safe: the
    //   handler never started and the broker redelivers the message.
    // - release: Release — ensures all handler work (message processing,
    //   ack/nack) is visible before the decrement.
    // - drain: Acquire — pairs with release's Release via release sequences.
    //   When drain sees 0, all handler side effects across all threads are
    //   guaranteed visible.

    fn acquire(&self) {
        self.count
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    fn release(&self) {
        if self
            .count
            .fetch_sub(1, std::sync::atomic::Ordering::Release)
            == 1
        {
            self.notify.notify_waiters();
        }
    }

    pub(super) async fn drain(&self) {
        loop {
            // IMPORTANT: create the Notified future BEFORE loading the count.
            //
            // Tokio's Notify works via a generation counter. Calling notified()
            // captures the current generation, so if notify_waiters() fires after
            // this line but before .await, the future observes the incremented
            // generation on its first poll and returns immediately.
            //
            // If we loaded count first and it raced with the final release()
            // decrement, we would miss the notification and park forever.
            let notified = self.notify.notified();
            if self.count.load(std::sync::atomic::Ordering::Acquire) == 0 {
                return;
            }
            notified.await;
        }
    }
}

/// Guard that releases the in-flight tracker on drop.
#[derive(Debug)]
pub(super) struct InFlightGuard(Arc<InFlightTracker>);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.release();
    }
}

type PubSubHandlerFuture = Pin<Box<dyn Future<Output = Result<(), api::Error>> + Send>>;

/// Guard that spawns the pubsub handler into a background task on cancellation,
/// ensuring the pubsub-message span always ends. On the normal path this is a no-op.
struct PubSubCancellationGuard {
    fut: Option<PubSubHandlerFuture>,
    info: Option<PubSubCancellationGuardInfo>,
    _in_flight: InFlightGuard,
}

struct PubSubCancellationGuardInfo {
    span: DeliverySpan,
}

impl PubSubCancellationGuard {
    /// Runs the handler to completion, disarming the guard, and returns its
    /// result with the span for the caller to end.
    async fn run(&mut self) -> (Result<(), api::Error>, Option<PubSubCancellationGuardInfo>) {
        let result = match self.fut.as_mut() {
            Some(fut) => std::future::poll_fn(|cx| fut.as_mut().poll(cx)).await,
            None => Err(api::Error::internal(anyhow::anyhow!(
                "handler already completed"
            ))),
        };
        self.fut = None;
        (result, self.info.take())
    }
}

impl Drop for PubSubCancellationGuard {
    fn drop(&mut self) {
        let Some(info) = self.info.take() else {
            return;
        };
        if let Some(fut) = self.fut.take() {
            // Take the in-flight guard so it moves into the spawned task,
            // keeping the counter incremented until the handler finishes.
            let in_flight = std::mem::replace(
                &mut self._in_flight,
                InFlightGuard(Arc::new(InFlightTracker::new())),
            );
            tokio::spawn(async move {
                let _in_flight = in_flight;
                let result = fut.await;
                info.span.end(&result);
            });
        }
    }
}

/// Message attribute carrying the publish span's W3C `traceparent`.
const ATTR_TRACEPARENT: &str = "encore_traceparent";
/// Message attribute carrying the publish span's W3C `tracestate`.
const ATTR_TRACESTATE: &str = "encore_tracestate";

const PUBLISH_KIND: SpanKind = SpanKind::Producer;
const PROCESS_KIND: SpanKind = SpanKind::Consumer;

const ATTR_FORCE_TRACE: &str = "encore_force_trace";

/// A delivery span linked to the publish span, when known.
struct DeliverySpan {
    span: Span,
    topic: EncoreName,
    subscription: EncoreName,
    message_id: MessageId,
    attempt: u32,
}

impl DeliverySpan {
    fn start(obj: &SubscriptionObj, msg: &Message, transport_parent: Option<SpanContext>) -> Self {
        let publisher = msg.data.attrs.get(ATTR_TRACEPARENT).and_then(|tp| {
            SpanContext::parse_traceparent(
                tp,
                msg.data.attrs.get(ATTR_TRACESTATE).map(String::as_str),
            )
        });
        let sampled = if msg.data.attrs.get(ATTR_FORCE_TRACE).map(String::as_str) == Some("true") {
            Some(true)
        } else {
            publisher.as_ref().map(SpanContext::is_sampled)
        };
        let links: Vec<Link> = publisher.into_iter().map(Link::with_context).collect();
        let mut attrs = vec![
            KeyValue::new(attr::ENCORE_PUBSUB_TOPIC, obj.topic.to_string()),
            KeyValue::new(
                attr::ENCORE_PUBSUB_SUBSCRIPTION,
                obj.subscription.to_string(),
            ),
            KeyValue::new(attr::ENCORE_PUBSUB_MESSAGE_ID, msg.id.to_string()),
            KeyValue::new(attr::ENCORE_PUBSUB_DELIVERY_ATTEMPT, msg.attempt as i64),
        ];
        if let Some(provider) = obj.provider {
            attrs.push(KeyValue::new(attr::ENCORE_PUBSUB_PROVIDER, provider));
        }
        // Under test, the test the message was published for: the delivery
        // is a trace of its own, and is found by the test's id as the rest
        // of what the test caused is. The field is among the message's only
        // where the process is told of it (`retain_delivered`).
        let test_field = format!("{}{}", reqctx::ATTRIBUTE_PREFIX, propagation::TEST_FIELD);
        if let Some(test) = msg
            .data
            .attrs
            .get(&test_field)
            .and_then(|value| reqctx::test_id_attribute(value))
        {
            attrs.push(test);
        }
        let tracer = obj.telemetry.tracer();
        let builder = tracer
            .span_builder(format!("process {}", obj.subscription))
            .with_kind(PROCESS_KIND)
            .with_attributes(attrs)
            .with_links(links);
        let root = telemetry::TraceRoot::Subscription {
            topic: &obj.topic,
            subscription: &obj.subscription,
        };
        // A transport parent already carries the sampling decision. Only
        // delivery roots use `sampled` or fall back to the head sampler.
        let parent = transport_parent
            .map(|parent| OtelContext::new().with_remote_span_context(parent))
            .unwrap_or_default();
        let span = match sampled {
            Some(sampled) => tracer.build_with_sampling(builder, &parent, sampled),
            None => tracer.build_with_root(builder, &parent, root),
        };
        DeliverySpan {
            span,
            topic: obj.topic.clone(),
            subscription: obj.subscription.clone(),
            message_id: msg.id.clone(),
            attempt: msg.attempt,
        }
    }

    fn ctx(&self) -> &SpanContext {
        self.span.span_context()
    }

    /// The context `msg`'s handler runs in: the span's, with the propagation
    /// mark when `mark`, `encore=rc` when the message carries Request Context
    /// fields, so the calls the handler makes carry it as a request's would.
    /// The span itself is recorded without it.
    fn handler_ctx(&self, mark: bool, msg: &Message) -> SpanContext {
        let ctx = self.ctx();
        if !mark {
            return ctx.clone();
        }
        let carries_context = msg
            .data
            .attrs
            .keys()
            .any(|k| propagation::is_context_attribute(k));
        let state = ctx
            .trace_state()
            .insert(propagation::MARK_KEY, propagation::mark(carries_context))
            .unwrap_or_else(|_| ctx.trace_state().clone());
        SpanContext::new(
            ctx.trace_id(),
            ctx.span_id(),
            ctx.trace_flags(),
            ctx.is_remote(),
            state,
        )
    }

    /// Ends the span with the handler's `result`, logging a failure under
    /// it: at ERROR on every attempt alike, as whether the provider retries
    /// the message is the provider's to decide.
    fn end(mut self, result: &Result<(), api::Error>) {
        if let Err(err) = result {
            self.log_failure(err);
        }
        record_api_result(&mut self.span, result);
        self.span.end();
    }

    fn log_failure(&self, err: &api::Error) {
        let fields = self.failure_fields(err);
        let _cx = OtelContext::new()
            .with_remote_span_context(self.ctx().clone())
            .attach();
        crate::log::root().error("subscription handler failed", Some(fields));
    }

    /// The fields of the line `err` logs: what names the delivery, and the
    /// error's `exception.*` attributes.
    fn failure_fields(&self, err: &api::Error) -> crate::log::Fields {
        let mut fields = crate::log::Fields::from([
            ("topic".into(), self.topic.to_string().into()),
            ("subscription".into(), self.subscription.to_string().into()),
            ("msg_id".into(), self.message_id.clone().into()),
            ("attempt".into(), self.attempt.into()),
        ]);
        fields.extend(
            telemetry::exception_attributes(err)
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.into())),
        );
        fields
    }
}

impl SubHandler {
    /// Whether the subscription's topic is ordered.
    #[cfg(feature = "aws")]
    pub(super) fn ordered(&self) -> bool {
        self.obj.ordered
    }

    fn add_handler(&self, h: Arc<dyn SubscriptionHandler>) {
        self.handlers.write().unwrap().push(h);
    }

    pub(super) fn handle_message(&self, msg: Message) -> PubSubHandlerFuture {
        self.handle_delivery(msg, None)
    }

    pub(super) fn handle_delivery(
        &self,
        mut msg: Message,
        transport_parent: Option<SpanContext>,
    ) -> PubSubHandlerFuture {
        // SNS FIFO groups an unordered exactly-once topic's messages by
        // publisher, so a provider's key is an ordering key only on an
        // ordered topic.
        if !self.obj.ordered {
            msg.ordering_key = None;
        }
        self.obj.reqctx_fields.retain_delivered(&mut msg.data.attrs);
        let obj = self.obj.clone();
        let next_handler = self.next_handler();
        let in_flight_guard = self.track();
        Box::pin(async move {
            let span = DeliverySpan::start(&obj, &msg, transport_parent);
            record_payload(
                &obj.telemetry,
                span.ctx(),
                &obj.message_redactor,
                &msg.data.raw_body,
                MAX_PAYLOAD_BYTES,
                None,
            );
            let logger = crate::log::root();
            logger.info("starting request", None);

            let msg = Arc::new(msg);

            // Build the handler future and wrap it in a guard that spawns it
            // into a background task if this future is cancelled. The message
            // payload is delivered as raw bytes (with attributes alongside);
            // deserialization is the handler's concern.
            let handler_fut: Pin<Box<dyn Future<Output = Result<(), api::Error>> + Send>> =
                next_handler
                    .handle_message(msg.clone(), span.handler_ctx(obj.check_propagation, &msg));

            let mut guard = PubSubCancellationGuard {
                fut: Some(handler_fut),
                info: Some(PubSubCancellationGuardInfo { span }),
                _in_flight: in_flight_guard,
            };

            let (result, info) = guard.run().await;

            logger.info("request completed", None);

            if let Some(info) = info {
                info.span.end(&result);
            }
            result
        })
    }

    /// Counts a message as in flight until the guard is dropped, and so also
    /// before it is handled and after: draining waits for it.
    pub(super) fn track(&self) -> InFlightGuard {
        self.in_flight.track()
    }

    /// Waits for all in-flight message handlers to complete.
    #[cfg(feature = "local")]
    pub(super) async fn drain_in_flight(&self) {
        self.in_flight.drain().await;
    }

    fn next_handler(&self) -> Arc<dyn SubscriptionHandler> {
        let handlers = self.handlers.read().unwrap();
        let n = handlers.len();
        // If we have a single handler, skip the increment and modulo steps.
        if n == 1 {
            return handlers[0].clone();
        }

        // Atomically increment the counter, and then get the next handler.
        let idx = self
            .counter
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        handlers[idx % n].clone()
    }
}

impl Manager {
    /// `process` is which process of its service this is, which decides the
    /// subscriptions it consumes; `None` for one hosting no one service.
    /// `check_handlers` is the runtime to check the subscriptions assigned
    /// to it for handlers on: see [`Manager::subscriptions_started`].
    pub fn new(
        telemetry: telemetry::Pipeline,
        clusters: Vec<pb::PubSubCluster>,
        redactor: Arc<Redactor>,
        resolver: Option<Arc<dyn ResourceResolver>>,
        instance_strategy: crate::resolver::InstanceStrategy,
        process: Option<Process>,
        check_handlers: Option<tokio::runtime::Handle>,
    ) -> Self {
        let (topic_cfg, sub_cfg) = make_cfg_maps(clusters);
        let implicit_instance = resolver
            .as_ref()
            .map(|_| instance_strategy.implicit_instance());
        let subs = SubCache::default();
        let checked = process.clone().zip(check_handlers);
        let handler_check = HandlerCheck(checked.map(|(process, handle)| {
            let mut hosted: Vec<SubName> = sub_cfg
                .iter()
                .filter(|(_, cfg)| {
                    cfg.cfg.service_name == process.service && process.consumes(&cfg.cfg)
                })
                .map(|(name, _)| name.clone())
                .collect();
            hosted
                .sort_by(|a, b| (&*a.topic, &*a.subscription).cmp(&(&*b.topic, &*b.subscription)));
            Arc::new(HandlerCheckInner {
                hosted,
                subs: subs.clone(),
                warned: Mutex::default(),
                handle,
            })
        }));
        handler_check.after(CHECK_HANDLERS_AFTER_BOOT);

        Self {
            publisher_id: xid::new(),
            telemetry,
            redactor,
            topic_cfg,
            sub_cfg,
            topics: Arc::default(),
            subs,
            push_registry: PushHandlerRegistry::default(),
            cancel: CancellationToken::new(),
            resolver,
            implicit_instance,
            process,
            handler_check,
            check_propagation: false,
            reqctx_fields: reqctx::Fields::default(),
        }
    }

    /// Gives the context each handler runs in the propagation mark when `on`
    /// (`encore_gateway` ADR 0003), as the edge marks the requests it hands
    /// services, so the run proxy and egress can tell the calls a handler
    /// makes lost their message's context. Off by default.
    pub fn with_propagation_check(mut self, on: bool) -> Self {
        self.check_propagation = on;
        self
    }

    /// Publishes messages with the Request Context fields `fields` declares
    /// with `pubsub`, and hands handlers only those of a delivered message.
    pub fn with_reqctx_fields(mut self, fields: reqctx::Fields) -> Self {
        self.reqctx_fields = fields;
        self
    }

    /// Says the app has started its subscriptions: shortly after, a warning
    /// is logged for each subscription assigned to this process that has no
    /// handler, as it is [`CHECK_HANDLERS_AFTER_BOOT`] after the runtime
    /// starts, for an app that never says so. Each is warned of once.
    pub fn subscriptions_started(&self) {
        self.handler_check.after(CHECK_HANDLERS_AFTER_START);
    }

    /// Returns the cancellation token for all subscriptions.
    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// Waits for all in-flight message handlers to complete.
    pub async fn drain(&self) {
        let subs = self.subs.read().expect("subs lock poisoned").clone();
        for sub in subs.values() {
            if let Some(handler) = sub.handler.get() {
                handler.in_flight.drain().await;
            }
        }
    }

    pub fn topic(&self, name: EncoreName) -> Option<TopicObj> {
        let instance = self.implicit_instance.as_deref().unwrap_or("default");
        self.topic_instance(name, instance)
    }

    /// Returns the given instance of the named topic, resolving (provisioning) it
    /// via the test-mode resolver on a cache miss.
    pub fn topic_instance(&self, name: EncoreName, instance_id: &str) -> Option<TopicObj> {
        let inner = self.topic_impl(name, instance_id)?;
        Some(TopicObj { inner })
    }

    /// Releases a topic instance (test mode).
    pub fn release_topic_instance(&self, name: &EncoreName, instance_id: &str) {
        self.topics
            .write()
            .unwrap()
            .remove(&(name.clone(), instance_id.to_string()));
        if let Some(resolver) = &self.resolver {
            resolver.release_instance(ResourceKind::PubSubTopic, name, instance_id);
        }
    }

    fn topic_impl(&self, name: EncoreName, instance_id: &str) -> Option<Arc<TopicInner>> {
        let key = (name.clone(), instance_id.to_string());
        if let Some(topic) = self.topics.read().unwrap().get(&key) {
            return Some(topic.clone());
        }

        let inner = if let Some(cfg) = self.topic_cfg.get(&name) {
            self.build_topic_inner(&name, cfg, self.redactor.topic(&name).publish_redactor())
        } else if let Some(resolver) = &self.resolver {
            match self.resolve_topic_cfg(resolver.as_ref(), &name, instance_id) {
                Some((cfg, redactor)) => self.build_topic_inner(&name, &cfg, redactor),
                None => self.noop_topic_inner(&name),
            }
        } else {
            self.noop_topic_inner(&name)
        };

        let inner = Arc::new(inner);
        self.topics.write().unwrap().insert(key, inner.clone());
        Some(inner)
    }

    fn build_topic_inner(
        &self,
        name: &EncoreName,
        cfg: &TopicConfig,
        message_redactor: MessageRedactor,
    ) -> TopicInner {
        let imp = cfg.cluster.topic(&cfg.cfg, self.publisher_id);
        TopicInner {
            name: name.clone(),
            imp,
            telemetry: self.telemetry.clone(),
            provider: cfg.provider,
            ordered: cfg.cfg.ordered,
            message_redactor,
            reqctx_fields: self.reqctx_fields.clone(),
        }
    }

    fn noop_topic_inner(&self, name: &EncoreName) -> TopicInner {
        TopicInner {
            name: name.clone(),
            imp: Arc::new(noop::NoopTopic),
            telemetry: self.telemetry.clone(),
            provider: None,
            ordered: false,
            message_redactor: MessageRedactor::default(),
            reqctx_fields: self.reqctx_fields.clone(),
        }
    }

    fn resolve_topic_cfg(
        &self,
        resolver: &dyn ResourceResolver,
        name: &EncoreName,
        instance_id: &str,
    ) -> Option<(TopicConfig, MessageRedactor)> {
        let delta = resolver
            .create_instance(ResourceKind::PubSubTopic, name, None, instance_id)
            .map_err(|e| tracing::error!("failed to resolve topic instance {name}: {e:#}"))
            .ok()?;
        let message_redactor = Redactor::from_runtime_config(&delta)
            .topic(name)
            .publish_redactor();
        let resources = delta.infra?.resources?;
        let (mut topic_cfg, _) = make_cfg_maps(resources.pubsub_clusters);
        Some((topic_cfg.remove(name)?, message_redactor))
    }

    pub fn subscription(&self, name: SubName) -> Option<Arc<SubscriptionObj>> {
        let instance = self.implicit_instance.as_deref().unwrap_or("default");
        self.subscription_instance(name, instance)
    }

    /// Returns the given instance of the named subscription, resolving it via the
    /// test-mode resolver on a cache miss.
    pub fn subscription_instance(
        &self,
        name: SubName,
        instance_id: &str,
    ) -> Option<Arc<SubscriptionObj>> {
        let key = (name.clone(), instance_id.to_string());
        if let Some(sub) = self.subs.read().unwrap().get(&key) {
            return Some(sub.clone());
        }

        let resolved_cfg;
        let cfg = if let Some(cfg) = self.sub_cfg.get(&name) {
            Some((
                cfg,
                self.redactor
                    .topic(&name.topic)
                    .delivery_redactor(&name.subscription),
            ))
        } else if let Some(resolver) = &self.resolver {
            resolved_cfg = self.resolve_sub_cfg(resolver.as_ref(), &name, instance_id);
            resolved_cfg
                .as_ref()
                .map(|(cfg, redactor)| (cfg, redactor.clone()))
        } else {
            None
        };

        let sub = {
            if let Some((cfg, message_redactor)) = cfg {
                let elsewhere = self.consumer_elsewhere(&cfg.cfg);
                // Another process of the service consumes it: nothing is set
                // up here, so it is not pulled, and a push for it is refused.
                let inner: Arc<dyn Subscription> = if elsewhere.is_some() {
                    Arc::new(noop::NoopSubscription)
                } else {
                    cfg.cluster.subscription(&cfg.cfg)
                };

                // If we have a push handler, register it.
                if let Some((sub_id, push_handler)) = inner.push_handler() {
                    self.push_registry.register(sub_id, push_handler);
                }

                let service = cfg.cfg.service_name.clone();
                Arc::new(SubscriptionObj {
                    inner,
                    telemetry: self.telemetry.clone(),
                    provider: cfg.provider,
                    service: service.into(),
                    topic: name.topic.clone(),
                    subscription: name.subscription.clone(),
                    ordered: cfg.ordered,
                    message_redactor,
                    cancel: self.cancel.child_token(),
                    check_propagation: self.check_propagation,
                    reqctx_fields: self.reqctx_fields.clone(),
                    elsewhere,
                    handler: OnceLock::new(),
                    subscribe_fut: Default::default(),
                })
            } else {
                let inner = Arc::new(noop::NoopSubscription);
                Arc::new(SubscriptionObj {
                    inner,
                    telemetry: self.telemetry.clone(),
                    provider: None,
                    topic: name.topic.clone(),
                    subscription: name.subscription.clone(),
                    ordered: false,
                    message_redactor: MessageRedactor::default(),

                    // We don't have a service if there is no sub config, but that's fine
                    // since it's only used by tracing, and a no-op subscription won't
                    // generate any traces.
                    service: "".into(),

                    cancel: self.cancel.child_token(),
                    check_propagation: false,
                    reqctx_fields: self.reqctx_fields.clone(),
                    elsewhere: None,
                    handler: OnceLock::new(),
                    subscribe_fut: Default::default(),
                })
            }
        };

        self.subs.write().unwrap().insert(key, sub.clone());

        Some(sub)
    }

    /// Releases a subscription instance (test mode).
    pub fn release_subscription_instance(&self, name: &SubName, instance_id: &str) {
        self.subs
            .write()
            .unwrap()
            .remove(&(name.clone(), instance_id.to_string()));
        if let Some(resolver) = &self.resolver {
            resolver.release_instance(
                ResourceKind::PubSubSubscription,
                &name.subscription,
                instance_id,
            );
        }
    }

    fn resolve_sub_cfg(
        &self,
        resolver: &dyn ResourceResolver,
        name: &SubName,
        instance_id: &str,
    ) -> Option<(SubConfig, MessageRedactor)> {
        let delta = resolver
            .create_instance(
                ResourceKind::PubSubSubscription,
                &name.topic,
                Some(&name.subscription),
                instance_id,
            )
            .map_err(|e| tracing::error!("failed to resolve subscription instance {name:?}: {e:#}"))
            .ok()?;
        let message_redactor = Redactor::from_runtime_config(&delta)
            .topic(&name.topic)
            .delivery_redactor(&name.subscription);
        let resources = delta.infra?.resources?;
        let (_, mut sub_cfg) = make_cfg_maps(resources.pubsub_clusters);
        Some((sub_cfg.remove(name)?, message_redactor))
    }

    /// Where `sub` is consumed when another process of the service consumes
    /// it; `None` when this one does.
    fn consumer_elsewhere(&self, sub: &pb::PubSubSubscription) -> Option<Consumer> {
        self.process.as_ref()?.consumer_elsewhere(sub)
    }

    /// The server pushed messages are delivered to this process through:
    /// the handlers of the push subscriptions set up, knowing the rest of
    /// those in the config assigned to this process, and stopping as the
    /// subscriptions do. A push for one assigned to another process is not
    /// found here.
    #[cfg(feature = "gcp")]
    pub(crate) fn push_server(&self) -> super::push_server::PushServer {
        let configured = self
            .sub_cfg
            .values()
            .filter(|sub| sub.cfg.push_only && self.consumer_elsewhere(&sub.cfg).is_none())
            .map(|sub| sub.cfg.rid.clone())
            .collect();
        super::push_server::PushServer::new(
            self.push_registry.clone(),
            configured,
            self.cancel.clone(),
        )
    }
}

#[derive(Debug)]
struct TopicConfig {
    cluster: Arc<dyn Cluster>,
    provider: Option<&'static str>,
    cfg: pb::PubSubTopic,
}

#[derive(Debug)]
struct SubConfig {
    cluster: Arc<dyn Cluster>,
    provider: Option<&'static str>,
    cfg: pb::PubSubSubscription,
    /// Whether the subscription's topic is ordered.
    ordered: bool,
}

/// Builds the topic/subscription config maps from the runtime config, which
/// carries everything the runtime needs (including the subscriptions' delivery
/// parameters). A topic or subscription name absent from the config resolves
/// to a no-op at lookup time.
fn make_cfg_maps(
    clusters: Vec<pb::PubSubCluster>,
) -> (
    HashMap<EncoreName, TopicConfig>,
    HashMap<SubName, SubConfig>,
) {
    let mut topic_map = HashMap::new();
    let mut sub_map = HashMap::new();

    for cluster_cfg in clusters {
        let cluster = new_cluster(&cluster_cfg);
        let provider = provider_name(&cluster_cfg);

        for topic_cfg in cluster_cfg.topics {
            topic_map.insert(
                topic_cfg.encore_name.clone().into(),
                TopicConfig {
                    cluster: cluster.clone(),
                    provider,
                    cfg: topic_cfg,
                },
            );
        }

        for sub_cfg in cluster_cfg.subscriptions {
            let name = SubName {
                topic: sub_cfg.topic_encore_name.clone().into(),
                subscription: sub_cfg.subscription_encore_name.clone().into(),
            };
            let topic = topic_map.get(&name.topic);
            let ordered = topic.is_some_and(|topic| topic.cfg.ordered);
            sub_map.insert(
                name,
                SubConfig {
                    cluster: cluster.clone(),
                    provider,
                    cfg: sub_cfg,
                    ordered,
                },
            );
        }
    }

    (topic_map, sub_map)
}

/// The `encore.pubsub.provider` value of a cluster.
fn provider_name(cluster: &pb::PubSubCluster) -> Option<&'static str> {
    use pb::pub_sub_cluster::Provider;
    match cluster.provider.as_ref()? {
        Provider::Gcp(_) => Some(encore_pubsub_provider::GCP_PUBSUB),
        Provider::Nsq(_) => Some(encore_pubsub_provider::NSQ),
        Provider::Aws(_) => Some(encore_pubsub_provider::AWS_SNS_SQS),
        Provider::Encore(_) | Provider::Azure(_) => None,
    }
}

fn new_cluster(cluster: &pb::PubSubCluster) -> Arc<dyn Cluster> {
    let Some(provider) = &cluster.provider else {
        tracing::error!("missing PubSub cluster provider: {}", cluster.rid);
        return Arc::new(NoopCluster);
    };

    match provider {
        #[cfg(feature = "gcp")]
        pb::pub_sub_cluster::Provider::Gcp(_) => return Arc::new(gcp::Cluster::new()),
        #[cfg(not(feature = "gcp"))]
        pb::pub_sub_cluster::Provider::Gcp(_) => {
            tracing::error!(
                "{}",
                crate::provider_not_compiled("GCP Pub/Sub topics", "`gcp`")
            );
        }
        #[cfg(feature = "local")]
        pb::pub_sub_cluster::Provider::Nsq(cfg) => {
            if cfg.hosts.is_empty() {
                tracing::error!("the NSQ cluster {} has no hosts", cluster.rid);
            } else {
                return Arc::new(nsq::Cluster::new(cfg.hosts.clone()));
            }
        }
        #[cfg(not(feature = "local"))]
        pb::pub_sub_cluster::Provider::Nsq(_) => {
            tracing::error!("{}", crate::provider_not_compiled("NSQ topics", "`local`"));
        }
        #[cfg(feature = "aws")]
        pb::pub_sub_cluster::Provider::Aws(_) => return Arc::new(sqs_sns::Cluster::new()),
        #[cfg(not(feature = "aws"))]
        pb::pub_sub_cluster::Provider::Aws(_) => {
            tracing::error!(
                "{}",
                crate::provider_not_compiled("SNS/SQS topics", "`aws`")
            );
        }
        pb::pub_sub_cluster::Provider::Encore(_) => {
            tracing::error!("Encore Cloud Pub/Sub not yet supported: {}", cluster.rid);
        }
        pb::pub_sub_cluster::Provider::Azure(_) => {
            tracing::error!("Azure Pub/Sub not yet supported: {}", cluster.rid);
        }
    }

    Arc::new(NoopCluster)
}

#[cfg(test)]
fn redactor_for(clusters: Vec<pb::PubSubCluster>) -> Arc<Redactor> {
    Arc::new(Redactor::from_runtime_config(&pb::RuntimeConfig {
        infra: Some(pb::Infrastructure {
            resources: Some(pb::infrastructure::Resources {
                pubsub_clusters: clusters,
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    }))
}

#[cfg(test)]
impl Manager {
    pub(crate) fn new_for_test(
        telemetry: telemetry::Pipeline,
        clusters: Vec<pb::PubSubCluster>,
        resolver: Option<Arc<dyn ResourceResolver>>,
        instance_strategy: crate::resolver::InstanceStrategy,
        process: Option<Process>,
        check_handlers: Option<tokio::runtime::Handle>,
    ) -> Self {
        let redactor = redactor_for(clusters.clone());
        Self::new(
            telemetry,
            clusters,
            redactor,
            resolver,
            instance_strategy,
            process,
            check_handlers,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pubsub::MAX_BATCH_SIZE;
    use futures::FutureExt;
    use std::sync::Arc;

    #[test]
    fn a_subscription_knows_whether_its_topic_is_ordered() {
        for ordered in [false, true] {
            let (_, subs) = make_cfg_maps(vec![pb::PubSubCluster {
                topics: vec![pb::PubSubTopic {
                    encore_name: "orders".into(),
                    ordered,
                    ..Default::default()
                }],
                subscriptions: vec![pb::PubSubSubscription {
                    topic_encore_name: "orders".into(),
                    subscription_encore_name: "process".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }]);
            let name = SubName {
                topic: "orders".into(),
                subscription: "process".into(),
            };
            assert_eq!(subs[&name].ordered, ordered);
        }
    }

    #[derive(Debug)]
    struct NoHandler;

    impl SubscriptionHandler for NoHandler {
        fn handle_message(
            &self,
            _msg: Arc<Message>,
            _span_ctx: SpanContext,
        ) -> Pin<Box<dyn Future<Output = Result<(), api::Error>> + Send + 'static>> {
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn subscriptions_of_the_service_without_a_handler_are_reported_once() {
        let sub = |name: &str, service: &str| pb::PubSubSubscription {
            topic_encore_name: "orders".into(),
            subscription_encore_name: name.into(),
            service_name: service.into(),
            ..Default::default()
        };
        let manager = Manager::new_for_test(
            telemetry::Pipeline::unexported(1.0),
            vec![pb::PubSubCluster {
                topics: vec![pb::PubSubTopic {
                    encore_name: "orders".into(),
                    ..Default::default()
                }],
                subscriptions: vec![
                    sub("process", "billing"),
                    sub("audit", "billing"),
                    sub("ship", "shipping"),
                ],
                ..Default::default()
            }],
            None,
            crate::resolver::InstanceStrategy::SharedDefault,
            Some(main_process("billing")),
            Some(tokio::runtime::Handle::current()),
        );
        let name = |s: &str| SubName {
            topic: "orders".into(),
            subscription: s.into(),
        };
        let process = manager.subscription(name("process")).expect("configured");
        let _ = process.subscribe(Arc::new(NoHandler)).now_or_never();

        let check = manager.handler_check.0.clone().expect("checked");
        assert_eq!(check.newly_unhandled(), [name("audit")]);
        assert_eq!(check.newly_unhandled(), []);
    }

    #[tokio::test]
    async fn nothing_is_checked_without_a_service() {
        let manager = Manager::new_for_test(
            telemetry::Pipeline::unexported(1.0),
            Vec::new(),
            None,
            crate::resolver::InstanceStrategy::SharedDefault,
            None,
            Some(tokio::runtime::Handle::current()),
        );
        assert!(manager.handler_check.0.is_none());
    }

    fn main_process(service: &str) -> Process {
        Process {
            service: service.into(),
            worker: None,
        }
    }

    fn worker_process(service: &str, worker: &str) -> Process {
        Process {
            service: service.into(),
            worker: Some(worker.into()),
        }
    }

    /// A subscription of `service` to `orders`, assigned to `worker`.
    fn assigned(name: &str, service: &str, worker: Option<&str>) -> pb::PubSubSubscription {
        pb::PubSubSubscription {
            topic_encore_name: "orders".into(),
            subscription_encore_name: name.into(),
            service_name: service.into(),
            worker: worker.map(Into::into),
            ..Default::default()
        }
    }

    #[test]
    fn a_process_consumes_the_subscriptions_of_its_service_assigned_to_it() {
        let main = main_process("billing");
        let fulfillment = worker_process("billing", "fulfillment");

        // Unassigned (or an empty worker): the main process.
        for worker in [None, Some("")] {
            let sub = assigned("charge", "billing", worker);
            assert!(main.consumes(&sub));
            assert_eq!(fulfillment.consumer_elsewhere(&sub), Some(Consumer::Main));
        }

        let sub = assigned("ship", "billing", Some("fulfillment"));
        assert!(fulfillment.consumes(&sub));
        assert_eq!(
            main.consumer_elsewhere(&sub),
            Some(Consumer::Worker("fulfillment".into()))
        );
        let reconciler = worker_process("billing", "reconciler");
        assert_eq!(
            reconciler.consumer_elsewhere(&sub),
            Some(Consumer::Worker("fulfillment".into()))
        );

        // A config without the service: taken to be this service's.
        assert!(main.consumes(&assigned("charge", "", None)));
        assert!(!fulfillment.consumes(&assigned("charge", "", None)));
        assert!(fulfillment.consumes(&assigned("ship", "", Some("fulfillment"))));

        // Another service's is not this rule's to refuse.
        assert!(fulfillment.consumes(&assigned("audit", "shipping", None)));
    }

    /// A cluster of [`RecordingSubscription`]s, recording which were subscribed to.
    #[derive(Debug, Default)]
    struct RecordingCluster {
        subscribed: Arc<Mutex<Vec<String>>>,
    }

    impl Cluster for RecordingCluster {
        fn topic(&self, _cfg: &pb::PubSubTopic, _publisher_id: xid::Id) -> Arc<dyn Topic> {
            Arc::new(noop::NoopTopic)
        }

        fn subscription(&self, cfg: &pb::PubSubSubscription) -> Arc<dyn Subscription> {
            Arc::new(RecordingSubscription {
                name: cfg.subscription_encore_name.clone(),
                subscribed: self.subscribed.clone(),
            })
        }
    }

    #[derive(Debug)]
    struct RecordingSubscription {
        name: String,
        subscribed: Arc<Mutex<Vec<String>>>,
    }

    impl Subscription for RecordingSubscription {
        fn subscribe(
            &self,
            _handler: Arc<SubHandler>,
            cancel: CancellationToken,
        ) -> Pin<Box<dyn Future<Output = APIResult<()>> + Send + 'static>> {
            self.subscribed.lock().unwrap().push(self.name.clone());
            Box::pin(async move {
                cancel.cancelled().await;
                Ok(())
            })
        }
    }

    /// A manager in `process`, with billing's subscriptions `charge` (the
    /// main process's) and `ship` (the `fulfillment` Worker's) on a recording
    /// cluster, and what it has subscribed to.
    fn manager_in(process: Process) -> (Manager, Arc<Mutex<Vec<String>>>) {
        let mut manager = Manager::new_for_test(
            telemetry::Pipeline::unexported(1.0),
            Vec::new(),
            None,
            crate::resolver::InstanceStrategy::SharedDefault,
            Some(process),
            None,
        );
        let cluster = RecordingCluster::default();
        let subscribed = cluster.subscribed.clone();
        let cluster: Arc<dyn Cluster> = Arc::new(cluster);
        for cfg in [
            assigned("charge", "billing", None),
            assigned("ship", "billing", Some("fulfillment")),
        ] {
            manager.sub_cfg.insert(
                SubName {
                    topic: "orders".into(),
                    subscription: cfg.subscription_encore_name.clone().into(),
                },
                SubConfig {
                    cluster: cluster.clone(),
                    provider: None,
                    cfg,
                    ordered: false,
                },
            );
        }
        (manager, subscribed)
    }

    /// Subscribes a handler to each of billing's subscriptions, as the code
    /// every process of billing imports does.
    fn subscribe_all(manager: &Manager) {
        for name in ["charge", "ship"] {
            let sub = manager
                .subscription(SubName {
                    topic: "orders".into(),
                    subscription: name.into(),
                })
                .expect("configured");
            // Subscribed: the future runs until the subscriptions stop,
            // whether this process consumes the subscription or not.
            assert!(sub.subscribe(Arc::new(NoHandler)).now_or_never().is_none());
        }
    }

    #[test]
    fn only_the_process_a_subscription_is_assigned_to_subscribes() {
        let (main, subscribed) = manager_in(main_process("billing"));
        subscribe_all(&main);
        assert_eq!(*subscribed.lock().unwrap(), ["charge"]);

        let (worker, subscribed) = manager_in(worker_process("billing", "fulfillment"));
        subscribe_all(&worker);
        assert_eq!(*subscribed.lock().unwrap(), ["ship"]);

        // A process of no one service consumes every one it handles.
        let (mut whole_app, subscribed) = manager_in(main_process("billing"));
        whole_app.process = None;
        subscribe_all(&whole_app);
        assert_eq!(*subscribed.lock().unwrap(), ["charge", "ship"]);
    }

    #[tokio::test]
    async fn a_process_is_warned_of_its_own_subscriptions_without_a_handler() {
        let clusters = || {
            vec![pb::PubSubCluster {
                topics: vec![pb::PubSubTopic {
                    encore_name: "orders".into(),
                    ..Default::default()
                }],
                subscriptions: vec![
                    assigned("charge", "billing", None),
                    assigned("ship", "billing", Some("fulfillment")),
                    assigned("reconcile", "billing", Some("reconciler")),
                    assigned("audit", "shipping", None),
                ],
                ..Default::default()
            }]
        };
        let name = |s: &str| SubName {
            topic: "orders".into(),
            subscription: s.into(),
        };
        for (process, unhandled) in [
            (main_process("billing"), name("charge")),
            (worker_process("billing", "fulfillment"), name("ship")),
            (worker_process("billing", "reconciler"), name("reconcile")),
        ] {
            let manager = Manager::new_for_test(
                telemetry::Pipeline::unexported(1.0),
                clusters(),
                None,
                crate::resolver::InstanceStrategy::SharedDefault,
                Some(process.clone()),
                Some(tokio::runtime::Handle::current()),
            );
            let check = manager.handler_check.0.clone().expect("checked");
            assert_eq!(check.newly_unhandled(), [unhandled], "{process:?}");
        }
    }

    #[derive(Debug, Default)]
    struct RecordingTopic {
        messages: std::sync::Mutex<Vec<PublishedMessage>>,
    }

    #[derive(Debug)]
    struct PublishedMessage {
        attrs: HashMap<String, String>,
        ordering_key: Option<String>,
    }

    impl Topic for RecordingTopic {
        fn publish(
            &self,
            msg: MessageData,
            ordering_key: Option<String>,
        ) -> Pin<Box<dyn Future<Output = anyhow::Result<MessageId>> + Send + '_>> {
            Box::pin(async move {
                self.messages.lock().unwrap().push(PublishedMessage {
                    attrs: msg.attrs,
                    ordering_key,
                });
                Ok("message-id".to_owned())
            })
        }
    }

    fn recording_topic(ordered: bool) -> (TopicObj, Arc<RecordingTopic>) {
        let provider = Arc::new(RecordingTopic::default());
        let topic = TopicObj {
            inner: Arc::new(TopicInner {
                name: "orders".into(),
                telemetry: telemetry::Pipeline::noop(),
                provider: None,
                imp: provider.clone(),
                ordered,
                message_redactor: MessageRedactor::default(),
                reqctx_fields: reqctx::Fields::with_pubsub(&["user"]),
            }),
        };
        (topic, provider)
    }

    #[tokio::test]
    async fn an_ordered_topic_s_message_carries_its_key_beside_its_attributes() {
        let (topic, provider) = recording_topic(true);
        let attrs = HashMap::from([("source".to_owned(), "test".to_owned())]);
        topic
            .publish(b"payload".to_vec(), attrs, Some("customer-123".to_owned()))
            .await
            .unwrap();
        let messages = provider.messages.lock().unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].ordering_key.as_deref(), Some("customer-123"));
        let mut names: Vec<&str> = messages[0].attrs.keys().map(String::as_str).collect();
        names.sort();
        assert_eq!(
            names,
            ["encore_traceparent", "source"],
            "only the user's and the trace's"
        );
    }

    /// The SDKs publish with every field their context holds: the message
    /// carries those declared with `pubsub`, `user` here, and no others.
    #[tokio::test]
    async fn a_message_carries_the_fields_declared_with_pubsub() {
        let (topic, provider) = recording_topic(false);
        let attrs = HashMap::from([
            ("encore_ctx_user".to_owned(), "e30".to_owned()),
            ("encore_ctx_tenant".to_owned(), "ImEi".to_owned()),
            ("customer_id".to_owned(), "customer-123".to_owned()),
        ]);
        topic.publish(Vec::new(), attrs, None).await.unwrap();
        let messages = provider.messages.lock().unwrap();
        let mut names: Vec<&str> = messages[0].attrs.keys().map(String::as_str).collect();
        names.sort();
        assert_eq!(
            names,
            ["customer_id", "encore_ctx_user", "encore_traceparent"]
        );
    }

    #[tokio::test]
    async fn an_unordered_topic_s_message_has_no_key() {
        let (topic, provider) = recording_topic(false);
        let attrs = HashMap::from([("customer_id".to_owned(), "customer-123".to_owned())]);
        topic.publish(Vec::new(), attrs, None).await.unwrap();
        let messages = provider.messages.lock().unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].attrs["customer_id"], "customer-123");
        assert_eq!(messages[0].ordering_key, None);
    }

    #[tokio::test]
    async fn a_key_is_given_exactly_when_the_topic_is_ordered() {
        for (ordered, key, expected_error) in [
            (false, Some("customer-123"), "is not ordered"),
            (true, None, "needs an ordering key"),
            (true, Some(""), "cannot be empty"),
        ] {
            let (topic, provider) = recording_topic(ordered);
            let error = topic
                .publish(Vec::new(), HashMap::new(), key.map(str::to_owned))
                .await
                .unwrap_err();
            assert!(error.to_string().contains(expected_error), "{error}");
            assert!(provider.messages.lock().unwrap().is_empty());
        }
    }

    fn outgoing(key: Option<&str>) -> OutgoingMessage {
        OutgoingMessage {
            payload: b"{}".to_vec(),
            attrs: HashMap::new(),
            ordering_key: key.map(str::to_owned),
        }
    }

    #[tokio::test]
    async fn a_batch_holds_each_message_to_its_topic_and_publishes_the_rest() {
        let (topic, provider) = recording_topic(true);
        let results = topic
            .publish_batch(vec![
                outgoing(Some("cart-1")),
                outgoing(None),
                outgoing(Some("")),
                outgoing(Some("cart-2")),
            ])
            .await
            .unwrap();
        assert!(results[0].is_ok());
        let err = results[1].as_ref().unwrap_err().to_string();
        assert!(err.contains("needs an ordering key"), "{err}");
        let err = results[2].as_ref().unwrap_err().to_string();
        assert!(err.contains("cannot be empty"), "{err}");
        assert!(results[3].is_ok());
        let keys: Vec<_> = provider
            .messages
            .lock()
            .unwrap()
            .iter()
            .map(|m| m.ordering_key.clone())
            .collect();
        assert_eq!(keys, [Some("cart-1".into()), Some("cart-2".into())]);
    }

    #[tokio::test]
    async fn a_batch_over_the_limit_is_refused_whole() {
        let (topic, provider) = recording_topic(false);
        let err = topic
            .publish_batch(vec![outgoing(None); MAX_BATCH_SIZE + 1])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("at most 1000"), "{err}");
        assert!(provider.messages.lock().unwrap().is_empty());

        let results = topic
            .publish_batch(vec![outgoing(None); MAX_BATCH_SIZE])
            .await
            .unwrap();
        assert_eq!(results.len(), MAX_BATCH_SIZE);
    }

    #[tokio::test]
    async fn an_empty_batch_publishes_nothing() {
        let (topic, provider) = recording_topic(false);
        assert!(topic.publish_batch(Vec::new()).await.unwrap().is_empty());
        assert!(provider.messages.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn each_message_of_a_batch_carries_the_fields_declared_with_pubsub() {
        let (topic, provider) = recording_topic(false);
        let mut msg = outgoing(None);
        msg.attrs = HashMap::from([
            ("encore_ctx_user".to_owned(), "e30".to_owned()),
            ("encore_ctx_tenant".to_owned(), "ImEi".to_owned()),
        ]);
        topic.publish_batch(vec![msg.clone(), msg]).await.unwrap();
        for m in provider.messages.lock().unwrap().iter() {
            let mut names: Vec<&str> = m.attrs.keys().map(String::as_str).collect();
            names.sort();
            assert_eq!(names, ["encore_ctx_user", "encore_traceparent"]);
        }
    }

    fn count(tracker: &InFlightTracker) -> usize {
        tracker.count.load(std::sync::atomic::Ordering::Acquire)
    }

    #[test]
    fn drain_completes_immediately_when_empty() {
        let tracker = InFlightTracker::new();
        assert!(tracker.drain().now_or_never().is_some());
    }

    #[test]
    fn drain_is_pending_while_guard_held() {
        let tracker = Arc::new(InFlightTracker::new());
        tracker.acquire();
        let guard = InFlightGuard(tracker.clone());

        assert!(tracker.drain().now_or_never().is_none());

        drop(guard);
        assert!(tracker.drain().now_or_never().is_some());
    }

    #[test]
    fn drain_is_pending_until_all_guards_dropped() {
        let tracker = Arc::new(InFlightTracker::new());
        tracker.acquire();
        tracker.acquire();
        let guard1 = InFlightGuard(tracker.clone());
        let guard2 = InFlightGuard(tracker.clone());

        assert!(tracker.drain().now_or_never().is_none());

        drop(guard1);
        assert!(tracker.drain().now_or_never().is_none());

        drop(guard2);
        assert!(tracker.drain().now_or_never().is_some());
    }

    #[test]
    fn guard_decrements_count_on_drop() {
        let tracker = Arc::new(InFlightTracker::new());
        tracker.acquire();
        tracker.acquire();
        assert_eq!(count(&tracker), 2);

        let guard = InFlightGuard(tracker.clone());
        tracker.release();
        assert_eq!(count(&tracker), 1);

        drop(guard);
        assert_eq!(count(&tracker), 0);
    }

    #[tokio::test]
    async fn guard_decrements_on_panic() {
        let tracker = Arc::new(InFlightTracker::new());
        tracker.acquire();

        let tracker_clone = tracker.clone();
        let result = tokio::spawn(async move {
            let _guard = InFlightGuard(tracker_clone);
            panic!("handler panicked");
        })
        .await;

        assert!(result.is_err());
        assert_eq!(count(&tracker), 0);
        assert!(tracker.drain().now_or_never().is_some());
    }

    mod spans {
        use super::*;
        use crate::telemetry::CollectingExporter;
        use crate::telemetry::encode::kind_to_otlp;
        use crate::telemetry::testing::{find_span, parent_id, span_id, str_attr, trace_id};
        use encore_telemetry::otlp::trace::v1::status::StatusCode;
        use std::collections::BTreeMap;
        use std::sync::Mutex;

        /// Captures published messages.
        #[derive(Default)]
        struct CaptureTopic(Mutex<Vec<MessageData>>, bool);

        impl std::fmt::Debug for CaptureTopic {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("CaptureTopic")
            }
        }

        impl Topic for CaptureTopic {
            fn publish(
                &self,
                msg: MessageData,
                _ordering_key: Option<String>,
            ) -> Pin<Box<dyn Future<Output = anyhow::Result<MessageId>> + Send + '_>> {
                self.0.lock().unwrap().push(msg);
                let fail = self.1;
                Box::pin(async move {
                    anyhow::ensure!(!fail, "broker rejected message");
                    Ok("msg-1".to_string())
                })
            }
        }

        /// Records the span context and ordering key each delivery ran with;
        /// fails with `fail`, if set.
        #[derive(Debug, Default)]
        struct RecordingHandler {
            fail: Option<api::Error>,
            reqs: Mutex<Vec<SpanContext>>,
            keys: Mutex<Vec<Option<String>>>,
            bodies: Mutex<Vec<Vec<u8>>>,
        }

        impl SubscriptionHandler for RecordingHandler {
            fn handle_message(
                &self,
                msg: Arc<Message>,
                span_ctx: SpanContext,
            ) -> Pin<Box<dyn Future<Output = Result<(), api::Error>> + Send + 'static>>
            {
                self.reqs.lock().unwrap().push(span_ctx);
                self.keys.lock().unwrap().push(msg.ordering_key.clone());
                self.bodies.lock().unwrap().push(msg.data.raw_body.clone());
                let fail = self.fail.clone();
                Box::pin(async move { fail.map_or(Ok(()), Err) })
            }
        }

        fn request(p: &telemetry::Pipeline) -> SpanContext {
            p.tracer()
                .start_with_context("req", &OtelContext::new())
                .into_start()
                .ctx
        }

        fn parent(req: &SpanContext) -> OtelContext {
            OtelContext::new().with_remote_span_context(req.clone())
        }

        async fn publish(p: &telemetry::Pipeline, parent: OtelContext) -> MessageData {
            let topic = Arc::new(CaptureTopic::default());
            let inner = TopicInner {
                name: "orders".into(),
                telemetry: p.clone(),
                provider: Some(encore_pubsub_provider::NSQ),
                imp: topic.clone(),
                ordered: false,
                message_redactor: MessageRedactor::default(),
                reqctx_fields: reqctx::Fields::with_pubsub(&["user"]),
            };
            // The context is read when `publish` is called, not when it is polled.
            let fut = {
                let _guard = parent.attach();
                inner.publish(b"{}".to_vec(), HashMap::new(), None)
            };
            fut.await.expect("publish");
            let msg = topic.0.lock().unwrap().pop();
            msg.expect("a message")
        }

        async fn deliver(
            p: &telemetry::Pipeline,
            data: MessageData,
            handler: Arc<RecordingHandler>,
        ) -> Result<(), api::Error> {
            deliver_keyed(p, false, None, data, handler, false).await
        }

        /// Delivers a message the provider gave `ordering_key`, on an ordered
        /// topic or not, with the propagation check on or not.
        async fn deliver_keyed(
            p: &telemetry::Pipeline,
            ordered: bool,
            ordering_key: Option<&str>,
            data: MessageData,
            handler: Arc<RecordingHandler>,
            check_propagation: bool,
        ) -> Result<(), api::Error> {
            let obj = Arc::new(SubscriptionObj {
                inner: Arc::new(noop::NoopSubscription),
                telemetry: p.clone(),
                provider: Some(encore_pubsub_provider::NSQ),
                service: "svc".into(),
                topic: "orders".into(),
                subscription: "ship".into(),
                ordered,
                message_redactor: MessageRedactor::default(),
                cancel: CancellationToken::new(),
                check_propagation,
                reqctx_fields: reqctx::Fields::with_pubsub(&["user"]),
                elsewhere: None,
                handler: OnceLock::new(),
                subscribe_fut: OnceLock::new(),
            });
            let sub = SubHandler {
                obj,
                handlers: RwLock::new(vec![handler]),
                counter: AtomicUsize::new(0),
                in_flight: Arc::new(InFlightTracker::new()),
            };
            sub.handle_message(Message {
                id: "msg-1".into(),
                publish_time: chrono::Utc::now(),
                attempt: 2,
                ordering_key: ordering_key.map(str::to_owned),
                data,
            })
            .await
        }

        #[tokio::test]
        async fn a_subscriber_without_a_topic_captures_a_redacted_body() {
            use encore_telemetry::otlp::common::v1::any_value::Value;

            let (p, exp) = setup();
            let manager = Manager::new_for_test(
                p,
                vec![pb::PubSubCluster {
                    subscriptions: vec![pb::PubSubSubscription {
                        topic_encore_name: "orders".into(),
                        subscription_encore_name: "ship".into(),
                        payload_redaction: Some(pb::RedactionRules {
                            rules: Some(pb::redaction_rules::Rules::Json(pb::JsonRules {
                                paths: vec![encore_runtimecfg::scrub::fields(&["email"])],
                            })),
                        }),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                None,
                crate::resolver::InstanceStrategy::SharedDefault,
                None,
                None,
            );
            let obj = manager
                .subscription(SubName {
                    topic: "orders".into(),
                    subscription: "ship".into(),
                })
                .unwrap();
            let handler = Arc::new(RecordingHandler::default());
            let sub = SubHandler {
                obj,
                handlers: RwLock::new(vec![handler.clone()]),
                counter: AtomicUsize::new(0),
                in_flight: Arc::new(InFlightTracker::new()),
            };
            let raw = br#"{"email":"secret","count":1}"#.to_vec();
            sub.handle_message(Message {
                id: "msg-1".into(),
                publish_time: chrono::Utc::now(),
                attempt: 2,
                ordering_key: None,
                data: MessageData {
                    attrs: HashMap::from([("private_attr".into(), "secret".into())]),
                    raw_body: raw.clone(),
                },
            })
            .await
            .unwrap();

            assert_eq!(handler.bodies.lock().unwrap()[0], raw);
            let logs = exp.logs();
            assert_eq!(logs.len(), 1);
            assert_eq!(logs[0].span_id, exp.spans()[0].span_id);
            assert_eq!(
                logs[0].body.as_ref().and_then(|body| body.value.as_ref()),
                Some(&Value::StringValue(
                    r#"{"email":"[REDACTED]","count":1}"#.into()
                ))
            );
            assert!(logs[0].attributes.iter().all(|kv| kv.key != "private_attr"));
        }

        #[tokio::test]
        async fn lazy_pubsub_capture_uses_each_instances_resolved_policy() {
            use encore_telemetry::otlp::common::v1::any_value::Value;

            struct Resolver;
            impl ResourceResolver for Resolver {
                fn create_instance(
                    &self,
                    kind: ResourceKind,
                    topic: &str,
                    subscription: Option<&str>,
                    instance: &str,
                ) -> anyhow::Result<pb::RuntimeConfig> {
                    let rule = (instance == "captured").then(|| pb::RedactionRules {
                        rules: Some(pb::redaction_rules::Rules::Json(pb::JsonRules {
                            paths: vec![encore_runtimecfg::scrub::fields(&["email"])],
                        })),
                    });
                    let mut cluster = pb::PubSubCluster::default();
                    match kind {
                        ResourceKind::PubSubTopic => cluster.topics.push(pb::PubSubTopic {
                            encore_name: topic.into(),
                            payload_redaction: rule,
                            ..Default::default()
                        }),
                        ResourceKind::PubSubSubscription => {
                            cluster.subscriptions.push(pb::PubSubSubscription {
                                topic_encore_name: topic.into(),
                                subscription_encore_name: subscription.unwrap().into(),
                                payload_redaction: rule,
                                ..Default::default()
                            })
                        }
                        _ => unreachable!(),
                    }
                    Ok(pb::RuntimeConfig {
                        infra: Some(pb::Infrastructure {
                            resources: Some(pb::infrastructure::Resources {
                                pubsub_clusters: vec![cluster],
                                ..Default::default()
                            }),
                            ..Default::default()
                        }),
                        ..Default::default()
                    })
                }

                fn release_instance(&self, _: ResourceKind, _: &str, _: &str) {}
            }

            let (p, exp) = setup();
            let manager = Manager::new_for_test(
                p,
                vec![],
                Some(Arc::new(Resolver)),
                crate::resolver::InstanceStrategy::SharedDefault,
                None,
                None,
            );
            let raw = br#"{"email":"secret","count":1}"#.to_vec();
            for instance in ["captured", "omitted"] {
                let topic = manager.topic_instance("orders".into(), instance).unwrap();
                assert!(
                    topic
                        .publish(raw.clone(), HashMap::new(), None)
                        .await
                        .is_err()
                );
                assert_eq!(
                    exp.logs().len(),
                    if instance == "captured" { 1 } else { 2 },
                    "publish: {instance}"
                );

                let obj = manager
                    .subscription_instance(
                        SubName {
                            topic: "orders".into(),
                            subscription: "ship".into(),
                        },
                        instance,
                    )
                    .unwrap();
                let handler = Arc::new(RecordingHandler::default());
                let sub = SubHandler {
                    obj,
                    handlers: RwLock::new(vec![handler.clone()]),
                    counter: AtomicUsize::new(0),
                    in_flight: Arc::new(InFlightTracker::new()),
                };
                sub.handle_message(Message {
                    id: "msg-1".into(),
                    publish_time: chrono::Utc::now(),
                    attempt: 1,
                    ordering_key: None,
                    data: MessageData {
                        attrs: HashMap::new(),
                        raw_body: raw.clone(),
                    },
                })
                .await
                .unwrap();
                assert_eq!(handler.bodies.lock().unwrap()[0], raw);
                assert_eq!(exp.logs().len(), 2, "delivery: {instance}");
            }
            for log in exp.logs() {
                assert_eq!(
                    log.body.and_then(|body| body.value),
                    Some(Value::StringValue(
                        r#"{"email":"[REDACTED]","count":1}"#.into()
                    ))
                );
            }
        }

        #[tokio::test]
        async fn delivery_passes_the_original_body_without_capturing_it() {
            let (p, exp) = setup();
            let handler = Arc::new(RecordingHandler::default());
            let raw = br#"{"customer":{"email":"secret"},"count":1}"#.to_vec();
            let data = MessageData {
                attrs: HashMap::from([("private_attr".into(), "secret".into())]),
                raw_body: raw.clone(),
            };
            deliver(&p, data, handler.clone()).await.unwrap();
            assert_eq!(handler.bodies.lock().unwrap()[0], raw);
            assert!(exp.logs().is_empty());
        }

        #[tokio::test]
        async fn a_delivery_has_an_ordering_key_only_on_an_ordered_topic() {
            let p = telemetry::Pipeline::noop();
            let handler = Arc::new(RecordingHandler::default());
            for ordered in [true, false] {
                let data = MessageData {
                    attrs: HashMap::new(),
                    raw_body: vec![],
                };
                // On SNS FIFO an unordered exactly-once topic's messages
                // have a group too, which is no ordering key.
                deliver_keyed(&p, ordered, Some("cart-1"), data, handler.clone(), false)
                    .await
                    .unwrap();
            }
            assert_eq!(*handler.keys.lock().unwrap(), [Some("cart-1".into()), None]);
        }

        fn setup() -> (telemetry::Pipeline, Arc<CollectingExporter>) {
            telemetry::Pipeline::for_test()
        }

        #[tokio::test]
        async fn publish_span_propagates_traceparent() {
            let (p, exp) = setup();
            let req = request(&p);
            let msg = publish(&p, parent(&req)).await;

            let spans = exp.spans();
            let s = find_span(&spans, "publish orders");
            assert_eq!(s.kind, kind_to_otlp(Some(&SpanKind::Producer)));
            assert_eq!(parent_id(s), Some(req.span_id()));
            assert_eq!(trace_id(s), req.trace_id());
            assert_eq!(str_attr(s, attr::ENCORE_PUBSUB_TOPIC), Some("orders"));
            assert_eq!(str_attr(s, attr::ENCORE_PUBSUB_PROVIDER), Some("nsq"));
            assert_eq!(str_attr(s, attr::ENCORE_PUBSUB_MESSAGE_ID), Some("msg-1"));

            let tp = msg.attrs.get(ATTR_TRACEPARENT).expect("traceparent attr");
            let ctx = SpanContext::parse_traceparent(tp, None).expect("valid traceparent");
            assert_eq!(ctx.span_id(), span_id(s));
            assert!(!msg.attrs.contains_key(ATTR_TRACESTATE));
            assert_eq!(msg.attrs.len(), 1, "only trace context is added");
        }

        #[tokio::test]
        async fn a_batch_is_one_span_whose_traceparent_each_message_carries() {
            let (p, exp) = setup();
            let topic = Arc::new(CaptureTopic::default());
            let inner = TopicInner {
                name: "orders".into(),
                telemetry: p.clone(),
                provider: Some(encore_pubsub_provider::NSQ),
                imp: topic.clone(),
                ordered: false,
                message_redactor: MessageRedactor::default(),
                reqctx_fields: reqctx::Fields::default(),
            };
            let msgs = vec![OutgoingMessage::default(); 3];
            let results = inner.publish_batch(msgs).await.unwrap();
            assert!(results.iter().all(Result::is_ok));

            let spans = exp.spans();
            let publishes: Vec<_> = spans
                .iter()
                .filter(|s| s.name == "publish orders")
                .collect();
            assert_eq!(publishes.len(), 1);
            let s = publishes[0];
            assert_eq!(
                crate::telemetry::testing::i64_attr(s, attr::ENCORE_PUBSUB_BATCH_MESSAGE_COUNT),
                Some(3)
            );
            assert_eq!(str_attr(s, attr::ENCORE_PUBSUB_MESSAGE_ID), None);
            for msg in topic.0.lock().unwrap().iter() {
                let tp = msg.attrs.get(ATTR_TRACEPARENT).expect("traceparent attr");
                let ctx = SpanContext::parse_traceparent(tp, None).expect("valid traceparent");
                assert_eq!(ctx.span_id(), span_id(s));
            }
        }

        fn payload_topic(p: &telemetry::Pipeline, provider: Arc<CaptureTopic>) -> TopicInner {
            TopicInner {
                name: "orders".into(),
                telemetry: p.clone(),
                provider: Some(encore_pubsub_provider::NSQ),
                imp: provider,
                ordered: false,
                message_redactor: redactor_for(vec![pb::PubSubCluster {
                    topics: vec![pb::PubSubTopic {
                        encore_name: "orders".into(),
                        payload_redaction: Some(pb::RedactionRules {
                            rules: Some(pb::redaction_rules::Rules::Json(pb::JsonRules {
                                paths: vec![encore_runtimecfg::scrub::fields(&["email"])],
                            })),
                        }),
                        ..Default::default()
                    }],
                    ..Default::default()
                }])
                .topic("orders")
                .publish_redactor(),
                reqctx_fields: reqctx::Fields::default(),
            }
        }

        #[tokio::test]
        async fn publish_records_the_scrubbed_attempt_even_on_broker_failure() {
            use encore_telemetry::otlp::common::v1::any_value::Value;

            let (p, exp) = setup();
            let provider = Arc::new(CaptureTopic(Mutex::default(), true));
            let mut topic = payload_topic(&p, provider.clone());
            let original = br#"{"email":"secret","visible":1}"#.to_vec();
            for capture in [true, false] {
                if !capture {
                    topic.message_redactor = MessageRedactor::default();
                }
                let result = topic
                    .publish(
                        original.clone(),
                        HashMap::from([("private_attr".into(), "secret".into())]),
                        None,
                    )
                    .await;
                assert!(result.is_err());
            }
            let sent = provider.0.lock().unwrap();
            assert_eq!(sent[0].raw_body, original);
            assert_eq!(sent[0].attrs["private_attr"], "secret");
            let logs = exp.logs();
            assert_eq!(logs.len(), 1);
            let record = &logs[0];
            assert_eq!(record.event_name, telemetry::semconv::event::ENCORE_PAYLOAD);
            assert_eq!(
                record.body.as_ref().and_then(|body| body.value.as_ref()),
                Some(&Value::StringValue(
                    r#"{"email":"[REDACTED]","visible":1}"#.into()
                )),
            );
            let spans = exp.spans();
            assert_eq!(record.span_id, spans[0].span_id);
            assert!(
                record.attributes.iter().all(|kv| kv.key != "private_attr"
                    && kv.key != attr::ENCORE_PAYLOAD_PUBSUB_BATCH_INDEX)
            );
        }

        #[tokio::test]
        async fn publish_batch_bounds_capture_and_retains_original_indices() {
            use encore_telemetry::otlp::common::v1::any_value::Value;

            for large in [false, true] {
                let (p, exp) = setup();
                let provider = Arc::new(CaptureTopic::default());
                let topic = payload_topic(&p, provider.clone());
                let payload = if large {
                    serde_json::to_vec(
                        &serde_json::json!({ "visible": "a".repeat(MAX_PAYLOAD_BYTES) }),
                    )
                    .unwrap()
                } else {
                    b"{}".to_vec()
                };
                let mut batch = vec![
                    OutgoingMessage {
                        payload,
                        ..Default::default()
                    };
                    20
                ];
                batch[0].ordering_key = Some("rejected".into());
                batch[1].payload = b"malformed".to_vec();
                let result = topic.publish_batch(batch).await.unwrap();
                assert!(result[0].is_err());
                assert!(result[1..].iter().all(Result::is_ok));
                assert_eq!(provider.0.lock().unwrap().len(), 19);

                let logs = exp.logs();
                assert_eq!(logs.len(), if large { 4 } else { 16 });
                for (index, record) in logs.iter().enumerate() {
                    let attr = |key| {
                        record
                            .attributes
                            .iter()
                            .find(|kv| kv.key == key)
                            .and_then(|kv| kv.value.as_ref()?.value.as_ref())
                    };
                    assert_eq!(
                        attr(attr::ENCORE_PAYLOAD_PUBSUB_BATCH_INDEX),
                        Some(&Value::IntValue((index + 2) as i64))
                    );
                    assert_eq!(
                        attr(attr::ENCORE_PAYLOAD_TRUNCATED),
                        Some(&Value::BoolValue(large))
                    );
                    let Some(Value::StringValue(body)) =
                        record.body.as_ref().and_then(|b| b.value.as_ref())
                    else {
                        panic!("missing body");
                    };
                    assert_eq!(body.len(), if large { 64 * 1024 } else { 2 });
                }
            }
        }

        #[tokio::test]
        async fn publish_without_current_context_starts_a_new_trace() {
            let (p, exp) = setup();
            let msg = publish(&p, OtelContext::new()).await;

            let spans = exp.spans();
            let s = find_span(&spans, "publish orders");
            assert_eq!(parent_id(s), None);
            let tp = msg.attrs.get(ATTR_TRACEPARENT).expect("traceparent attr");
            let ctx = SpanContext::parse_traceparent(tp, None).expect("valid traceparent");
            assert_eq!(ctx.trace_id(), trace_id(s));
        }

        #[tokio::test]
        async fn delivery_is_a_new_trace_linked_to_the_publish() {
            let (p, exp) = setup();
            let req = request(&p);
            let msg = publish(&p, parent(&req)).await;
            let handler = Arc::new(RecordingHandler::default());
            deliver(&p, msg, handler.clone()).await.expect("deliver");

            let spans = exp.spans();
            let publish = find_span(&spans, "publish orders");
            let process = find_span(&spans, "process ship");
            assert_eq!(process.kind, kind_to_otlp(Some(&SpanKind::Consumer)));
            assert_eq!(parent_id(process), None);
            assert_ne!(trace_id(process), req.trace_id());
            assert_eq!(process.links.len(), 1);
            assert_eq!(process.links[0].span_id, publish.span_id);
            assert_eq!(process.links[0].trace_id, publish.trace_id);
            assert_eq!(str_attr(process, attr::ENCORE_PUBSUB_TOPIC), Some("orders"));
            assert_eq!(
                str_attr(process, attr::ENCORE_PUBSUB_SUBSCRIPTION),
                Some("ship")
            );
            assert_eq!(
                str_attr(process, attr::ENCORE_PUBSUB_MESSAGE_ID),
                Some("msg-1")
            );
            assert_eq!(
                crate::telemetry::testing::i64_attr(process, attr::ENCORE_PUBSUB_DELIVERY_ATTEMPT),
                Some(2)
            );

            // The handler's request is the delivery span.
            let reqs = handler.reqs.lock().unwrap();
            assert_eq!(reqs[0].span_id(), span_id(process));
            assert_eq!(reqs[0].trace_id(), trace_id(process));
        }

        /// With the propagation check on, a handler's context has the mark,
        /// as a request's has: `encore=rc` when the message carries Request
        /// Context. The delivery span is recorded without it.
        #[tokio::test]
        async fn a_handlers_context_is_marked_with_the_check_on() {
            let (p, exp) = setup();
            let handler = Arc::new(RecordingHandler::default());
            let message = |attrs: &[(&str, &str)]| MessageData {
                attrs: attrs
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
                raw_body: vec![],
            };
            deliver_keyed(&p, false, None, message(&[]), handler.clone(), true)
                .await
                .unwrap();
            let fields = [("encore_ctx_user", "eyJpZCI6MX0")];
            deliver_keyed(&p, false, None, message(&fields), handler.clone(), true)
                .await
                .unwrap();

            let reqs = handler.reqs.lock().unwrap();
            assert_eq!(reqs[0].trace_state().header(), "encore=r");
            assert_eq!(reqs[1].trace_state().header(), "encore=rc");
            for span in exp.spans() {
                assert_eq!(span.trace_state, "", "{}", span.name);
            }
        }

        /// A handler sees only the fields declared with `pubsub`: a message
        /// carrying another, as anyone who may publish could forge, carries
        /// no Request Context for it.
        #[tokio::test]
        async fn a_handler_sees_only_the_fields_declared_with_pubsub() {
            let (p, _) = setup();
            let handler = Arc::new(RecordingHandler::default());
            let data = MessageData {
                attrs: HashMap::from([("encore_ctx_forged".to_string(), "e30".to_string())]),
                raw_body: vec![],
            };
            deliver_keyed(&p, false, None, data, handler.clone(), true)
                .await
                .unwrap();
            let reqs = handler.reqs.lock().unwrap();
            assert_eq!(reqs[0].trace_state().header(), "encore=r");
        }

        /// With the check off, a handler's context is the delivery span's,
        /// with nothing added.
        #[tokio::test]
        async fn a_handlers_context_is_not_marked_with_the_check_off() {
            let (p, _) = setup();
            let handler = Arc::new(RecordingHandler::default());
            let data = MessageData {
                attrs: HashMap::from([("encore_ctx_user".to_string(), "e30".to_string())]),
                raw_body: vec![],
            };
            deliver(&p, data, handler.clone()).await.unwrap();
            let reqs = handler.reqs.lock().unwrap();
            assert_eq!(reqs[0].trace_state().header(), "");
        }

        #[tokio::test]
        async fn delivery_is_sampled_by_its_subscriptions_rule() {
            use encore_runtimecfg::sampling::{Head, SamplingRule, sampling_rule};
            let rule = |ratio, scope| SamplingRule {
                rate: ratio,

                scope: Some(scope),
            };
            let sampler = |rules| {
                telemetry::HeadSampler::from_proto(&Head { ratio: None, rules }, |err| {
                    panic!("{err}")
                })
                .unwrap()
            };
            let ship =
                sampling_rule::Scope::PubsubSubscription(sampling_rule::PubSubSubscription {
                    topic: "orders".into(),
                    subscription: "ship".into(),
                });
            let orders = sampling_rule::Scope::Topic("orders".into());
            for (rules, recorded) in [
                (vec![rule(0.0, ship.clone())], false),
                (vec![rule(0.0, orders.clone())], false),
                (vec![rule(0.0, orders), rule(1.0, ship)], true),
                (vec![], true),
            ] {
                let (p, exp) = telemetry::Pipeline::for_test_with_head_ratio(sampler(rules));
                let handler = Arc::new(RecordingHandler::default());
                let data = MessageData {
                    attrs: HashMap::new(),
                    raw_body: vec![],
                };
                deliver(&p, data, handler.clone()).await.expect("deliver");
                let reqs = handler.reqs.lock().unwrap();
                assert!(reqs[0].is_valid());
                assert_eq!(reqs[0].is_sampled(), recorded);
                assert_eq!(exp.spans().len(), usize::from(recorded));
            }
        }

        /// An internal error with `internal_message`, raised as `exception`.
        fn internal(internal_message: &str, exception: Option<api::Exception>) -> api::Error {
            api::Error {
                code: api::ErrCode::Internal,
                message: api::ErrCode::Internal.default_public_message().into(),
                internal_message: Some(internal_message.into()),
                stack: None,
                details: None,
                exception: exception.map(Box::new),
            }
        }

        /// The delivery span `fail` ends a delivery with.
        async fn failed_delivery(fail: api::Error) -> encore_telemetry::otlp::trace::v1::Span {
            let (p, exp) = setup();
            let handler = Arc::new(RecordingHandler {
                fail: Some(fail),
                ..Default::default()
            });
            let data = MessageData {
                attrs: HashMap::new(),
                raw_body: vec![],
            };
            assert!(deliver(&p, data, handler).await.is_err());
            find_span(&exp.spans(), "process ship").clone()
        }

        /// The attributes of the span's one `exception` event.
        fn exception_event(span: &encore_telemetry::otlp::trace::v1::Span) -> BTreeMap<&str, &str> {
            use encore_telemetry::otlp::common::v1::any_value::Value;
            let [event] = &span.events[..] else {
                panic!("one event, not {:?}", span.events);
            };
            assert_eq!(event.name, "exception");
            event
                .attributes
                .iter()
                .map(
                    |kv| match kv.value.as_ref().and_then(|v| v.value.as_ref()) {
                        Some(Value::StringValue(s)) => (kv.key.as_str(), s.as_str()),
                        v => panic!("{} is {v:?}", kv.key),
                    },
                )
                .collect()
        }

        #[tokio::test]
        async fn failed_delivery_is_an_error_with_the_internal_message() {
            let process = failed_delivery(internal("card declined", None)).await;
            assert!(process.links.is_empty());
            let status = process.status.as_ref().unwrap();
            assert_eq!(status.code, StatusCode::Error as i32);
            // Not the public "an internal error occurred".
            assert_eq!(status.message, "card declined");
            assert_eq!(str_attr(&process, attr::ERROR_TYPE), Some("internal"));
            assert_eq!(
                exception_event(&process),
                BTreeMap::from([(attr::EXCEPTION_MESSAGE, "card declined")])
            );
        }

        #[tokio::test]
        async fn a_raised_exception_is_recorded_on_the_delivery_span() {
            let exception = api::Exception {
                type_name: "ValueError".into(),
                message: "card declined".into(),
                stacktrace: Some(
                    "Traceback (most recent call last):\n  ...\nValueError: card declined\n".into(),
                ),
            };
            let err = internal("ValueError: card declined", Some(exception.clone()));
            let process = failed_delivery(err).await;
            let status = process.status.as_ref().unwrap();
            assert_eq!(status.code, StatusCode::Error as i32);
            assert_eq!(status.message, "card declined");
            assert_eq!(str_attr(&process, attr::ERROR_TYPE), Some("ValueError"));
            assert_eq!(
                exception_event(&process),
                BTreeMap::from([
                    (attr::EXCEPTION_TYPE, "ValueError"),
                    (attr::EXCEPTION_MESSAGE, "card declined"),
                    (
                        attr::EXCEPTION_STACKTRACE,
                        exception.stacktrace.as_deref().unwrap()
                    ),
                ])
            );
        }

        #[tokio::test]
        async fn an_exception_without_a_message_is_its_type() {
            let exception = api::Exception {
                type_name: "TimeoutError".into(),
                message: String::new(),
                stacktrace: None,
            };
            let process = failed_delivery(internal("TimeoutError", Some(exception))).await;
            assert_eq!(process.status.as_ref().unwrap().message, "TimeoutError");
        }

        #[test]
        fn a_failure_is_logged_with_what_names_the_delivery_and_the_exception() {
            let p = telemetry::Pipeline::noop();
            let obj = SubscriptionObj {
                inner: Arc::new(noop::NoopSubscription),
                telemetry: p,
                provider: None,
                service: "svc".into(),
                topic: "orders".into(),
                subscription: "ship".into(),
                ordered: false,
                message_redactor: MessageRedactor::default(),
                cancel: CancellationToken::new(),
                check_propagation: false,
                reqctx_fields: reqctx::Fields::default(),
                elsewhere: None,
                handler: OnceLock::new(),
                subscribe_fut: OnceLock::new(),
            };
            let msg = Message {
                id: "msg-1".into(),
                publish_time: chrono::Utc::now(),
                attempt: 3,
                ordering_key: None,
                data: MessageData {
                    attrs: HashMap::new(),
                    raw_body: vec![],
                },
            };
            let span = DeliverySpan::start(&obj, &msg, None);
            let exception = api::Exception {
                type_name: "ValueError".into(),
                message: "card declined".into(),
                stacktrace: Some("Traceback".into()),
            };
            let fields =
                span.failure_fields(&internal("ValueError: card declined", Some(exception)));
            assert_eq!(
                fields,
                crate::log::Fields::from([
                    ("topic".into(), "orders".into()),
                    ("subscription".into(), "ship".into()),
                    ("msg_id".into(), "msg-1".into()),
                    ("attempt".into(), 3.into()),
                    ("exception.type".into(), "ValueError".into()),
                    ("exception.message".into(), "card declined".into()),
                    ("exception.stacktrace".into(), "Traceback".into()),
                ])
            );
        }
    }
}
