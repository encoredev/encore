//! Validated OTLP items, origin metadata, and request conversion.

use std::fmt;
use std::sync::Arc;

use crate::otlp::collector::logs::v1::ExportLogsServiceRequest;
use crate::otlp::collector::trace::v1::ExportTraceServiceRequest;
use crate::otlp::common::v1::{InstrumentationScope, any_value};
use crate::otlp::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
use crate::otlp::resource::v1::Resource;
use crate::otlp::trace::v1::{ResourceSpans, ScopeSpans, Span};
use crate::semconv::attr::SERVICE_NAME;
use crate::semconv::event;
use prost::Message;

/// A 16-byte, non-zero trace id.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TraceId(pub [u8; 16]);

/// An 8-byte, non-zero span id.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SpanId(pub [u8; 8]);

impl TraceId {
    /// Parses OTLP bytes; `None` unless 16 bytes and non-zero.
    pub fn from_slice(b: &[u8]) -> Option<Self> {
        let id: [u8; 16] = b.try_into().ok()?;
        (id != [0; 16]).then_some(TraceId(id))
    }
}

impl SpanId {
    /// Parses OTLP bytes; `None` unless 8 bytes and non-zero.
    pub fn from_slice(b: &[u8]) -> Option<Self> {
        let id: [u8; 8] = b.try_into().ok()?;
        (id != [0; 8]).then_some(SpanId(id))
    }
}

fn write_hex(f: &mut fmt::Formatter<'_>, b: &[u8]) -> fmt::Result {
    b.iter().try_for_each(|b| write!(f, "{b:02x}"))
}

impl fmt::Display for TraceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_hex(f, &self.0)
    }
}

impl fmt::Debug for TraceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TraceId({self})")
    }
}

impl fmt::Display for SpanId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_hex(f, &self.0)
    }
}

impl fmt::Debug for SpanId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SpanId({self})")
    }
}

/// The resource and scope shared by one `ScopeSpans` or `ScopeLogs`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Origin {
    resource_origin: Arc<ResourceOrigin>,
    pub scope: Option<InstrumentationScope>,
    pub scope_schema_url: String,
}

/// Metadata shared by all scopes of an OTLP resource.
#[derive(Debug, Default, PartialEq)]
pub struct ResourceOrigin {
    pub resource: Option<Resource>,
    pub resource_schema_url: String,
    /// The resource's `service.name`, empty when absent.
    pub service_name: String,
}

impl std::ops::Deref for Origin {
    type Target = ResourceOrigin;

    fn deref(&self) -> &Self::Target {
        &self.resource_origin
    }
}

impl ResourceOrigin {
    fn new(resource: Option<Resource>, resource_schema_url: String) -> Arc<Self> {
        let service_name = resource
            .as_ref()
            .and_then(|r| r.attributes.iter().find(|kv| kv.key == SERVICE_NAME))
            .and_then(|kv| kv.value.as_ref()?.value.as_ref())
            .and_then(|v| match v {
                any_value::Value::StringValue(s) => Some(s.clone()),
                _ => None,
            })
            .unwrap_or_default();
        Arc::new(Self {
            resource,
            resource_schema_url,
            service_name,
        })
    }
}

impl Origin {
    /// Resource and scope metadata, including the resource's service name.
    pub fn new(
        resource: Option<Resource>,
        resource_schema_url: String,
        scope: Option<InstrumentationScope>,
        scope_schema_url: String,
    ) -> Self {
        Self {
            resource_origin: ResourceOrigin::new(resource, resource_schema_url),
            scope,
            scope_schema_url,
        }
    }

    /// Encoded resource, scope and schema URLs; `service_name` is already in the resource.
    pub fn bytes(&self) -> usize {
        self.resource.as_ref().map_or(0, Message::encoded_len)
            + self.scope.as_ref().map_or(0, Message::encoded_len)
            + self.resource_schema_url.len()
            + self.scope_schema_url.len()
    }
}

/// One OTLP span with validated ids.
#[derive(Debug, Clone, PartialEq)]
pub struct SpanItem {
    pub origin: Arc<Origin>,
    pub trace_id: TraceId,
    pub span_id: SpanId,
    pub span: Span,
    /// Encoded span size plus a share of the origin's, for buffer
    /// accounting.
    pub(crate) bytes: usize,
}

