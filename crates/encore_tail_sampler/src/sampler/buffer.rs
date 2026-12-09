//! Spans and payload events buffered per tenant and trace until the
//! decision, ordered by deadline and, per tenant, by arrival, and each
//! tenant's decisions, remembered for late items.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::destination::Plan;
use crate::item::TenantHandle;
use crate::item::{Item, LogItem, SpanItem, TraceId};
use crate::registry::Snapshot;
use crate::sampler::Limits;
use crate::tenant::TenantId;

/// A trace of one tenant: equal trace ids of different tenants are
/// different traces.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct TraceKey {
    pub tenant: TenantId,
    pub trace_id: TraceId,
}

impl TraceKey {
    pub(crate) fn of(tenant: &TenantId, item: &Item) -> Option<Self> {
        Some(Self {
            tenant: tenant.clone(),
            trace_id: item.trace_id()?,
        })
    }
}

#[derive(Debug)]
pub(crate) struct PendingTrace {
    /// The policy snapshot selected when the sampler created this trace.
    pub snapshot: Arc<Snapshot>,
    pub tenant: TenantHandle,
    pub spans: Vec<SpanItem>,
    pub payloads: Vec<LogItem>,
    pub bytes: usize,
    pub(crate) charges: Vec<Arc<crate::receive::IngestCharge>>,
    pub(crate) wire_bytes: usize,
    /// When the first item arrived.
    pub first: Instant,
    /// When the latest item arrived.
    pub last: Instant,
    /// Arrival order among buffered traces.
    seq: u64,
}

impl PendingTrace {
    /// When the trace is decided: [`idle_at`](Self::idle_at) or
    /// [`timeout_at`](Self::timeout_at), whichever is earlier.
    pub(crate) fn deadline(&self, limits: &Limits) -> Instant {
        self.idle_at(limits).min(self.timeout_at(limits))
    }

    /// `trace_idle_timeout` after the last item.
    pub(crate) fn idle_at(&self, limits: &Limits) -> Instant {
        later(self.last, limits.trace_idle_timeout)
    }

    /// `decision_timeout` after the first item.
    pub(crate) fn timeout_at(&self, limits: &Limits) -> Instant {
        later(self.first, limits.decision_timeout)
    }

    pub(crate) fn at_span_limit(&self, limits: &Limits) -> bool {
        self.spans.len() >= limits.span_limit
    }
}

/// The longest wait a deadline is set to, so limits built in code with
/// any [`Duration`] never overflow an [`Instant`].
const FAR_FUTURE: Duration = Duration::from_secs(100 * 365 * 24 * 60 * 60);

/// `wait` after `at`, the wait capped at [`FAR_FUTURE`]; `at` if even that
/// overflows the clock.
fn later(at: Instant, wait: Duration) -> Instant {
    at.checked_add(wait.min(FAR_FUTURE)).unwrap_or(at)
}

/// A tenant's buffer limit its buffered traces exceed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cap {
    CacheCapacity,
    MaxAlloc,
}

/// How often tenants without buffered traces have their expired decisions
/// forgotten, and are forgotten once they have none.
pub(crate) const SWEEP_INTERVAL: Duration = Duration::from_secs(10);

/// Pending traces, indexed by deadline and, per tenant, by arrival, and
/// each tenant's decisions.
///
/// Immutable operator limits apply independently to each tenant's traces
/// and decisions. All tenants' bytes together are
/// held to `max_buffered_bytes`; tenants are indexed by the bytes they
/// buffer, so the heaviest is found in `O(log tenants)`.
#[derive(Debug)]
pub(crate) struct TraceBuffer {
    limits: Limits,
    traces: HashMap<TraceKey, PendingTrace>,
    deadlines: BTreeMap<(Instant, u64), TraceKey>,
    tenants: HashMap<TenantId, TenantBuffer>,
    /// Every tenant in `tenants`, by the bytes it buffers.
    by_bytes: BTreeSet<(usize, TenantId)>,
    total_bytes: usize,
    max_buffered_bytes: usize,
    next_seq: u64,
    /// When tenants are next swept; `None` while there are none.
    next_sweep: Option<Instant>,
    decisions: DecisionCache,
}

