//! Sampling: a [`SamplingState`] decides which received spans and payload
//! events go on, and [`run`] drives one between the receivers and the
//! destinations.
//!
//! [`SamplingState`] buffers items per tenant and trace. At trace creation it
//! atomically reads the registry's current policy: the trace-creation
//! linearization point with revision installation. Buffered traces retain
//! that snapshot; late items follow cached decisions.
//!
//! Some traces are decided early, on what has arrived: one reaching its
//! `span_limit` spans; a tenant's oldest (by first arrival) while it
//! buffers more than `cache_capacity` traces or `max_alloc` bytes, by the
//! immutable operator limits; and, while all tenants together buffer more
//! than `max_buffered_bytes`, the oldest of
//! the tenant buffering the most bytes.
//!
//! Decisions are remembered per tenant and trace for late items, each for
//! `decision_ttl`, at most the latest `decision_cache` of the tenant, by
//! the same limits; a late item after that starts a new trace.
//!
//! A payload event (`event.name = encore.payload`, the only log record
//! receivers admit) follows its trace: it joins the trace's buffer (and
//! `max_alloc`) and goes to the destinations only if the trace is kept.
//! Once its trace is decided, a late one goes on when kept.

mod buffer;
mod limits;

pub(crate) use buffer::{Decision, PendingTrace, TraceBuffer, TraceKey};
pub use limits::{DEFAULT_LIMITS, Limits};

use std::time::Instant;

use tokio_util::sync::CancellationToken;

use crate::ItemRx;
use crate::clock::now;
use crate::destination::{Plan, Routes};
use crate::item::{Item, QueuedItem, TenantHandle};
use crate::metrics::{Loss, Metrics};
use crate::policy::TraceView;
use crate::tenant::TenantId;
use std::sync::Arc;

