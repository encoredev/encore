//! OTLP encoding: spans from OTel API values, payload events from log
//! records, export requests from items and collected metrics.

use std::borrow::Cow;
use std::sync::Arc;

use crate::otlp::collector::logs::v1::ExportLogsServiceRequest;
use crate::otlp::collector::metrics::v1::ExportMetricsServiceRequest;
use crate::otlp::collector::trace::v1::ExportTraceServiceRequest;
use crate::otlp::common::v1 as otlp_common;
use crate::otlp::logs::v1::{self as otlp_logs, ResourceLogs, ScopeLogs};
use crate::otlp::metrics::v1 as otlp_metrics;
use crate::otlp::trace::v1::{self as otlp_trace, span as otlp_span};
use crate::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span};
use opentelemetry::logs::AnyValue;
use opentelemetry::trace::{Event, Link, SpanContext, SpanId, SpanKind, Status};
use opentelemetry::{Array, InstrumentationScope, KeyValue, Value};

use super::ids::unix_nanos;
use super::limits::{truncate_str, Limits};
use super::logs::{Body, LogRecord};
use super::metrics::{
    Data, Exemplar, HistogramValue, Metric, NumberValue, Point, ScopeMetrics, Temporality,
};
use super::resource::Resource;

/// A queued telemetry record.
#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    Span(SpanItem),
    Log(LogItem),
}

/// A span and the instrumentation scope of the tracer that created it.
#[derive(Debug, Clone, PartialEq)]
pub struct SpanItem {
    pub scope: Arc<InstrumentationScope>,
    pub span: Span,
}

/// A payload event, an OTLP log record, and its instrumentation scope.
#[derive(Debug, Clone, PartialEq)]
pub struct LogItem {
    pub scope: Arc<InstrumentationScope>,
    pub record: otlp_logs::LogRecord,
}

impl Item {
    pub fn span(&self) -> Option<&SpanItem> {
        match self {
            Item::Span(s) => Some(s),
            Item::Log(_) => None,
        }
    }

    pub fn log(&self) -> Option<&LogItem> {
        match self {
            Item::Log(l) => Some(l),
            Item::Span(_) => None,
        }
    }
}

/// What a span records between start and end.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SpanData {
    pub name: Cow<'static, str>,
    pub kind: Option<SpanKind>,
    pub attrs: Vec<KeyValue>,
    pub events: Vec<Event>,
    pub links: Vec<Link>,
    pub status: Status,
}

/// The finished span. The end time is never before the start.
pub fn finished_span(
    ctx: &SpanContext,
    parent_span_id: Option<SpanId>,
    start_unix_nanos: u64,
    end_unix_nanos: u64,
    data: SpanData,
    limits: &Limits,
) -> Span {
    let (attributes, dropped_attributes_count) = attrs(data.attrs, limits);
    let (links, dropped_links_count) = links_to_otlp(data.links, limits);
    let dropped_events_count = data.events.len().saturating_sub(limits.max_events) as u32;
    let events = data
        .events
        .into_iter()
        .take(limits.max_events)
        .map(|e| event_to_otlp(e, limits))
        .collect();
    Span {
        name: data.name.into_owned(),
        kind: kind_to_otlp(data.kind.as_ref()),
        start_time_unix_nano: start_unix_nanos,
        end_time_unix_nano: end_unix_nanos.max(start_unix_nanos),
        attributes,
        dropped_attributes_count,
        events,
        dropped_events_count,
        links,
        dropped_links_count,
        status: Some(status_to_otlp(data.status, limits.max_attr_value_len)),
        ..identity(ctx, parent_span_id)
    }
}

fn identity(ctx: &SpanContext, parent_span_id: Option<SpanId>) -> Span {
    Span {
        trace_id: ctx.trace_id().to_bytes().to_vec(),
        span_id: ctx.span_id().to_bytes().to_vec(),
        trace_state: ctx.trace_state().header(),
        parent_span_id: parent_span_id
            .filter(|id| *id != SpanId::INVALID)
            .map(|id| id.to_bytes().to_vec())
            .unwrap_or_default(),
        flags: ctx.trace_flags().to_u8() as u32,
        ..Default::default()
    }
}