/// One tenant's share of a [`TraceBuffer`].
#[derive(Debug)]
struct TenantBuffer {
    /// Its traces by arrival.
    arrivals: BTreeMap<u64, TraceId>,
    bytes: usize,
}

impl TenantBuffer {
    fn new() -> Self {
        TenantBuffer {
            arrivals: BTreeMap::new(),
            bytes: 0,
        }
    }
}

/// Moves `tenant` from `old` to `new` bytes in `by_bytes`.
fn rekey(by_bytes: &mut BTreeSet<(usize, TenantId)>, tenant: &TenantId, old: usize, new: usize) {
    if old == new {
        return;
    }
    let tenant = by_bytes
        .take(&(old, tenant.clone()))
        .map_or_else(|| tenant.clone(), |(_, t)| t);
    by_bytes.insert((new, tenant));
}

impl TraceBuffer {
    pub(crate) fn report_cancelled(&self, metrics: &crate::Metrics) {
        let reason = crate::metrics::Loss::TraceBufferCancelled;
        let log = crate::drop_log::enabled();
        let mut losses = crate::drop_log::Discards::default();
        let mut count = 0;
        for trace in self.traces.values() {
            let (spans, logs) = (trace.spans.len() as u64, trace.payloads.len() as u64);
            count += spans + logs;
            if log {
                losses.add(&trace.tenant.id, spans, logs);
            }
        }
        metrics.lose(reason, count);
        losses.emit(reason.label());
    }

    /// Immutable tenant limits and sampler-wide encoded-byte cap.
    pub(crate) fn new(limits: Limits, max_buffered_bytes: usize, max_decisions: usize) -> Self {
        TraceBuffer {
            limits,
            traces: HashMap::new(),
            deadlines: BTreeMap::new(),
            tenants: HashMap::new(),
            by_bytes: BTreeSet::new(),
            total_bytes: 0,
            max_buffered_bytes,
            next_seq: 0,
            next_sweep: None,
            decisions: DecisionCache::new(max_decisions, limits.decision_ttl)
                .with_tenant_cap(limits.decision_cache),
        }
    }

    /// Buffers `item` with the trace's policy snapshot when absent.
    /// Returns whether the trace is at its span limit.
    pub(crate) fn add(
        &mut self,
        key: &TraceKey,
        item: Item,
        snapshot: &Arc<Snapshot>,
        tenant: TenantHandle,
        now: Instant,
    ) -> bool {
        self.register(&key.tenant, now);
        if !self.traces.contains_key(key) {
            let seq = self.next_seq;
            self.next_seq += 1;
            self.tenants
                .get_mut(&key.tenant)
                .expect("registered")
                .arrivals
                .insert(seq, key.trace_id);
            let pending = PendingTrace {
                snapshot: snapshot.clone(),
                tenant,
                spans: Vec::new(),
                payloads: Vec::new(),
                bytes: 0,
                charges: Vec::new(),
                wire_bytes: 0,
                first: now,
                last: now,
                seq,
            };
            self.traces.insert(key.clone(), pending);
        }
        self.join(key, item, now)
    }

    fn register(&mut self, key: &TenantId, now: Instant) -> &mut TenantBuffer {
        if !self.tenants.contains_key(key) {
            self.tenants.insert(key.clone(), TenantBuffer::new());
            self.by_bytes.insert((0, key.clone()));
            if self.next_sweep.is_none() {
                self.next_sweep = Some(later(now, SWEEP_INTERVAL));
            }
        }
        self.tenants.get_mut(key).expect("inserted")
    }

