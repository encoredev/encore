//! Test support: OTLP span and metric inspectors and packed buffer encoders.

use std::collections::BTreeMap;

use crate::otlp::common::v1::any_value::Value;
use crate::otlp::trace::v1::Span;
use opentelemetry::trace::{Link, SpanId, TraceId};
use opentelemetry::{Array, KeyValue};

use super::context::SpanContextExt;
use super::encode::status_code;
use super::ids::unix_nanos;
use super::metrics::{
    Converter, Data, HistogramValue, MeterProvider, Metric, NumberValue, Point, ScopeMetrics,
    TemporalityPreference,
};
use super::packed::*;

/// What `provider` measured since the previous call, by meter: every
/// observable instrument's callbacks run, the host's collector's too.
pub fn collect(provider: &MeterProvider) -> Vec<ScopeMetrics> {
    provider.collect()
}

/// Collections as a cumulative destination is sent them: each series' total
/// since it was first measured.
#[derive(Debug)]
pub struct CumulativeCollector(Converter);

impl CumulativeCollector {
    pub fn new() -> Self {
        CumulativeCollector(Converter::new(TemporalityPreference::Cumulative))
    }

    /// What `provider` measured, as totals, by meter.
    pub fn collect(&mut self, provider: &MeterProvider) -> Vec<ScopeMetrics> {
        self.0.convert(provider.collect())
    }
}

impl Default for CumulativeCollector {
    fn default() -> Self {
        Self::new()
    }
}

/// The instrument named `name` in `scopes`, with its scope's name. Panics
/// unless exactly one matches.
pub fn find_metric<'a>(scopes: &'a [ScopeMetrics], name: &str) -> (&'a str, &'a Metric) {
    let found: Vec<_> = scopes
        .iter()
        .flat_map(|s| s.metrics.iter().map(move |m| (s.scope.name(), m)))
        .filter(|(_, m)| m.name == name)
        .collect();
    match found.as_slice() {
        [one] => (one.0, one.1),
        _ => panic!("expected one metric {name:?}, found {}", found.len()),
    }
}

/// The points of the histogram `metric`. Panics if it is another kind.
pub fn histogram_points(metric: &Metric) -> &[Point<HistogramValue>] {
    match &metric.data {
        Data::Histogram { points, .. } => points,
        data => panic!(
            "{} is not an explicit-bucket histogram: {data:?}",
            metric.name
        ),
    }
}

/// The points of the sum `metric`. Panics if it is another kind.
pub fn sum_points(metric: &Metric) -> &[Point<NumberValue>] {
    match &metric.data {
        Data::Sum { points, .. } => points,
        data => panic!("{} is not a sum: {data:?}", metric.name),
    }
}

/// A point's attributes, as strings.
pub fn point_attrs<T>(point: &Point<T>) -> BTreeMap<String, String> {
    point
        .attributes
        .iter()
        .map(|kv| (kv.key.to_string(), kv.value.to_string()))
        .collect()
}

/// The span named `name`. Panics unless exactly one matches.
pub fn find_span<'a>(spans: &'a [Span], name: &str) -> &'a Span {
    let mut found = spans.iter().filter(|s| s.name == name);
    let span = found
        .next()
        .unwrap_or_else(|| panic!("no span named {name:?}"));
    assert!(found.next().is_none(), "more than one span named {name:?}");
    span
}

/// The spans whose parent is `parent`.
pub fn children<'a>(spans: &'a [Span], parent: &Span) -> Vec<&'a Span> {
    spans
        .iter()
        .filter(|s| s.parent_span_id == parent.span_id)
        .collect()
}

pub fn trace_id(span: &Span) -> TraceId {
    TraceId::from_bytes(span.trace_id.as_slice().try_into().expect("trace id"))
}

pub fn span_id(span: &Span) -> SpanId {
    SpanId::from_bytes(span.span_id.as_slice().try_into().expect("span id"))
}

/// The parent span ID, `None` for a root.
pub fn parent_id(span: &Span) -> Option<SpanId> {
    (!span.parent_span_id.is_empty()).then(|| {
        SpanId::from_bytes(
            span.parent_span_id
                .as_slice()
                .try_into()
                .expect("parent id"),
        )
    })
}