/// The OTLP span kind; `None` is internal.
pub fn kind_to_otlp(kind: Option<&SpanKind>) -> i32 {
    let kind = match kind {
        None | Some(SpanKind::Internal) => otlp_span::SpanKind::Internal,
        Some(SpanKind::Server) => otlp_span::SpanKind::Server,
        Some(SpanKind::Client) => otlp_span::SpanKind::Client,
        Some(SpanKind::Producer) => otlp_span::SpanKind::Producer,
        Some(SpanKind::Consumer) => otlp_span::SpanKind::Consumer,
    };
    kind as i32
}

/// The OTLP status code: UNSET=0 OK=1 ERROR=2.
pub fn status_code(status: &Status) -> u8 {
    match status {
        Status::Unset => 0,
        Status::Ok => 1,
        Status::Error { .. } => 2,
    }
}

fn status_to_otlp(status: Status, max_msg_len: usize) -> otlp_trace::Status {
    let message = match &status {
        Status::Error { description } => truncate_str(description, max_msg_len).to_owned(),
        Status::Unset | Status::Ok => String::new(),
    };
    otlp_trace::Status {
        message,
        code: status_code(&status) as i32,
    }
}

/// The OTLP form of `kv`, with string values and array items truncated to
/// `max_len`.
pub fn kv_to_otlp(kv: &KeyValue, max_len: usize) -> otlp_common::KeyValue {
    use otlp_common::any_value::Value as V;
    let s = |s: &str| V::StringValue(truncate_str(s, max_len).to_owned());
    let array = |values: Vec<V>| {
        V::ArrayValue(otlp_common::ArrayValue {
            values: values
                .into_iter()
                .map(|v| otlp_common::AnyValue { value: Some(v) })
                .collect(),
        })
    };
    let v = match &kv.value {
        Value::Bool(b) => V::BoolValue(*b),
        Value::I64(n) => V::IntValue(*n),
        Value::F64(n) => V::DoubleValue(*n),
        Value::String(v) => s(v.as_str()),
        Value::Array(Array::Bool(a)) => array(a.iter().copied().map(V::BoolValue).collect()),
        Value::Array(Array::I64(a)) => array(a.iter().copied().map(V::IntValue).collect()),
        Value::Array(Array::F64(a)) => array(a.iter().copied().map(V::DoubleValue).collect()),
        Value::Array(Array::String(a)) => array(a.iter().map(|v| s(v.as_str())).collect()),
        // `Value` and `Array` are non-exhaustive.
        other => s(&other.as_str()),
    };
    otlp_common::KeyValue {
        key: kv.key.to_string(),
        value: Some(otlp_common::AnyValue { value: Some(v) }),
    }
}

/// Converts `attrs` to OTLP, keeping the first `max_attrs`. Returns the
/// attributes and the number dropped.
fn attrs(
    attrs: impl IntoIterator<Item = KeyValue>,
    limits: &Limits,
) -> (Vec<otlp_common::KeyValue>, u32) {
    let mut out = Vec::new();
    let mut dropped = 0u32;
    for kv in attrs {
        if out.len() < limits.max_attrs {
            out.push(kv_to_otlp(&kv, limits.max_attr_value_len));
        } else {
            dropped += 1;
        }
    }
    (out, dropped)
}

fn event_to_otlp(e: Event, limits: &Limits) -> otlp_span::Event {
    let (attributes, dropped) = attrs(e.attributes, limits);
    otlp_span::Event {
        time_unix_nano: unix_nanos(e.timestamp),
        name: e.name.into_owned(),
        attributes,
        dropped_attributes_count: dropped + e.dropped_attributes_count,
    }
}