    /// Adds `item` to `key`'s trace if buffered. Returns whether the trace
    /// is at its span limit.
    pub(crate) fn join(&mut self, key: &TraceKey, item: Item, now: Instant) -> bool {
        let Some(pending) = self.traces.get_mut(key) else {
            return false;
        };
        let bytes = item.bytes();
        self.deadlines
            .remove(&(pending.deadline(&self.limits), pending.seq));
        pending.last = pending.last.max(now);
        match item {
            Item::Span(span) => pending.spans.push(span),
            Item::Log(log) => pending.payloads.push(log),
        }
        pending.bytes += bytes;
        self.deadlines
            .insert((pending.deadline(&self.limits), pending.seq), key.clone());
        self.total_bytes += bytes;
        if let Some(tenant) = self.tenants.get_mut(&key.tenant) {
            let old = tenant.bytes;
            tenant.bytes += bytes;
            rekey(&mut self.by_bytes, &key.tenant, old, tenant.bytes);
        }
        pending.at_span_limit(&self.limits)
    }

    pub(crate) fn wire_bytes(&self, key: &TraceKey) -> usize {
        self.traces.get(key).map_or(0, |pending| pending.wire_bytes)
    }

    pub(crate) fn retain(
        &mut self,
        key: &TraceKey,
        bytes: usize,
        charge: Option<Arc<crate::receive::IngestCharge>>,
    ) {
        let pending = self.traces.get_mut(key).expect("buffered trace");
        pending.wire_bytes += bytes;
        pending.charges.extend(charge);
    }

    pub(crate) fn contains(&self, key: &TraceKey) -> bool {
        self.traces.contains_key(key)
    }

    /// The earliest trace deadline, or the next sweep if earlier.
    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        let trace = self.deadlines.first_key_value().map(|((at, _), _)| *at);
        match (trace, self.next_sweep) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Pops the trace with the earliest deadline if it is due.
    pub(crate) fn pop_due(&mut self, now: Instant) -> Option<(TraceKey, PendingTrace)> {
        let (&(deadline, _), key) = self.deadlines.first_key_value()?;
        if deadline > now {
            return None;
        }
        let key = key.clone();
        self.remove(&key).map(|pending| (key, pending))
    }

    /// Pops the trace with the earliest deadline, due or not.
    pub(crate) fn pop_earliest(&mut self) -> Option<(TraceKey, PendingTrace)> {
        let key = self.deadlines.first_key_value()?.1.clone();
        self.remove(&key).map(|pending| (key, pending))
    }

    /// Pops `tenant`'s trace whose first item arrived first.
    pub(crate) fn pop_oldest(&mut self, tenant: &TenantId) -> Option<(TraceKey, PendingTrace)> {
        let (_, &trace_id) = self.tenants.get(tenant)?.arrivals.first_key_value()?;
        let key = TraceKey {
            tenant: tenant.clone(),
            trace_id,
        };
        self.remove(&key).map(|pending| (key, pending))
    }

    pub(crate) fn remove(&mut self, key: &TraceKey) -> Option<PendingTrace> {
        let pending = self.traces.remove(key)?;
        self.deadlines
            .remove(&(pending.deadline(&self.limits), pending.seq));
        self.total_bytes -= pending.bytes;
        if let Some(tenant) = self.tenants.get_mut(&key.tenant) {
            tenant.arrivals.remove(&pending.seq);
            let old = tenant.bytes;
            tenant.bytes -= pending.bytes;
            rekey(&mut self.by_bytes, &key.tenant, old, tenant.bytes);
            if tenant.arrivals.is_empty() {
                self.by_bytes.remove(&(tenant.bytes, key.tenant.clone()));
                self.tenants.remove(&key.tenant);
            }
        }
        Some(pending)
    }

    /// The limit `tenant`'s buffered traces are over, if any.
    pub(crate) fn over(&self, tenant: &TenantId) -> Option<Cap> {
        let t = self.tenants.get(tenant)?;
        if t.arrivals.len() > self.limits.cache_capacity {
            Some(Cap::CacheCapacity)
        } else if t.bytes > self.limits.max_alloc {
            Some(Cap::MaxAlloc)
        } else {
            None
        }
    }

    /// While all tenants together buffer more than `max_buffered_bytes`,
    /// the tenant buffering the most.
    pub(crate) fn heaviest_over_cap(&self) -> Option<&TenantId> {
        if self.total_bytes <= self.max_buffered_bytes {
            return None;
        }
        self.by_bytes.last().map(|(_, tenant)| tenant)
    }