impl SpanItem {
    /// `None` when the span's ids are malformed.
    pub fn new(origin: Arc<Origin>, span: Span) -> Option<Self> {
        Some(SpanItem {
            trace_id: TraceId::from_slice(&span.trace_id)?,
            span_id: SpanId::from_slice(&span.span_id)?,
            bytes: span.encoded_len(),
            origin,
            span,
        })
    }
}

/// One OTLP log record. Malformed trace or span ids read as none, as OTLP
/// asks of receivers.
#[derive(Debug, Clone, PartialEq)]
pub struct LogItem {
    pub origin: Arc<Origin>,
    pub trace_id: Option<TraceId>,
    pub span_id: Option<SpanId>,
    pub record: LogRecord,
    /// Encoded record size plus a share of the origin's, for buffer
    /// accounting.
    pub(crate) bytes: usize,
}

impl LogItem {
    pub fn new(origin: Arc<Origin>, record: LogRecord) -> Self {
        let trace_id = TraceId::from_slice(&record.trace_id);
        LogItem {
            span_id: trace_id.and(SpanId::from_slice(&record.span_id)),
            trace_id,
            bytes: record.encoded_len(),
            origin,
            record,
        }
    }

    /// A payload event with a valid trace id.
    pub fn is_payload(&self) -> bool {
        self.trace_id.is_some() && self.record.event_name == event::ENCORE_PAYLOAD
    }
}

/// An OTLP span or log record with origin metadata.
#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    Span(SpanItem),
    Log(LogItem),
}

impl Item {
    /// The trace the item belongs to; `None` for a log record without one.
    pub fn trace_id(&self) -> Option<TraceId> {
        match self {
            Item::Span(s) => Some(s.trace_id),
            Item::Log(l) => l.trace_id,
        }
    }

    pub fn is_log(&self) -> bool {
        matches!(self, Item::Log(_))
    }

    /// Where it comes from.
    pub fn origin(&self) -> &Arc<Origin> {
        match self {
            Item::Span(s) => &s.origin,
            Item::Log(l) => &l.origin,
        }
    }

    /// Encoded payload bytes, including metadata shares charged by request splitting.
    pub fn bytes(&self) -> usize {
        match self {
            Item::Span(s) => s.bytes,
            Item::Log(l) => l.bytes,
        }
    }

    /// Encoded size of a one-item export request, including all its metadata.
    /// Summing this over a batch bounds its size before grouping or cloning.
    pub fn standalone_export_bytes(&self) -> usize {
        // The trace and log schemas use the same one-byte length-delimited
        // tags for the resource, scope, record, and schema URL fields.
        let field = |len: usize| 1 + prost::encoding::encoded_len_varint(len as u64) + len;
        let string = |value: &str| {
            if value.is_empty() {
                0
            } else {
                field(value.len())
            }
        };
        let (origin, record) = match self {
            Item::Span(span) => (&span.origin, span.span.encoded_len()),
            Item::Log(log) => (&log.origin, log.record.encoded_len()),
        };
        let scope = origin.scope.as_ref().map_or(0, |s| field(s.encoded_len()))
            + string(&origin.scope_schema_url)
            + field(record);
        let resource = origin
            .resource
            .as_ref()
            .map_or(0, |r| field(r.encoded_len()))
            + string(&origin.resource_schema_url)
            + field(scope);
        field(resource)
    }

    fn bytes_mut(&mut self) -> &mut usize {
        match self {
            Item::Span(s) => &mut s.bytes,
            Item::Log(l) => &mut l.bytes,
        }
    }
}

/// Charges each origin's bytes to the adjacent items sharing it, split
/// evenly and rounded up.
fn charge_origins(items: &mut [Item]) {
    for run in items.chunk_by_mut(|a, b| Arc::ptr_eq(a.origin(), b.origin())) {
        let share = run[0].origin().bytes().div_ceil(run.len());
        for item in run {
            *item.bytes_mut() += share;
        }
    }
}

/// Splits a trace export request into items.
/// Returns the items and the number of spans rejected for malformed ids.
pub fn items_from_request(req: ExportTraceServiceRequest) -> (Vec<Item>, u64) {
    let mut items = Vec::new();
    let mut rejected = 0u64;
    for rs in req.resource_spans {
        let resource_origin = ResourceOrigin::new(rs.resource, rs.schema_url);
        for ss in rs.scope_spans {
            if ss.spans.is_empty() {
                continue;
            }
            let origin = Arc::new(Origin {
                resource_origin: resource_origin.clone(),
                scope: ss.scope,
                scope_schema_url: ss.schema_url,
            });
            for span in ss.spans {
                match SpanItem::new(origin.clone(), span) {
                    Some(item) => items.push(Item::Span(item)),
                    None => rejected += 1,
                }
            }
        }
    }
    charge_origins(&mut items);
    (items, rejected)
}