fn links_to_otlp(
    links: impl IntoIterator<Item = Link>,
    limits: &Limits,
) -> (Vec<otlp_span::Link>, u32) {
    let mut out = Vec::new();
    let mut dropped = 0u32;
    for l in links {
        if out.len() >= limits.max_links {
            dropped += 1;
            continue;
        }
        let (attributes, dropped_attrs) = attrs(l.attributes, limits);
        let ctx = &l.span_context;
        out.push(otlp_span::Link {
            trace_id: ctx.trace_id().to_bytes().to_vec(),
            span_id: ctx.span_id().to_bytes().to_vec(),
            trace_state: ctx.trace_state().header(),
            attributes,
            dropped_attributes_count: dropped_attrs + l.dropped_attributes_count,
            flags: ctx.trace_flags().to_u8() as u32,
        });
    }
    (out, dropped)
}

/// The OTLP form of `record`, timestamped `observed_unix_nanos` when it has
/// no observed time. Attributes follow the span attribute limits; the body is
/// kept whole.
pub fn log_record(
    record: LogRecord,
    observed_unix_nanos: u64,
    limits: &Limits,
) -> otlp_logs::LogRecord {
    let max_len = limits.max_attr_value_len;
    let mut attributes = Vec::new();
    let mut dropped_attributes_count = 0u32;
    for (key, value) in record.attrs {
        if attributes.len() < limits.max_attrs {
            attributes.push(otlp_common::KeyValue {
                key: key.to_string(),
                value: Some(any_value_to_otlp(&value, max_len)),
            });
        } else {
            dropped_attributes_count += 1;
        }
    }
    let (trace_id, span_id, flags) = match &record.trace_context {
        Some(t) => (
            t.trace_id.to_bytes().to_vec(),
            t.span_id.to_bytes().to_vec(),
            t.trace_flags.map_or(0, |f| f.to_u8() as u32),
        ),
        None => (Vec::new(), Vec::new(), 0),
    };
    otlp_logs::LogRecord {
        time_unix_nano: record.timestamp.map_or(0, unix_nanos),
        observed_time_unix_nano: record
            .observed_timestamp
            .map_or(observed_unix_nanos, unix_nanos),
        severity_number: record.severity_number.map_or(0, |s| s as i32),
        severity_text: record
            .severity_text
            .map(Cow::into_owned)
            .unwrap_or_default(),
        body: record.body.map(body_to_otlp),
        attributes,
        dropped_attributes_count,
        flags,
        trace_id,
        span_id,
        event_name: record.event_name.map(Cow::into_owned).unwrap_or_default(),
    }
}

/// The OTLP form of `body`, its buffer moved in.
pub fn body_to_otlp(body: Body) -> otlp_common::AnyValue {
    use otlp_common::any_value::Value as V;
    otlp_common::AnyValue {
        value: Some(match body {
            Body::Text(text) => V::StringValue(text),
            Body::Bytes(bytes) => V::BytesValue(bytes),
        }),
    }
}

/// The OTLP form of `v`, with strings truncated to `max_len`.
pub fn any_value_to_otlp(v: &AnyValue, max_len: usize) -> otlp_common::AnyValue {
    use otlp_common::any_value::Value as V;
    let v = match v {
        AnyValue::Int(n) => V::IntValue(*n),
        AnyValue::Double(n) => V::DoubleValue(*n),
        AnyValue::String(s) => V::StringValue(truncate_str(s.as_str(), max_len).to_owned()),
        AnyValue::Boolean(b) => V::BoolValue(*b),
        AnyValue::Bytes(b) => V::BytesValue(b.to_vec()),
        AnyValue::ListAny(items) => V::ArrayValue(otlp_common::ArrayValue {
            values: items
                .iter()
                .map(|v| any_value_to_otlp(v, max_len))
                .collect(),
        }),
        AnyValue::Map(map) => {
            // Sorted by key: `HashMap` order is not stable.
            let mut values: Vec<otlp_common::KeyValue> = map
                .iter()
                .map(|(k, v)| otlp_common::KeyValue {
                    key: k.to_string(),
                    value: Some(any_value_to_otlp(v, max_len)),
                })
                .collect();
            values.sort_by(|a, b| a.key.cmp(&b.key));
            V::KvlistValue(otlp_common::KeyValueList { values })
        }
        // `AnyValue` is non-exhaustive.
        other => V::StringValue(format!("{other:?}")),
    };
    otlp_common::AnyValue { value: Some(v) }
}