    pub(crate) fn sweep(&mut self, now: Instant) {
        self.decisions.expire(now);
        self.next_sweep = (!self.tenants.is_empty() || !self.decisions.is_empty())
            .then(|| later(now, SWEEP_INTERVAL));
    }
    pub(crate) fn seen(&mut self, key: &TraceKey, now: Instant) -> Option<Decision> {
        self.decisions.get(key, now)
    }
    pub(crate) fn decided(&mut self, key: TraceKey, decision: Decision, now: Instant) {
        self.decisions.insert(key, decision, now);
        if self.next_sweep.is_none() {
            self.next_sweep = Some(later(now, SWEEP_INTERVAL));
        }
    }
    #[cfg(test)]
    /// Tenants held: with buffered traces or remembered decisions.
    pub(crate) fn tenants(&self) -> usize {
        self.tenants
            .keys()
            .chain(self.decisions.tenants.keys())
            .collect::<std::collections::HashSet<_>>()
            .len()
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.traces.len()
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.traces.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Bytes `tenant` buffers.
    #[cfg(test)]
    pub(crate) fn bytes(&self, tenant: &TenantId) -> usize {
        self.tenants.get(tenant).map_or(0, |t| t.bytes)
    }
}

#[derive(Debug, Clone)]
pub(crate) enum Decision {
    Keep(Arc<Plan>),
    Drop,
    Oversized,
}
#[cfg(test)]
impl PartialEq for Decision {
    fn eq(&self, other: &Self) -> bool {
        matches!(
            (self, other),
            (Self::Drop, Self::Drop)
                | (Self::Oversized, Self::Oversized)
                | (Self::Keep(_), Self::Keep(_))
        )
    }
}
#[derive(Debug)]
struct CachedDecision {
    decision: Decision,
    seq: u64,
    at: Instant,
}
/// Exact-removal indexes: no FIFO tombstones under tenant churn.
#[derive(Debug)]
pub(crate) struct DecisionCache {
    map: HashMap<TraceKey, CachedDecision>,
    order: BTreeMap<u64, TraceKey>,
    expiry: BTreeMap<(Instant, u64), TraceKey>,
    tenants: HashMap<TenantId, BTreeMap<u64, TraceKey>>,
    seq: u64,
    cap: usize,
    tenant_cap: usize,
    ttl: Duration,
}
impl DecisionCache {
    pub(crate) fn new(cap: usize, ttl: Duration) -> Self {
        Self {
            map: HashMap::new(),
            order: BTreeMap::new(),
            expiry: BTreeMap::new(),
            tenants: HashMap::new(),
            seq: 0,
            cap,
            tenant_cap: cap,
            ttl,
        }
    }
    fn with_tenant_cap(mut self, cap: usize) -> Self {
        self.tenant_cap = cap;
        self
    }
    pub(crate) fn get(&mut self, key: &TraceKey, now: Instant) -> Option<Decision> {
        self.expire(now);
        self.map.get(key).map(|c| c.decision.clone())
    }
    fn remove(&mut self, key: &TraceKey) {
        if let Some(c) = self.map.remove(key) {
            self.order.remove(&c.seq);
            self.expiry.remove(&(c.at, c.seq));
            if let Some(t) = self.tenants.get_mut(&key.tenant) {
                t.remove(&c.seq);
                if t.is_empty() {
                    self.tenants.remove(&key.tenant);
                }
            }
        }
    }
    pub(crate) fn insert(&mut self, key: TraceKey, decision: Decision, now: Instant) {
        self.expire(now);
        if self.map.contains_key(&key) {
            return;
        }
        let seq = self.seq;
        self.seq = self.seq.wrapping_add(1);
        self.order.insert(seq, key.clone());
        self.expiry.insert((now, seq), key.clone());
        let tenant = key.tenant.clone();
        self.tenants
            .entry(tenant.clone())
            .or_default()
            .insert(seq, key.clone());
        self.map.insert(
            key,
            CachedDecision {
                decision,
                seq,
                at: now,
            },
        );
        while self
            .tenants
            .get(&tenant)
            .is_some_and(|t| t.len() > self.tenant_cap)
        {
            let key = self.tenants[&tenant]
                .first_key_value()
                .expect("nonempty")
                .1
                .clone();
            self.remove(&key);
        }
        while self.map.len() > self.cap {
            let key = self.order.first_key_value().expect("nonempty").1.clone();
            self.remove(&key);
        }
    }
    pub(crate) fn expire(&mut self, now: Instant) {
        while let Some((&(at, _), key)) = self.expiry.first_key_value() {
            if later(at, self.ttl) > now {
                break;
            }
            let key = key.clone();
            self.remove(&key);
        }
    }
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.map.len()
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use encore_telemetry::otlp::trace::v1::Span;