#[derive(Debug)]
pub(crate) struct Forward {
    pub item: Item,
    pub tenant: TenantHandle,
    pub plan: Arc<Plan>,
    charges: Arc<[Arc<crate::receive::IngestCharge>]>,
}
impl std::ops::Deref for Forward {
    type Target = Item;
    fn deref(&self) -> &Item {
        &self.item
    }
}
impl Forward {
    #[cfg(test)]
    fn tenant(&self) -> &TenantId {
        &self.tenant.id
    }
}
#[derive(Debug, Default)]
pub(crate) struct Output {
    pub forward: Vec<Forward>,
}
#[derive(Debug)]
pub(crate) struct SamplingState {
    buffer: TraceBuffer,
    metrics: Arc<Metrics>,
    pub(crate) max_trace_bytes: usize,
}
impl Drop for SamplingState {
    fn drop(&mut self) {
        self.buffer.report_cancelled(&self.metrics);
    }
}
impl SamplingState {
    pub(crate) fn new(
        limits: Limits,
        bytes: usize,
        decisions: usize,
        metrics: Arc<Metrics>,
    ) -> Self {
        Self {
            buffer: TraceBuffer::new(limits, bytes, decisions),
            metrics,
            max_trace_bytes: usize::MAX,
        }
    }
    fn enforce_caps(&mut self, tenant: &TenantId, at: Instant, out: &mut Output) {
        while self.buffer.over(tenant).is_some() {
            let Some((key, pending)) = self.buffer.pop_oldest(tenant) else {
                break;
            };
            self.decide(key, pending, at, out);
        }
        while let Some(heaviest) = self.buffer.heaviest_over_cap().cloned() {
            let Some((key, pending)) = self.buffer.pop_oldest(&heaviest) else {
                break;
            };
            self.decide(key, pending, at, out);
        }
    }
    fn decide(&mut self, key: TraceKey, pending: PendingTrace, at: Instant, out: &mut Output) {
        let view = TraceView::new(key.trace_id, &pending.spans);
        if pending.snapshot.sampling.keeps(&view) {
            let mut items: Vec<_> = pending.spans.into_iter().map(Item::Span).collect();
            items.extend(pending.payloads.into_iter().map(Item::Log));
            let plan = pending.snapshot.plan.clone();
            let charges: Arc<[_]> = pending.charges.into();
            out.forward.extend(items.into_iter().map(|item| Forward {
                item,
                tenant: pending.tenant.clone(),
                plan: plan.clone(),
                charges: charges.clone(),
            }));
            self.buffer.decided(key, Decision::Keep(plan), at);
        } else {
            let (spans, logs) = (pending.spans.len() as u64, pending.payloads.len() as u64);
            self.metrics.sample_out(spans, logs);
            crate::drop_log::sampled_out(&key.tenant, spans, logs);
            self.buffer.decided(key, Decision::Drop, at);
        }
    }
    pub(crate) fn offer(&mut self, queued: QueuedItem, at: Instant) -> Output {
        let QueuedItem {
            tenant,
            item,
            _ingest_bytes,
        } = queued;
        let _ingest_bytes = _ingest_bytes.map(crate::receive::QueuedCharge::dequeue);
        let mut out = Output::default();
        let Some(key) = TraceKey::of(&tenant.id, &item) else {
            return out;
        };
        match self.buffer.seen(&key, at) {
            Some(Decision::Keep(plan)) => {
                out.forward.push(Forward {
                    item,
                    tenant,
                    plan,
                    charges: _ingest_bytes.into_iter().collect(),
                });
            }
            Some(Decision::Drop) => {
                let logs = u64::from(item.is_log());
                self.metrics.sample_out(1 - logs, logs);
                crate::drop_log::sampled_out(&tenant.id, 1 - logs, logs);
            }
            Some(Decision::Oversized) => {
                self.metrics.lose(Loss::TraceByteLimit, 1);
                crate::drop_log::items(
                    &tenant.id,
                    Loss::TraceByteLimit.label(),
                    std::slice::from_ref(&item),
                );
            }
            None => {
                let snapshot = (!self.buffer.contains(&key))
                    .then(|| crate::sync::lock(&tenant.entry.state).snapshot.clone());
                let wire_bytes = item.standalone_export_bytes();
                if wire_bytes
                    > self
                        .max_trace_bytes
                        .saturating_sub(self.buffer.wire_bytes(&key))
                {
                    let (spans, logs) = self
                        .buffer
                        .remove(&key)
                        .map_or((0, 0), |p| (p.spans.len() as u64, p.payloads.len() as u64));
                    self.metrics.lose(Loss::TraceByteLimit, spans + logs + 1);
                    let log = u64::from(item.is_log());
                    crate::drop_log::discarded(
                        &tenant.id,
                        Loss::TraceByteLimit.label(),
                        spans + 1 - log,
                        logs + log,
                    );
                    self.buffer.decided(key, Decision::Oversized, at);
                    return out;
                }
                let at_limit = if let Some(snapshot) = snapshot {
                    self.buffer.add(&key, item, &snapshot, tenant, at)
                } else {
                    self.buffer.join(&key, item, at)
                };
                self.buffer.retain(&key, wire_bytes, _ingest_bytes);
                if at_limit && let Some(pending) = self.buffer.remove(&key) {
                    self.decide(key.clone(), pending, at, &mut out);
                }
                self.enforce_caps(&key.tenant, at, &mut out);
            }
        }
        out
    }
    pub(crate) fn tick(&mut self, at: Instant) -> Output {
        let mut out = Output::default();
        while let Some((key, pending)) = self.buffer.pop_due(at) {
            self.decide(key, pending, at, &mut out);
        }
        self.buffer.sweep(at);
        out
    }
    pub(crate) fn drain(&mut self, at: Instant) -> Output {
        let mut out = Output::default();
        while let Some((key, pending)) = self.buffer.pop_earliest() {
            self.decide(key, pending, at, &mut out);
        }
        out
    }
    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        self.buffer.next_deadline()
    }
}
// Waiting here propagates output pressure to bounded ingress. Export workers
// release room independently; the pipeline's drain deadline can abort the wait.
async fn send(out: Output, metrics: &Metrics) {
    let mut forwards = PendingForwards(out.forward.into_iter().peekable(), metrics);
    while let Some(first) = forwards.0.next() {
        let mut items = vec![first.item];
        let mut charges = vec![first.charges];
        while forwards.0.peek().is_some_and(|f| {
            Arc::ptr_eq(&f.plan, &first.plan) && Arc::ptr_eq(&f.tenant.entry, &first.tenant.entry)
        }) {
            let next = forwards.0.next().expect("peeked");
            items.push(next.item);
            charges.push(next.charges);
        }
        first
            .plan
            .send(
                &items,
                first.tenant.entry.held.clone(),
                &first.tenant.id,
                true,
            )
            .await;
        drop(items);
        drop(charges);
    }
}
struct PendingForwards<'a>(
    std::iter::Peekable<std::vec::IntoIter<Forward>>,
    &'a Metrics,
);