/// The log [`AnyValue`] of an attribute value.
pub fn value_to_any(v: Value) -> AnyValue {
    match v {
        Value::Bool(b) => AnyValue::Boolean(b),
        Value::I64(n) => AnyValue::Int(n),
        Value::F64(n) => AnyValue::Double(n),
        Value::String(s) => AnyValue::String(s),
        Value::Array(Array::Bool(a)) => a.into_iter().collect(),
        Value::Array(Array::I64(a)) => a.into_iter().collect(),
        Value::Array(Array::F64(a)) => a.into_iter().collect(),
        Value::Array(Array::String(a)) => a.into_iter().collect(),
        // `Value` and `Array` are non-exhaustive.
        other => AnyValue::String(other.as_str().into_owned().into()),
    }
}

fn scope_to_otlp(scope: &InstrumentationScope) -> otlp_common::InstrumentationScope {
    otlp_common::InstrumentationScope {
        name: scope.name().to_owned(),
        version: scope.version().unwrap_or_default().to_owned(),
        attributes: scope
            .attributes()
            .map(|kv| kv_to_otlp(kv, usize::MAX))
            .collect(),
        dropped_attributes_count: 0,
    }
}

/// `items` grouped by instrumentation scope, in order of first appearance.
fn by_scope<T>(
    items: impl IntoIterator<Item = (Arc<InstrumentationScope>, T)>,
) -> Vec<(Arc<InstrumentationScope>, Vec<T>)> {
    let mut groups: Vec<(Arc<InstrumentationScope>, Vec<T>)> = Vec::new();
    for (scope, item) in items {
        match groups
            .iter_mut()
            .find(|(s, _)| Arc::ptr_eq(s, &scope) || **s == *scope)
        {
            Some((_, group)) => group.push(item),
            None => groups.push((scope, vec![item])),
        }
    }
    groups
}

/// One trace export request for the spans among `items`: one
/// `ResourceSpans` for `resource`, with one `ScopeSpans` per instrumentation
/// scope in order of first appearance.
pub fn export_request(resource: &Resource, items: Vec<Item>) -> ExportTraceServiceRequest {
    let groups = by_scope(items.into_iter().filter_map(|i| match i {
        Item::Span(s) => Some((s.scope, s.span)),
        Item::Log(_) => None,
    }));
    ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            resource: Some(resource.to_otlp()),
            scope_spans: groups
                .into_iter()
                .map(|(scope, spans)| ScopeSpans {
                    scope: Some(scope_to_otlp(&scope)),
                    schema_url: scope.schema_url().unwrap_or_default().to_owned(),
                    spans,
                })
                .collect(),
            ..Default::default()
        }],
    }
}

/// One logs export request for the payload events among `items`: one
/// `ResourceLogs` for `resource`, with one `ScopeLogs` per instrumentation
/// scope in order of first appearance.
pub fn logs_export_request(resource: &Resource, items: Vec<Item>) -> ExportLogsServiceRequest {
    let groups = by_scope(items.into_iter().filter_map(|i| match i {
        Item::Log(l) => Some((l.scope, l.record)),
        Item::Span(_) => None,
    }));
    ExportLogsServiceRequest {
        resource_logs: vec![ResourceLogs {
            resource: Some(resource.to_otlp()),
            scope_logs: groups
                .into_iter()
                .map(|(scope, log_records)| ScopeLogs {
                    scope: Some(scope_to_otlp(&scope)),
                    schema_url: scope.schema_url().unwrap_or_default().to_owned(),
                    log_records,
                })
                .collect(),
            ..Default::default()
        }],
    }
}

/// One metrics export request for `scopes`: one `ResourceMetrics` for
/// `resource`, with one `ScopeMetrics` per meter. Attribute values are not
/// truncated.
pub fn metrics_export_request(
    resource: &Resource,
    scopes: Vec<ScopeMetrics>,
) -> ExportMetricsServiceRequest {
    ExportMetricsServiceRequest {
        resource_metrics: vec![otlp_metrics::ResourceMetrics {
            resource: Some(resource.to_otlp()),
            scope_metrics: scopes
                .into_iter()
                .map(|s| otlp_metrics::ScopeMetrics {
                    scope: Some(scope_to_otlp(&s.scope)),
                    schema_url: s.scope.schema_url().unwrap_or_default().to_owned(),
                    metrics: s.metrics.into_iter().map(metric_to_otlp).collect(),
                })
                .collect(),
            ..Default::default()
        }],
    }
}