    use super::*;
    use crate::item::Origin;
    use crate::runtime::DEFAULT_MAX_BUFFERED_BYTES;

    fn id(trace: u8) -> TraceKey {
        TraceKey {
            tenant: TenantId::default(),
            trace_id: TraceId([trace; 16]),
        }
    }

    fn key(tenant: &str, trace: u8) -> TraceKey {
        TraceKey {
            tenant: TenantId::new(tenant),
            trace_id: TraceId([trace; 16]),
        }
    }

    fn span(trace: u8) -> Item {
        Item::Span(
            SpanItem::new(
                Arc::new(Origin::default()),
                Span {
                    trace_id: vec![trace; 16],
                    span_id: vec![1; 8],
                    end_time_unix_nano: 1,
                    ..Default::default()
                },
            )
            .unwrap(),
        )
    }

    /// A buffer whose traces are added with keep-all policies, within
    /// `limits`.
    struct Buf {
        inner: TraceBuffer,
        snapshot: Arc<Snapshot>,
        entry: Arc<crate::registry::Entry>,
    }

    impl Buf {
        fn new(limits: Limits) -> Self {
            let registry = crate::test_support::registry();
            let entry = registry
                .admit(&crate::test_support::admission(
                    "default",
                    0,
                    crate::SamplingPolicy::keep_all(),
                ))
                .unwrap();
            let snapshot = crate::sync::lock(&entry.state).snapshot.clone();
            Buf {
                inner: TraceBuffer::new(limits, DEFAULT_MAX_BUFFERED_BYTES, 1_000_000),
                snapshot,
                entry,
            }
        }

        fn add(&mut self, key: &TraceKey, item: Item, now: Instant) -> bool {
            self.inner.add(
                key,
                item,
                &self.snapshot,
                TenantHandle {
                    id: key.tenant.clone(),
                    entry: self.entry.clone(),
                },
                now,
            )
        }
    }

    impl Buf {
        fn decided(&mut self, key: TraceKey, decision: Decision, at: Instant) {
            self.inner.decided(key, decision, at);
        }
    }
    struct Cache(DecisionCache);
    impl Cache {
        fn new(cap: usize, ttl: Duration) -> Self {
            Self(DecisionCache::new(cap, ttl))
        }
        fn insert(&mut self, key: TraceKey, decision: Decision, at: Instant) {
            self.0.insert(key, decision, at);
        }
    }
    impl std::ops::Deref for Cache {
        type Target = DecisionCache;
        fn deref(&self) -> &DecisionCache {
            &self.0
        }
    }
    impl std::ops::DerefMut for Cache {
        fn deref_mut(&mut self) -> &mut DecisionCache {
            &mut self.0
        }
    }
    impl std::ops::Deref for Buf {
        type Target = TraceBuffer;

        fn deref(&self) -> &TraceBuffer {
            &self.inner
        }
    }

    impl std::ops::DerefMut for Buf {
        fn deref_mut(&mut self) -> &mut TraceBuffer {
            &mut self.inner
        }
    }

    fn limits(trace_idle_timeout: Duration, decision_timeout: Duration) -> Limits {
        Limits {
            trace_idle_timeout,
            decision_timeout,
            span_limit: 1000,
            cache_capacity: 1000,
            max_alloc: 1 << 20,
            decision_cache: 1000,
            decision_ttl: Duration::from_secs(60),
        }
    }