impl Drop for PendingForwards<'_> {
    fn drop(&mut self) {
        let reason = Loss::ForwardCancelled;
        self.1.lose(reason, self.0.len() as u64);
        if crate::drop_log::enabled() {
            let mut losses = crate::drop_log::Discards::default();
            for forward in self.0.by_ref() {
                losses.item(&forward.tenant.id, &forward.item);
            }
            losses.emit(reason.label());
        }
    }
}

struct PendingIngest(ItemRx);

impl Drop for PendingIngest {
    fn drop(&mut self) {
        if crate::drop_log::enabled() {
            self.0.close();
            let mut losses = crate::drop_log::Discards::default();
            while let Ok(queued) = self.0.try_recv() {
                losses.item(&queued.tenant.id, &queued.item);
            }
            losses.emit(Loss::IngestCancelled.label());
        }
    }
}

pub(crate) async fn run(
    mut sampler: SamplingState,
    rx: ItemRx,
    routes: Arc<Routes>,
    shutdown: CancellationToken,
) {
    let mut rx = PendingIngest(rx);
    loop {
        if shutdown.is_cancelled() {
            break;
        }
        tokio::select! {
            item = rx.0.recv() => { let Some(item) = item else { break }; send(sampler.offer(item, now()), &routes.metrics).await; }
            _ = sleep_until(sampler.next_deadline()) => send(sampler.tick(now()), &routes.metrics).await,
            _ = shutdown.cancelled() => break,
        }
    }
    rx.0.close();
    while let Some(item) = rx.0.recv().await {
        send(sampler.offer(item, now()), &routes.metrics).await;
    }
    send(sampler.drain(now()), &routes.metrics).await;
    drop(sampler);
    routes.finish().await;
}
async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at.into()).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use encore_telemetry::otlp::trace::v1::{Span, Status, status};

    use encore_telemetry::otlp::logs::v1::LogRecord;

    use super::*;
    use crate::item::{LogItem, Origin, SpanItem};
    use crate::policy::SamplingPolicy;
    use crate::tenant::TenantId;
    use crate::test_support::errors_only;
    use encore_telemetry::semconv::event;

    const MS: u64 = 1_000_000;

    fn span(trace: u8, id: u8, code: status::StatusCode) -> Item {
        let span = Span {
            trace_id: vec![trace; 16],
            span_id: vec![id; 8],
            end_time_unix_nano: MS,
            status: Some(Status {
                code: code as i32,
                message: String::new(),
            }),
            ..Default::default()
        };
        Item::Span(SpanItem::new(Arc::new(Origin::default()), span).unwrap())
    }

    fn ok(trace: u8, id: u8) -> Item {
        span(trace, id, status::StatusCode::Ok)
    }

    fn error(trace: u8, id: u8) -> Item {
        span(trace, id, status::StatusCode::Error)
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    /// `trace_idle_timeout`, `decision_timeout`; other limits out of the way.
    fn limits(trace_idle_timeout: Duration, decision_timeout: Duration) -> Limits {
        Limits {
            trace_idle_timeout,
            decision_timeout,
            span_limit: 1000,
            cache_capacity: 100,
            max_alloc: 1 << 20,
            decision_cache: 100,
            decision_ttl: secs(60),
        }
    }

    /// A sampler admitting items through its registry.
    struct Sampler {
        inner: SamplingState,
        registry: Arc<crate::registry::Registry>,
        policy: SamplingPolicy,
    }

    impl Sampler {
        fn new(policy: SamplingPolicy, limits: Limits) -> Self {
            Sampler {
                inner: crate::test_support::sampler(limits),
                registry: crate::test_support::registry(),
                policy,
            }
        }

        fn offer(&mut self, item: impl Into<TestItem>, now: Instant) -> Output {
            let TestItem(tenant, item) = item.into();
            let entry = self
                .registry
                .admit(&crate::test_support::admission(
                    tenant.key(),
                    0,
                    self.policy.clone(),
                ))
                .unwrap();
            self.inner
                .offer(crate::test_support::queued(entry, tenant, item), now)
        }
    }

    impl std::ops::Deref for Sampler {
        type Target = SamplingState;

        fn deref(&self) -> &SamplingState {
            &self.inner
        }
    }

    impl std::ops::DerefMut for Sampler {
        fn deref_mut(&mut self) -> &mut SamplingState {
            &mut self.inner
        }
    }

    /// Keeps errors: idle timeout 5s, decision timeout 30s.
    fn errors() -> Sampler {
        errors_within(limits(secs(5), secs(30)))
    }

    #[tokio::test]
    async fn a_trace_over_its_byte_limit_is_dropped_with_late_arrivals() {
        let at = now();
        let mut sampler = errors();
        sampler.inner.max_trace_bytes = error(1, 1).standalone_export_bytes();
        assert!(sampler.offer(error(1, 1), at).forward.is_empty());
        assert!(sampler.offer(error(1, 2), at).forward.is_empty());
        assert!(sampler.offer(error(1, 3), at).forward.is_empty());
        assert!(sampler.offer(error(2, 1), at).forward.is_empty());
        let drained = sampler.inner.drain(at);
        assert_eq!(drained.forward.len(), 1);
        assert_eq!(
            drained.forward[0].item.trace_id(),
            Some(crate::TraceId([2; 16]))
        );
    }

    fn errors_within(limits: Limits) -> Sampler {
        Sampler::new(errors_only(), limits)
    }

    fn buffered_within(limits: Limits) -> Sampler {
        Sampler::new(SamplingPolicy::keep_all(), limits)
    }

    fn buffer(s: &SamplingState) -> &TraceBuffer {
        &s.buffer
    }

    /// A payload event in trace `trace` (0: none).
    fn payload(trace: u8) -> Item {
        let record = LogRecord {
            trace_id: if trace == 0 { vec![] } else { vec![trace; 16] },
            span_id: vec![1; 8],
            event_name: event::ENCORE_PAYLOAD.into(),
            ..Default::default()
        };
        Item::Log(LogItem::new(Arc::new(Origin::default()), record))
    }

    fn traces(out: &Output) -> Vec<u8> {
        let mut ids: Vec<u8> = (out.forward.iter())
            .map(|i| i.trace_id().map_or(0, |t| t.0[0]))
            .collect();
        ids.dedup();
        ids
    }

    struct TestItem(TenantId, Item);
    impl From<Item> for TestItem {
        fn from(item: Item) -> Self {
            Self(TenantId::default(), item)
        }
    }
    fn of(tenant: &str, item: Item) -> TestItem {
        TestItem(TenantId::new(tenant), item)
    }

    #[test]
    fn equal_trace_ids_of_two_tenants_never_mix() {
        let mut s = errors();
        let t0 = Instant::now();
        s.offer(of("a", ok(1, 1)), t0);
        s.offer(of("b", error(1, 2)), t0);
        assert_eq!(buffer(&s).len(), 2);

        let out = s.tick(t0 + secs(5));
        let tenants: Vec<_> = out.forward.iter().map(|i| i.tenant().key()).collect();
        assert_eq!(tenants, ["b"]);

        // Late items follow their own tenant's decision.
        let late = t0 + secs(6);
        assert!(s.offer(of("a", error(1, 3)), late).forward.is_empty());
        assert_eq!(s.offer(of("b", ok(1, 4)), late).forward.len(), 1);
    }

    #[test]
    fn tail_keeps_and_drops_by_policy() {
        let mut s = errors();
        let t0 = Instant::now();
        s.offer(ok(1, 1), t0);
        s.offer(ok(1, 2), t0);
        s.offer(error(2, 1), t0);
        s.offer(ok(2, 2), t0);

        let out = s.tick(t0 + secs(5));
        assert_eq!(traces(&out), [2]);
        assert_eq!(out.forward.len(), 2);
    }

    #[test]
    fn idle_decides_a_short_trace_before_the_decision_timeout() {
        let mut s = errors();
        let t0 = Instant::now();
        s.offer(error(1, 1), t0);
        s.offer(ok(1, 2), t0 + secs(1));
        assert_eq!(s.next_deadline(), Some(t0 + secs(6)));
        assert!(s.tick(t0 + secs(5)).forward.is_empty());
        let out = s.tick(t0 + secs(6));
        assert_eq!(traces(&out), [1]);
        assert_eq!(out.forward.len(), 2);
    }

    #[test]
    fn a_late_item_within_the_idle_timeout_extends_it() {
        let mut s = errors();
        let t0 = Instant::now();
        s.offer(ok(1, 1), t0);
        assert!(s.tick(t0 + secs(4)).forward.is_empty());
        s.offer(error(1, 2), t0 + secs(4));
        assert_eq!(s.next_deadline(), Some(t0 + secs(9)));
        assert!(s.tick(t0 + secs(8)).forward.is_empty());
        let out = s.tick(t0 + secs(9));
        assert_eq!(traces(&out), [1]);
        assert_eq!(out.forward.len(), 2, "kept by the late error");
    }

    #[test]
    fn a_steady_trace_is_decided_at_the_decision_timeout() {
        let mut s = errors();
        let t0 = Instant::now();
        s.offer(error(1, 1), t0);
        for i in 1..=29 {
            let at = t0 + secs(i);
            assert!(s.tick(at).forward.is_empty(), "still buffering at {i}s");
            s.offer(ok(1, i as u8 + 1), at);
        }
        assert_eq!(s.next_deadline(), Some(t0 + secs(30)));
        let out = s.tick(t0 + secs(30));
        assert_eq!(traces(&out), [1]);
        assert_eq!(out.forward.len(), 30);
    }

    #[test]
    fn span_limit_decides_at_once_and_later_items_follow() {
        let mut s = errors_within(Limits {
            span_limit: 2,
            ..limits(secs(5), secs(30))
        });
        let t0 = Instant::now();

        // Kept: an error among the first two spans.
        assert!(s.offer(error(1, 1), t0).forward.is_empty());
        let out = s.offer(ok(1, 2), t0);
        assert_eq!(traces(&out), [1]);
        assert_eq!(out.forward.len(), 2);
        assert_eq!(traces(&s.offer(ok(1, 3), t0)), [1]);
        assert_eq!(traces(&s.offer(payload(1), t0)), [1]);

        // Dropped: no error among the first two; a later error is dropped too.
        s.offer(ok(2, 1), t0);
        let out = s.offer(ok(2, 2), t0);
        assert!(out.forward.is_empty());
        assert!(s.offer(error(2, 3), t0).forward.is_empty());
        assert!(buffer(&s).is_empty());
    }

    #[test]
    fn over_cache_capacity_the_oldest_is_decided() {
        let mut s = buffered_within(Limits {
            cache_capacity: 2,
            ..limits(secs(60), secs(60))
        });
        let t0 = Instant::now();
        s.offer(ok(1, 1), t0);
        s.offer(ok(2, 1), t0 + secs(1));
        s.offer(ok(1, 2), t0 + secs(2));
        let out = s.offer(ok(3, 1), t0 + secs(3));
        assert_eq!(traces(&out), [1]);
        assert_eq!(out.forward.len(), 2);
        assert_eq!(buffer(&s).len(), 2);
    }

    #[test]
    fn over_max_alloc_the_oldest_is_decided() {
        // Two spans fit; two and a payload event do not.
        let one = ok(1, 1).bytes();
        let mut s = buffered_within(Limits {
            max_alloc: one * 2 + payload(2).bytes() - 1,
            ..limits(secs(60), secs(60))
        });
        let t0 = Instant::now();
        s.offer(ok(1, 1), t0);
        let out = s.offer(ok(2, 1), t0 + secs(1));
        assert!(out.forward.is_empty(), "within max_alloc");
        let out = s.offer(payload(2), t0 + secs(2));
        assert_eq!(traces(&out), [1]);
        assert_eq!(buffer(&s).total_bytes(), one + payload(2).bytes());
    }

    #[test]
    fn tenant_capacity_decides_only_that_tenants_oldest() {
        let mut s = buffered_within(Limits {
            cache_capacity: 2,
            ..limits(secs(60), secs(60))
        });
        let t0 = Instant::now();
        s.offer(of("a", ok(1, 1)), t0);
        s.offer(of("b", ok(2, 1)), t0 + secs(1));
        s.offer(of("b", ok(3, 1)), t0 + secs(2));
        let out = s.offer(of("b", ok(4, 1)), t0 + secs(3));
        assert_eq!(traces(&out), [2], "tenant b's oldest, not trace 1");
        assert_eq!(buffer(&s).len(), 3);
    }

    #[test]
    fn tenant_encoded_byte_cap_decides_only_that_tenants_oldest() {
        let one = ok(1, 1).bytes();
        let mut s = buffered_within(Limits {
            max_alloc: one * 2 + payload(3).bytes() - 1,
            ..limits(secs(60), secs(60))
        });
        let t0 = Instant::now();
        s.offer(of("a", ok(1, 1)), t0);
        s.offer(of("b", ok(2, 1)), t0 + secs(1));
        s.offer(of("b", ok(3, 1)), t0 + secs(2));
        let out = s.offer(of("b", payload(3)), t0 + secs(3));
        assert_eq!(traces(&out), [2], "tenant b's oldest, not trace 1");
        assert_eq!(buffer(&s).bytes(&TenantId::new("a")), one);
        assert_eq!(
            buffer(&s).bytes(&TenantId::new("b")),
            one + payload(3).bytes()
        );
    }

    #[test]
    fn over_max_buffered_bytes_the_heaviest_tenants_oldest_is_decided() {
        let one = ok(1, 1).bytes();
        let mut s = buffered_within(limits(secs(60), secs(60)));
        s.inner = SamplingState::new(
            limits(secs(60), secs(60)),
            one * 4,
            1_000_000,
            Default::default(),
        );
        let t0 = Instant::now();
        s.offer(of("light", ok(1, 1)), t0);
        for trace in [2, 3, 4] {
            s.offer(of("heavy", ok(trace, 1)), t0 + secs(1));
        }
        // Over the cap by the light tenant's item: the heavy one pays.
        let out = s.offer(of("light", ok(5, 1)), t0 + secs(2));
        assert_eq!(traces(&out), [2]);
        let tenants: Vec<_> = out.forward.iter().map(|i| i.tenant().key()).collect();
        assert_eq!(tenants, ["heavy"]);
        assert_eq!(buffer(&s).total_bytes(), one * 4);
    }

    #[test]
    fn a_decision_is_forgotten_after_its_ttl() {
        let mut s = errors_within(Limits {
            decision_ttl: secs(10),
            ..limits(secs(5), secs(30))
        });
        let t0 = Instant::now();
        s.offer(error(1, 1), t0);
        assert_eq!(traces(&s.tick(t0 + secs(5))), [1]);
        assert!(buffer(&s).is_empty());
        let late = s.offer(ok(1, 2), t0 + secs(14));
        assert_eq!(traces(&late), [1], "remembered");

        // Forgotten: a late span starts a new trace, decided on its own.
        let out = s.offer(ok(1, 3), t0 + secs(15));
        assert!(out.forward.is_empty());
        assert_eq!(buffer(&s).len(), 1);
        let out = s.tick(t0 + secs(20));
        assert!(out.forward.is_empty());
        assert!(buffer(&s).is_empty(), "decided, and dropped");
    }

    #[test]
    fn late_spans_follow_cached_decision() {
        let mut s = errors();
        let t0 = Instant::now();
        s.offer(ok(1, 1), t0);
        s.offer(error(2, 1), t0);
        s.tick(t0 + secs(5));

        let late = t0 + secs(6);
        assert!(s.offer(error(1, 2), late).forward.is_empty());
        assert_eq!(traces(&s.offer(ok(2, 2), late)), [2]);
        assert!(buffer(&s).is_empty(), "late spans are not buffered");
    }

    #[test]
    fn drain_decides_everything() {
        let mut s = errors();
        let t0 = Instant::now();
        s.offer(ok(1, 1), t0);
        s.offer(error(2, 1), t0);
        let out = s.drain(t0);
        assert_eq!(traces(&out), [2]);
        assert!(buffer(&s).is_empty());
        assert!(s.offer(error(1, 2), t0).forward.is_empty(), "1 was dropped");
    }

    #[test]
    fn keeping_every_trace_forwards_payload_events() {
        let mut s = Sampler::new(SamplingPolicy::keep_all(), DEFAULT_LIMITS);
        let at = Instant::now();
        assert!(s.offer(payload(1), at).forward.is_empty());
        assert_eq!(traces(&s.drain(at)), [1]);
    }

    #[test]
    fn payload_events_join_their_trace_decision() {
        let mut s = errors();
        let t0 = Instant::now();
        let out = s.offer(payload(2), t0);
        assert!(out.forward.is_empty(), "it waits for the decision");
        s.offer(error(2, 1), t0);

        let out = s.tick(t0 + secs(5));
        assert_eq!(traces(&out), [2]);
        assert_eq!(out.forward.iter().filter(|i| i.is_log()).count(), 1);

        // Late payload events follow the decision.
        let out = s.offer(payload(2), t0 + secs(6));
        assert_eq!(traces(&out), [2]);
    }

    #[test]
    fn payload_events_of_a_dropped_trace_are_discarded() {
        let mut s = errors();
        let t0 = Instant::now();
        s.offer(payload(1), t0);
        s.offer(ok(1, 1), t0);
        let out = s.tick(t0 + secs(5));
        assert!(out.forward.is_empty());

        let out = s.offer(payload(1), t0 + secs(6));
        assert!(out.forward.is_empty());
    }

    #[test]
    fn log_records_without_a_trace_are_discarded() {
        let mut s = errors();
        let out = s.offer(payload(0), Instant::now());
        assert!(out.forward.is_empty());
        assert_eq!(s.next_deadline(), None, "nothing buffered");
    }
}