fn metric_to_otlp(metric: Metric) -> otlp_metrics::Metric {
    use otlp_metrics::metric::Data as D;
    let data = match metric.data {
        Data::Sum {
            monotonic,
            temporality,
            points,
        } => D::Sum(otlp_metrics::Sum {
            data_points: points.into_iter().map(number_point).collect(),
            aggregation_temporality: temporality_to_otlp(temporality),
            is_monotonic: monotonic,
        }),
        Data::Gauge { points } => D::Gauge(otlp_metrics::Gauge {
            data_points: points.into_iter().map(number_point).collect(),
        }),
        Data::Histogram {
            temporality,
            points,
        } => D::Histogram(otlp_metrics::Histogram {
            data_points: points.into_iter().map(histogram_point).collect(),
            aggregation_temporality: temporality_to_otlp(temporality),
        }),
    };
    otlp_metrics::Metric {
        name: metric.name.into_owned(),
        description: metric.description.into_owned(),
        unit: metric.unit.into_owned(),
        metadata: Vec::new(),
        data: Some(data),
    }
}

fn temporality_to_otlp(t: Temporality) -> i32 {
    use otlp_metrics::AggregationTemporality as T;
    match t {
        Temporality::Cumulative => T::Cumulative as i32,
        Temporality::Delta => T::Delta as i32,
    }
}

fn attrs_to_otlp(attrs: &[KeyValue]) -> Vec<otlp_common::KeyValue> {
    attrs.iter().map(|kv| kv_to_otlp(kv, usize::MAX)).collect()
}

/// A `u64` beyond `i64` saturates.
fn as_int(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

fn number_point(p: Point<NumberValue>) -> otlp_metrics::NumberDataPoint {
    use otlp_metrics::number_data_point::Value as V;
    otlp_metrics::NumberDataPoint {
        attributes: attrs_to_otlp(&p.attributes),
        start_time_unix_nano: unix_nanos(p.start),
        time_unix_nano: unix_nanos(p.time),
        exemplars: p.exemplars.into_iter().map(exemplar_to_otlp).collect(),
        flags: 0,
        value: Some(match p.value {
            NumberValue::I64(v) => V::AsInt(v),
            NumberValue::U64(v) => V::AsInt(as_int(v)),
            NumberValue::F64(v) => V::AsDouble(v),
        }),
    }
}

fn histogram_point(p: Point<HistogramValue>) -> otlp_metrics::HistogramDataPoint {
    let h = p.value;
    otlp_metrics::HistogramDataPoint {
        attributes: attrs_to_otlp(&p.attributes),
        start_time_unix_nano: unix_nanos(p.start),
        time_unix_nano: unix_nanos(p.time),
        count: h.count,
        sum: Some(h.sum),
        bucket_counts: h.counts,
        explicit_bounds: h.boundaries.to_vec(),
        exemplars: p.exemplars.into_iter().map(exemplar_to_otlp).collect(),
        flags: 0,
        min: (h.count > 0).then_some(h.min),
        max: (h.count > 0).then_some(h.max),
    }
}

fn exemplar_to_otlp(e: Exemplar) -> otlp_metrics::Exemplar {
    use otlp_metrics::exemplar::Value as V;
    otlp_metrics::Exemplar {
        filtered_attributes: attrs_to_otlp(&e.filtered_attributes),
        time_unix_nano: unix_nanos(e.time),
        span_id: e.span_id.to_bytes().to_vec(),
        trace_id: e.trace_id.to_bytes().to_vec(),
        value: Some(match e.value {
            NumberValue::I64(v) => V::AsInt(v),
            NumberValue::U64(v) => V::AsInt(as_int(v)),
            NumberValue::F64(v) => V::AsDouble(v),
        }),
    }
}