    #[test]
    fn deadline_order() {
        let wait = Duration::from_secs(1);
        let mut buf = Buf::new(limits(wait, wait));
        let t0 = Instant::now();
        buf.add(&id(1), span(1), t0);
        buf.add(&id(2), span(2), t0 + Duration::from_millis(10));
        buf.add(&id(1), span(1), t0 + Duration::from_millis(20));
        assert_eq!(buf.len(), 2);

        assert!(buf.pop_due(t0 + Duration::from_millis(500)).is_none());
        let (trace_id, pending) = buf.pop_due(t0 + wait).unwrap();
        assert_eq!(trace_id, id(1));
        assert_eq!(pending.spans.len(), 2);
        assert!(buf.pop_due(t0 + wait).is_none());
        let (trace_id, _) = buf.pop_due(t0 + wait + Duration::from_millis(10)).unwrap();
        assert_eq!(trace_id, id(2));
        assert!(buf.is_empty());
        assert_eq!(buf.total_bytes(), 0);
    }

    #[test]
    fn huge_timeouts_saturate() {
        let mut buf = Buf::new(limits(Duration::MAX, Duration::MAX));
        let t0 = Instant::now();
        buf.add(&id(1), span(1), t0);
        buf.add(&id(1), span(1), t0 + Duration::from_secs(1));
        assert!(
            buf.pop_due(t0 + Duration::from_secs(86_400 * 365))
                .is_none()
        );
    }

    #[test]
    fn idle_counts_from_the_last_item_capped_by_the_decision_timeout() {
        let secs = Duration::from_secs;
        let mut buf = Buf::new(limits(secs(2), secs(5)));
        let t0 = Instant::now();
        buf.add(&id(1), span(1), t0);
        assert_eq!(buf.next_deadline(), Some(t0 + secs(2)));
        buf.add(&id(1), span(1), t0 + secs(1));
        assert_eq!(buf.next_deadline(), Some(t0 + secs(3)));
        buf.add(&id(1), span(1), t0 + secs(2));
        assert_eq!(buf.next_deadline(), Some(t0 + secs(4)));
        buf.add(&id(1), span(1), t0 + secs(4));
        assert_eq!(buf.next_deadline(), Some(t0 + secs(5)), "decision timeout");
    }

    #[test]
    fn oldest_by_arrival() {
        let wait = Duration::from_secs(1);
        let mut buf = Buf::new(limits(wait, wait));
        let t0 = Instant::now();
        buf.add(&id(2), span(2), t0);
        buf.add(&id(1), span(1), t0);
        buf.add(&id(2), span(2), t0);
        buf.add(&key("b", 3), span(3), t0);
        let tenant = TenantId::default();
        assert_eq!(buf.pop_oldest(&tenant).unwrap().0, id(2));
        assert_eq!(buf.pop_oldest(&tenant).unwrap().0, id(1));
        assert!(buf.pop_oldest(&tenant).is_none(), "its own only");
        assert_eq!(buf.len(), 1);
    }

    #[test]
    fn over_cache_capacity_or_max_alloc() {
        let one = span(1).bytes();
        let wait = Duration::from_secs(1);
        let mut buf = Buf::new(Limits {
            cache_capacity: 2,
            max_alloc: one * 3,
            ..limits(wait, wait)
        });
        let t0 = Instant::now();
        let tenant = TenantId::default();
        buf.add(&id(1), span(1), t0);
        buf.add(&id(2), span(2), t0);
        assert_eq!(buf.over(&tenant), None);
        buf.add(&id(3), span(3), t0);
        assert_eq!(buf.over(&tenant), Some(Cap::CacheCapacity));
        buf.pop_oldest(&tenant);
        buf.add(&id(2), span(2), t0);
        buf.add(&id(2), span(2), t0);
        assert_eq!(buf.over(&tenant), Some(Cap::MaxAlloc));
    }