/// Splits a logs export request into items, keeping every record.
pub fn log_items(req: ExportLogsServiceRequest) -> Vec<Item> {
    let mut items = Vec::new();
    for rl in req.resource_logs {
        let resource_origin = ResourceOrigin::new(rl.resource, rl.schema_url);
        for sl in rl.scope_logs {
            if sl.log_records.is_empty() {
                continue;
            }
            let origin = Arc::new(Origin {
                resource_origin: resource_origin.clone(),
                scope: sl.scope,
                scope_schema_url: sl.schema_url,
            });
            for record in sl.log_records {
                items.push(Item::Log(LogItem::new(origin.clone(), record)));
            }
        }
    }
    items
}

/// Splits a logs export request into payload items.
/// Returns the payload events and the number of other records rejected.
pub fn items_from_logs_request(req: ExportLogsServiceRequest) -> (Vec<Item>, u64) {
    let (mut items, rejected): (Vec<Item>, Vec<Item>) = log_items(req)
        .into_iter()
        .partition(|i| matches!(i, Item::Log(l) if l.is_payload()));
    charge_origins(&mut items);
    (items, rejected.len() as u64)
}

/// `items` grouped by origin, in order of first appearance.
fn by_origin<'a, T: Clone + 'a>(
    items: impl IntoIterator<Item = (&'a Arc<Origin>, &'a T)>,
) -> Vec<(Arc<Origin>, Vec<T>)> {
    let mut groups: Vec<(Arc<Origin>, Vec<T>)> = Vec::new();
    for (origin, item) in items {
        match groups
            .iter_mut()
            .find(|(o, _)| Arc::ptr_eq(o, origin) || **o == **origin)
        {
            Some((_, group)) => group.push(item.clone()),
            None => groups.push((origin.clone(), vec![item.clone()])),
        }
    }
    groups
}

/// One trace export request for the spans among `items`: one
/// `ResourceSpans` per distinct resource and one `ScopeSpans` per distinct
/// origin, in order of first appearance.
pub fn export_request<'a>(items: impl IntoIterator<Item = &'a Item>) -> ExportTraceServiceRequest {
    let groups = by_origin(items.into_iter().filter_map(|i| match i {
        Item::Span(s) => Some((&s.origin, &s.span)),
        Item::Log(_) => None,
    }));

    let mut resource_spans: Vec<ResourceSpans> = Vec::new();
    for (origin, spans) in groups {
        let scope_spans = ScopeSpans {
            scope: origin.scope.clone(),
            schema_url: origin.scope_schema_url.clone(),
            spans,
        };
        match resource_spans.iter_mut().find(|rs| {
            rs.resource == origin.resource && rs.schema_url == origin.resource_schema_url
        }) {
            Some(rs) => rs.scope_spans.push(scope_spans),
            None => resource_spans.push(ResourceSpans {
                resource: origin.resource.clone(),
                scope_spans: vec![scope_spans],
                schema_url: origin.resource_schema_url.clone(),
            }),
        }
    }
    ExportTraceServiceRequest { resource_spans }
}