/// The span's attributes by key.
pub fn attrs(span: &Span) -> BTreeMap<String, Value> {
    span.attributes
        .iter()
        .filter_map(|kv| Some((kv.key.clone(), kv.value.clone()?.value?)))
        .collect()
}

pub fn str_attr<'a>(span: &'a Span, key: &str) -> Option<&'a str> {
    match value(span, key)? {
        Value::StringValue(s) => Some(s),
        _ => None,
    }
}

pub fn i64_attr(span: &Span, key: &str) -> Option<i64> {
    match value(span, key)? {
        Value::IntValue(n) => Some(*n),
        _ => None,
    }
}

pub fn bool_attr(span: &Span, key: &str) -> Option<bool> {
    match value(span, key)? {
        Value::BoolValue(b) => Some(*b),
        _ => None,
    }
}

fn value<'a>(span: &'a Span, key: &str) -> Option<&'a Value> {
    span.attributes
        .iter()
        .find(|kv| kv.key == key)?
        .value
        .as_ref()?
        .value
        .as_ref()
}

/// Encodes a span end in the packed layout (see [`super::packed`]).
pub fn encode_packed(span: &PackedSpan) -> Vec<u8> {
    let mut e = Encoder::default();
    let name = e.data(span.name.as_bytes());
    let msg = match &span.status {
        opentelemetry::trace::Status::Error { description } => e.data(description.as_bytes()),
        _ => (0, 0),
    };
    let ctx = &span.start.ctx;
    let tracestate = e.data(ctx.trace_state().header().as_bytes());
    let scope = e.scope(&span.scope_name, &span.scope_version);
    for a in &span.attrs {
        e.attr(a);
    }
    let span_attrs = e.attrs.len() / ATTR_LEN;
    for ev in &span.events {
        let first = e.attrs.len() / ATTR_LEN;
        ev.attributes.iter().for_each(|a| e.attr(a));
        let name = e.data(ev.name.as_bytes());
        put_ref(&mut e.events, name);
        e.events.extend(unix_nanos(ev.timestamp).to_le_bytes());
        put_u32(&mut e.events, first);
        put_u32(&mut e.events, ev.attributes.len());
    }
    e.links(&span.links);

    let mut h = vec![
        VERSION,
        kind_to_u8(&span.kind),
        status_code(&span.status),
        ctx.trace_flags().to_u8(),
    ];
    put_u32(&mut h, span_attrs);
    e.counts(&mut h);
    put_ref(&mut h, name);
    put_ref(&mut h, msg);
    put_ref(&mut h, tracestate);
    h.extend(ctx.trace_id().to_bytes());
    h.extend(ctx.span_id().to_bytes());
    h.extend(span.parent_span_id.unwrap_or(SpanId::INVALID).to_bytes());
    h.extend(span.start.start_unix_nanos.to_le_bytes());
    h.extend(span.start.start_mono_nanos.to_le_bytes());
    h.extend(span.end_unix_nanos.unwrap_or(0).to_le_bytes());
    put_ref(&mut h, scope.0);
    put_ref(&mut h, scope.1);
    e.finish(h)
}

/// Encodes a span start in the packed layout.
pub fn encode_packed_start(start: &PackedStart) -> Vec<u8> {
    let mut e = Encoder::default();
    let scope = e.scope(&start.scope_name, &start.scope_version);
    for a in &start.attrs {
        e.attr(a);
    }
    e.links(&start.links);
    let mut h = vec![VERSION, 0, 0, 0];
    put_u32(&mut h, start.attrs.len());
    e.counts(&mut h);
    h.resize(104, 0);
    put_ref(&mut h, scope.0);
    put_ref(&mut h, scope.1);
    e.finish(h)
}

#[derive(Default)]
struct Encoder {
    attrs: Vec<u8>,
    items: Vec<u8>,
    events: Vec<u8>,
    links: Vec<u8>,
    table: Vec<u8>,
}

fn put_u32(out: &mut Vec<u8>, v: usize) {
    out.extend((v as u32).to_le_bytes());
}