    #[test]
    fn tenant_trace_and_decision_caps_are_isolated() {
        let wait = Duration::from_secs(1);
        let mut buf = Buf::new(Limits {
            cache_capacity: 1,
            decision_cache: 1,
            ..limits(wait, wait)
        });
        let t0 = Instant::now();
        buf.add(&key("a", 1), span(1), t0);
        buf.add(&key("b", 1), span(1), t0);
        buf.add(&key("b", 2), span(2), t0);
        assert_eq!(buf.over(&TenantId::new("b")), Some(Cap::CacheCapacity));
        assert_eq!(buf.over(&TenantId::new("a")), None);
        buf.decided(key("a", 1), Decision::Keep(Plan::empty()), t0);
        buf.decided(key("b", 1), Decision::Drop, t0);
        buf.decided(key("b", 2), Decision::Keep(Plan::empty()), t0);
        assert_eq!(buf.seen(&key("b", 1), t0), None);
        assert_eq!(
            buf.seen(&key("a", 1), t0),
            Some(Decision::Keep(Plan::empty()))
        );
    }

    #[test]
    fn over_max_buffered_bytes_the_heaviest_tenant_pays() {
        let one = span(1).bytes();
        let wait = Duration::from_secs(1);
        let mut buf = Buf::new(limits(wait, wait));
        buf.inner.max_buffered_bytes = one * 3;
        let t0 = Instant::now();
        buf.add(&key("a", 1), span(1), t0);
        buf.add(&key("b", 1), span(1), t0);
        buf.add(&key("b", 2), span(2), t0);
        assert_eq!(buf.heaviest_over_cap(), None, "at the cap");
        buf.add(&key("a", 2), span(2), t0);
        buf.add(&key("b", 3), span(3), t0);
        assert_eq!(buf.heaviest_over_cap(), Some(&TenantId::new("b")));
        assert_eq!(buf.bytes(&TenantId::new("b")), one * 3);

        let (oldest, _) = buf.pop_oldest(&TenantId::new("b")).unwrap();
        assert_eq!(oldest, key("b", 1));
        buf.remove(&key("b", 2));
        assert_eq!(buf.heaviest_over_cap(), None);
        assert_eq!(buf.bytes(&TenantId::new("b")), one);
    }

    #[test]
    fn a_sweep_forgets_tenants_without_traces_once_their_decisions_expire() {
        let secs = Duration::from_secs;
        let mut buf = Buf::new(Limits {
            decision_ttl: secs(15),
            ..limits(secs(1), secs(1))
        });
        let t0 = Instant::now();
        buf.add(&id(1), span(1), t0);
        assert_eq!(buf.next_deadline(), Some(t0 + secs(1)));
        let (key, _) = buf.pop_due(t0 + secs(1)).unwrap();
        buf.decided(key, Decision::Keep(Plan::empty()), t0 + secs(1));
        assert_eq!(buf.next_deadline(), Some(t0 + SWEEP_INTERVAL));

        buf.sweep(t0 + SWEEP_INTERVAL);
        assert_eq!(buf.tenants(), 1, "a decision held");
        buf.sweep(t0 + secs(16) + SWEEP_INTERVAL);
        assert_eq!(buf.tenants(), 0);
        assert_eq!(buf.next_deadline(), None);
    }

    #[test]
    fn tenants_have_their_own_traces_and_decisions() {
        let (a, b) = (key("a", 1), key("b", 1));
        let wait = Duration::from_secs(1);
        let mut buf = Buf::new(limits(wait, wait));
        let t0 = Instant::now();
        buf.add(&a, span(1), t0);
        buf.add(&b, span(1), t0);
        buf.add(&b, span(1), t0);
        assert_eq!(buf.len(), 2);
        assert_eq!(buf.remove(&a).unwrap().spans.len(), 1);
        assert_eq!(buf.remove(&b).unwrap().spans.len(), 2);

        buf.decided(a.clone(), Decision::Keep(Plan::empty()), t0);
        assert_eq!(buf.seen(&a, t0), Some(Decision::Keep(Plan::empty())));
        assert_eq!(buf.seen(&b, t0), None);
    }

    #[test]
    fn trace_deadlines_use_independent_arrival_times() {
        let secs = Duration::from_secs;
        let mut buf = Buf::new(limits(secs(2), secs(2)));
        let t0 = Instant::now();
        buf.add(&key("a", 1), span(1), t0);
        buf.add(&key("b", 1), span(1), t0 + secs(1));
        assert_eq!(buf.pop_due(t0 + secs(2)).unwrap().0, key("a", 1));
        assert!(buf.pop_due(t0 + secs(2)).is_none());
        assert_eq!(buf.pop_due(t0 + secs(3)).unwrap().0, key("b", 1));
    }