/// One logs export request for the log records among `items`, grouped as
/// [`export_request`] groups spans.
pub fn logs_export_request<'a>(
    items: impl IntoIterator<Item = &'a Item>,
) -> ExportLogsServiceRequest {
    let groups = by_origin(items.into_iter().filter_map(|i| match i {
        Item::Log(l) => Some((&l.origin, &l.record)),
        Item::Span(_) => None,
    }));

    let mut resource_logs: Vec<ResourceLogs> = Vec::new();
    for (origin, log_records) in groups {
        let scope_logs = ScopeLogs {
            scope: origin.scope.clone(),
            schema_url: origin.scope_schema_url.clone(),
            log_records,
        };
        match resource_logs.iter_mut().find(|rl| {
            rl.resource == origin.resource && rl.schema_url == origin.resource_schema_url
        }) {
            Some(rl) => rl.scope_logs.push(scope_logs),
            None => resource_logs.push(ResourceLogs {
                resource: origin.resource.clone(),
                scope_logs: vec![scope_logs],
                schema_url: origin.resource_schema_url.clone(),
            }),
        }
    }
    ExportLogsServiceRequest { resource_logs }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::otlp::common::v1::{AnyValue, KeyValue};

    fn resource(service: &str) -> Resource {
        Resource {
            attributes: vec![KeyValue {
                key: SERVICE_NAME.into(),
                value: Some(AnyValue {
                    value: Some(any_value::Value::StringValue(service.into())),
                }),
            }],
            ..Default::default()
        }
    }

    fn span(trace: u8, span: u8, end: u64) -> Span {
        Span {
            trace_id: vec![trace; 16],
            span_id: vec![span; 8],
            start_time_unix_nano: 1,
            end_time_unix_nano: end,
            ..Default::default()
        }
    }

    #[test]
    fn conversion_shares_resource_across_scopes_and_preserves_export() {
        let mut input = request(vec![span(1, 1, 2)]);
        input.resource_spans[0].scope_spans.push(ScopeSpans {
            scope: Some(InstrumentationScope {
                name: "other".into(),
                ..Default::default()
            }),
            spans: vec![span(1, 2, 3)],
            ..Default::default()
        });
        let (items, rejected) = items_from_request(input.clone());
        assert_eq!(rejected, 0);
        assert!(std::ptr::eq(
            items[0].origin().resource.as_ref().unwrap(),
            items[1].origin().resource.as_ref().unwrap(),
        ));
        assert_eq!(export_request(&items), input);
        for item in &items {
            assert_eq!(
                item.standalone_export_bytes(),
                export_request(std::iter::once(item)).encoded_len()
            );
        }
        assert!(
            items
                .iter()
                .map(Item::standalone_export_bytes)
                .sum::<usize>()
                > input.encoded_len()
        );
    }

    fn request(spans: Vec<Span>) -> ExportTraceServiceRequest {
        ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                resource: Some(resource("users")),
                scope_spans: vec![ScopeSpans {
                    scope: Some(InstrumentationScope {
                        name: "encore".into(),
                        ..Default::default()
                    }),
                    spans,
                    schema_url: String::new(),
                }],
                schema_url: String::new(),
            }],
        }
    }

    #[test]
    fn rejects_malformed_ids() {
        let mut short = span(1, 1, 2);
        short.trace_id.pop();
        let mut zero_span = span(1, 1, 2);
        zero_span.span_id = vec![0; 8];
        let (items, rejected) = items_from_request(request(vec![
            span(1, 1, 2),
            short,
            zero_span,
            span(0, 1, 2),
        ]));
        assert_eq!(items.len(), 1);
        assert_eq!(rejected, 3);
    }

    #[test]
    fn origin_carries_service_name() {
        let (items, _) = items_from_request(request(vec![span(1, 1, 2)]));
        let Item::Span(s) = &items[0] else {
            panic!("want a span");
        };
        assert_eq!(s.origin.service_name, "users");
        assert_eq!(s.trace_id, TraceId([1; 16]));
        assert_eq!(s.span_id.to_string(), "0101010101010101");
    }

    #[test]
    fn an_origins_bytes_are_its_encoded_parts() {
        let resource = resource("users");
        let scope = InstrumentationScope {
            name: "scope".into(),
            ..Default::default()
        };
        let origin = Origin::new(
            Some(resource.clone()),
            "https://r".into(),
            Some(scope.clone()),
            "https://s".into(),
        );
        assert_eq!(origin.service_name, "users");
        assert_eq!(
            origin.bytes(),
            resource.encoded_len() + scope.encoded_len() + "https://r".len() + "https://s".len()
        );
    }

    #[test]
    fn items_carry_their_origin_bytes() {
        let mut big = resource("users");
        big.attributes.push(KeyValue {
            key: "big".into(),
            value: Some(AnyValue {
                value: Some(any_value::Value::StringValue("x".repeat(4096))),
            }),
        });
        let mut req = request(vec![span(1, 1, 2), span(2, 1, 2), span(3, 1, 2)]);
        req.resource_spans[0].resource = Some(big.clone());
        let (items, _) = items_from_request(req);
        let spans: usize = items
            .iter()
            .map(|i| match i {
                Item::Span(s) => s.span.encoded_len(),
                Item::Log(_) => 0,
            })
            .sum();
        let charged: usize = items.iter().map(Item::bytes).sum();
        assert!(charged - spans >= big.encoded_len());
        assert!(charged - spans < big.encoded_len() + 64);

        let logs = ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                resource: Some(big.clone()),
                scope_logs: vec![ScopeLogs {
                    scope: None,
                    log_records: vec![
                        LogRecord {
                            trace_id: vec![1; 16],
                            event_name: event::ENCORE_PAYLOAD.into(),
                            ..Default::default()
                        },
                        LogRecord::default(),
                    ],
                    schema_url: String::new(),
                }],
                schema_url: String::new(),
            }],
        };
        let (items, _) = items_from_logs_request(logs);
        assert!(items[0].bytes() >= big.encoded_len());
    }

    #[test]
    fn export_request_roundtrips_grouping() {
        let req = request(vec![span(1, 1, 2), span(2, 1, 3)]);
        let (items, _) = items_from_request(req.clone());
        assert_eq!(export_request(&items), req);
    }

    #[test]
    fn preserves_resource_scope_metadata_and_grouping() {
        let mut req = request(vec![span(1, 1, 2)]);
        req.resource_spans[0].schema_url = "resource-schema".into();
        req.resource_spans[0].scope_spans[0].schema_url = "scope-schema".into();
        let mut second_scope = req.resource_spans[0].scope_spans[0].clone();
        second_scope.scope.as_mut().unwrap().name = "other".into();
        second_scope.spans = vec![span(2, 2, 3)];
        req.resource_spans[0].scope_spans.push(second_scope);
        let mut second_resource = req.resource_spans[0].clone();
        second_resource.resource = Some(resource("orders"));
        second_resource.scope_spans.truncate(1);
        second_resource.scope_spans[0].spans = vec![span(3, 3, 4)];
        req.resource_spans.push(second_resource);
        let (items, rejected) = items_from_request(req.clone());
        assert_eq!(rejected, 0);
        assert_eq!(export_request(&items), req);
        let logs = ExportLogsServiceRequest {
            resource_logs: req
                .resource_spans
                .into_iter()
                .map(|rs| ResourceLogs {
                    resource: rs.resource,
                    schema_url: rs.schema_url,
                    scope_logs: rs
                        .scope_spans
                        .into_iter()
                        .map(|ss| ScopeLogs {
                            scope: ss.scope,
                            schema_url: ss.schema_url,
                            log_records: ss
                                .spans
                                .into_iter()
                                .map(|s| LogRecord {
                                    trace_id: s.trace_id,
                                    span_id: s.span_id,
                                    event_name: event::ENCORE_PAYLOAD.into(),
                                    ..Default::default()
                                })
                                .collect(),
                        })
                        .collect(),
                })
                .collect(),
        };
        let (items, rejected) = items_from_logs_request(logs.clone());
        assert_eq!(rejected, 0);
        assert_eq!(logs_export_request(&items), logs);
        assert!(items.iter().all(|i| i.bytes()
            > match i {
                Item::Log(l) => l.record.encoded_len(),
                Item::Span(_) => unreachable!(),
            }));
    }

    #[test]
    fn logs_request_admits_payload_events_with_a_trace() {
        let record = |trace: Vec<u8>, span: Vec<u8>, event_name: &str| LogRecord {
            trace_id: trace,
            span_id: span,
            event_name: event_name.into(),
            ..Default::default()
        };
        let payload = |trace, span| record(trace, span, event::ENCORE_PAYLOAD);
        let logs = |log_records| ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                resource: Some(resource("users")),
                scope_logs: vec![ScopeLogs {
                    scope: None,
                    log_records,
                    schema_url: String::new(),
                }],
                schema_url: String::new(),
            }],
        };
        let admitted = vec![
            payload(vec![1; 16], vec![2; 8]),
            payload(vec![1; 16], vec![0; 8]),
        ];
        let mut all = admitted.clone();
        all.extend([
            payload(vec![], vec![]),
            payload(vec![1; 15], vec![2; 8]),
            record(vec![1; 16], vec![2; 8], ""),
            record(vec![], vec![], "other.event"),
        ]);
        let (items, rejected) = items_from_logs_request(logs(all));
        assert_eq!(rejected, 4);
        let ids: Vec<_> = items
            .iter()
            .map(|i| match i {
                Item::Log(l) => (l.trace_id, l.span_id),
                Item::Span(_) => panic!("want a log record"),
            })
            .collect();
        assert_eq!(
            ids,
            [
                (Some(TraceId([1; 16])), Some(SpanId([2; 8]))),
                (Some(TraceId([1; 16])), None),
            ]
        );
        assert!(items.iter().all(Item::is_log));
        assert!(export_request(&items).resource_spans.is_empty());
        assert_eq!(logs_export_request(&items), logs(admitted));
    }
}