fn put_ref(out: &mut Vec<u8>, (off, len): (usize, usize)) {
    put_u32(out, off);
    put_u32(out, len);
}

impl Encoder {
    fn data(&mut self, b: &[u8]) -> (usize, usize) {
        let off = self.table.len();
        self.table.extend_from_slice(b);
        (off, b.len())
    }

    fn scope(&mut self, name: &str, version: &str) -> ((usize, usize), (usize, usize)) {
        (self.data(name.as_bytes()), self.data(version.as_bytes()))
    }

    fn items(&mut self, n: usize) -> [u8; 8] {
        let mut v = [0u8; 8];
        v[..4].copy_from_slice(&((self.items.len() / ITEM_LEN) as u32).to_le_bytes());
        v[4..].copy_from_slice(&(n as u32).to_le_bytes());
        v
    }

    fn attr(&mut self, a: &KeyValue) {
        use opentelemetry::Value as V;
        let key = self.data(a.key.as_str().as_bytes());
        let (ty, value): (u8, [u8; 8]) = match &a.value {
            V::String(s) => (TYPE_STR, ref_bytes(self.data(s.as_str().as_bytes()))),
            V::Bool(b) => (TYPE_BOOL, [*b as u8, 0, 0, 0, 0, 0, 0, 0]),
            V::I64(n) => (TYPE_I64, n.to_le_bytes()),
            V::F64(n) => (TYPE_F64, n.to_le_bytes()),
            V::Array(Array::String(a)) => {
                let v = self.items(a.len());
                for s in a {
                    let r = self.data(s.as_str().as_bytes());
                    self.items.extend(ref_bytes(r));
                }
                (TYPE_STR_ARRAY, v)
            }
            V::Array(Array::Bool(a)) => {
                let v = self.items(a.len());
                a.iter()
                    .for_each(|b| self.items.extend([*b as u8, 0, 0, 0, 0, 0, 0, 0]));
                (TYPE_BOOL_ARRAY, v)
            }
            V::Array(Array::I64(a)) => {
                let v = self.items(a.len());
                a.iter().for_each(|n| self.items.extend(n.to_le_bytes()));
                (TYPE_I64_ARRAY, v)
            }
            V::Array(Array::F64(a)) => {
                let v = self.items(a.len());
                a.iter().for_each(|n| self.items.extend(n.to_le_bytes()));
                (TYPE_F64_ARRAY, v)
            }
            other => panic!("unsupported attribute value {other:?}"),
        };
        put_ref(&mut self.attrs, key);
        self.attrs.push(ty);
        self.attrs.extend([0u8; 7]);
        self.attrs.extend(value);
    }

    fn links(&mut self, links: &[Link]) {
        for l in links {
            let first = self.attrs.len() / ATTR_LEN;
            l.attributes.iter().for_each(|a| self.attr(a));
            let ts = self.data(l.span_context.trace_state().header().as_bytes());
            self.links.extend(l.span_context.to_bytes());
            self.links.extend([0u8; 3]);
            put_ref(&mut self.links, ts);
            put_u32(&mut self.links, first);
            put_u32(&mut self.links, l.attributes.len());
            self.links.extend([0u8; 4]);
        }
    }

    /// Writes the attribute, item, event, and link counts.
    fn counts(&self, h: &mut Vec<u8>) {
        put_u32(h, self.attrs.len() / ATTR_LEN);
        put_u32(h, self.items.len() / ITEM_LEN);
        put_u32(h, self.events.len() / EVENT_LEN);
        put_u32(h, self.links.len() / LINK_LEN);
    }

    fn finish(self, mut h: Vec<u8>) -> Vec<u8> {
        assert_eq!(h.len(), HEADER_LEN);
        h.extend(self.attrs);
        h.extend(self.items);
        h.extend(self.events);
        h.extend(self.links);
        h.extend(self.table);
        h
    }
}

fn ref_bytes((off, len): (usize, usize)) -> [u8; 8] {
    let mut v = [0u8; 8];
    v[..4].copy_from_slice(&(off as u32).to_le_bytes());
    v[4..].copy_from_slice(&(len as u32).to_le_bytes());
    v
}