    #[test]
    fn decision_cache_evicts_fifo() {
        let t0 = Instant::now();
        let mut cache = Cache::new(2, Duration::from_secs(60));
        cache.insert(id(1), Decision::Keep(Plan::empty()), t0);
        cache.insert(id(2), Decision::Drop, t0);
        cache.insert(id(3), Decision::Keep(Plan::empty()), t0);
        assert_eq!(cache.get(&id(1), t0), None);
        assert_eq!(cache.get(&id(2), t0), Some(Decision::Drop));
        assert_eq!(cache.get(&id(3), t0), Some(Decision::Keep(Plan::empty())));
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn decisions_expire_after_their_ttl() {
        let t0 = Instant::now();
        let secs = Duration::from_secs;
        let mut cache = Cache::new(10, secs(5));
        cache.insert(id(1), Decision::Keep(Plan::empty()), t0);
        cache.insert(id(2), Decision::Drop, t0 + secs(2));
        assert_eq!(
            cache.get(&id(1), t0 + secs(4)),
            Some(Decision::Keep(Plan::empty()))
        );
        assert_eq!(cache.get(&id(1), t0 + secs(5)), None);
        assert_eq!(cache.get(&id(2), t0 + secs(5)), Some(Decision::Drop));
        // Inserting expires too.
        cache.insert(id(3), Decision::Keep(Plan::empty()), t0 + secs(7));
        assert_eq!(cache.len(), 1);
        cache.expire(t0 + secs(12));
        assert!(cache.is_empty());
    }
}

#[cfg(test)]
mod global_cache_tests {
    use super::*;
    fn key(tenant: &str, id: u8) -> TraceKey {
        TraceKey {
            tenant: TenantId::new(tenant),
            trace_id: TraceId([id; 16]),
        }
    }
    #[test]
    fn global_eviction_and_tenant_churn_bound_every_index() {
        let at = Instant::now();

        let mut cache = DecisionCache::new(4, Duration::from_secs(60)).with_tenant_cap(2);
        cache.insert(key("live", 1), Decision::Drop, at);
        for n in 0..10_000 {
            cache.insert(
                key("churn", (n % 250) as u8),
                Decision::Keep(Plan::empty()),
                at,
            );
            assert!(cache.map.len() <= 4);
            assert_eq!(cache.order.len(), cache.map.len());
            assert_eq!(cache.expiry.len(), cache.map.len());
            assert_eq!(
                cache.tenants.values().map(BTreeMap::len).sum::<usize>(),
                cache.map.len()
            );
            assert!(cache.tenants.len() <= cache.map.len());
        }
        assert_eq!(cache.get(&key("live", 1), at), Some(Decision::Drop));
        for n in 0..20 {
            cache.insert(key(&format!("tenant-{n}"), 1), Decision::Drop, at);
        }
        assert_eq!(cache.map.len(), 4);
        assert_eq!(cache.tenants.len(), 4);
        cache.expire(at + Duration::from_secs(60));
        assert!(cache.map.is_empty());
        assert!(cache.tenants.is_empty());
    }
    #[test]
    fn reinsertion_and_clock_reversal_leave_no_stale_expiry_generation() {
        let at = Instant::now();

        let mut c = DecisionCache::new(1, Duration::from_secs(5));
        c.insert(key("a", 1), Decision::Drop, at);
        c.insert(key("b", 1), Decision::Drop, at + Duration::from_secs(1));
        c.insert(
            key("a", 1),
            Decision::Keep(Plan::empty()),
            at + Duration::from_secs(2),
        );
        c.expire(at + Duration::from_secs(5));
        assert!(matches!(c.get(&key("a", 1), at), Some(Decision::Keep(_))));
        c.insert(key("a", 1), Decision::Drop, at);
        assert_eq!(c.expiry.len(), 1);
        c.expire(at + Duration::from_secs(7));
        assert!(c.is_empty());
    }
}
