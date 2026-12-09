//! What an exporter queues and merges.

use crate::otlp::collector::logs::v1::ExportLogsServiceRequest;
use crate::otlp::collector::metrics::v1::ExportMetricsServiceRequest;
use crate::otlp::collector::trace::v1::ExportTraceServiceRequest;
use crate::otlp::logs::v1::ResourceLogs;
use crate::otlp::metrics::v1::{Metric, ResourceMetrics, metric};
use crate::otlp::trace::v1::ResourceSpans;

/// What an [`Exporter`](super::Exporter) queues, merges and exports.
pub trait Batch: Send + 'static {
    /// The items it holds, which bound queues and exports.
    fn len(&self) -> usize;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether adjacent batches may share one export.
    fn can_append(&self, _other: &Self) -> bool {
        true
    }

    /// Optional per-batch statistics, shared by every merged batch.
    fn counters(&self) -> Option<std::sync::Arc<super::ExportCounters>> {
        None
    }

    /// Append `other`, which follows `self`.
    fn append(&mut self, other: Self);

    /// How many items a destination dropped for good while exporting it,
    /// taking them out of it, since last asked: counted dropped, not
    /// delivered.
    fn take_dropped(&mut self) -> usize {
        0
    }
}

/// An export request per signal, either empty.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OtlpBatch {
    pub traces: ExportTraceServiceRequest,
    pub logs: ExportLogsServiceRequest,
    pub metrics: ExportMetricsServiceRequest,
}

impl OtlpBatch {
    pub fn spans(&self) -> usize {
        let scopes = self
            .traces
            .resource_spans
            .iter()
            .flat_map(|r| &r.scope_spans);
        scopes.map(|s| s.spans.len()).sum()
    }

    pub fn log_records(&self) -> usize {
        let scopes = self.logs.resource_logs.iter().flat_map(|r| &r.scope_logs);
        scopes.map(|s| s.log_records.len()).sum()
    }

    pub fn data_points(&self) -> usize {
        let metrics = self
            .metrics
            .resource_metrics
            .iter()
            .flat_map(|r| &r.scope_metrics)
            .flat_map(|s| &s.metrics);
        metrics.map(data_points).sum()
    }
}

fn data_points(metric: &Metric) -> usize {
    match &metric.data {
        Some(metric::Data::Gauge(g)) => g.data_points.len(),
        Some(metric::Data::Sum(s)) => s.data_points.len(),
        Some(metric::Data::Histogram(h)) => h.data_points.len(),
        Some(metric::Data::ExponentialHistogram(h)) => h.data_points.len(),
        Some(metric::Data::Summary(s)) => s.data_points.len(),
        None => 0,
    }
}

impl From<ExportTraceServiceRequest> for OtlpBatch {
    fn from(traces: ExportTraceServiceRequest) -> Self {
        OtlpBatch {
            traces,
            ..Default::default()
        }
    }
}

impl From<ExportLogsServiceRequest> for OtlpBatch {
    fn from(logs: ExportLogsServiceRequest) -> Self {
        OtlpBatch {
            logs,
            ..Default::default()
        }
    }
}

impl From<ExportMetricsServiceRequest> for OtlpBatch {
    fn from(metrics: ExportMetricsServiceRequest) -> Self {
        OtlpBatch {
            metrics,
            ..Default::default()
        }
    }
}

impl Batch for OtlpBatch {
    fn len(&self) -> usize {
        self.spans() + self.log_records() + self.data_points()
    }

    /// Items of a resource and scope `self` has join them.
    fn append(&mut self, other: Self) {
        for rs in other.traces.resource_spans {
            append_spans(&mut self.traces.resource_spans, rs);
        }
        for rl in other.logs.resource_logs {
            append_logs(&mut self.logs.resource_logs, rl);
        }
        for rm in other.metrics.resource_metrics {
            append_metrics(&mut self.metrics.resource_metrics, rm);
        }
    }
}

fn append_spans(into: &mut Vec<ResourceSpans>, rs: ResourceSpans) {
    let Some(r) = into
        .iter_mut()
        .find(|r| r.resource == rs.resource && r.schema_url == rs.schema_url)
    else {
        into.push(rs);
        return;
    };
    for ss in rs.scope_spans {
        match r
            .scope_spans
            .iter_mut()
            .find(|s| s.scope == ss.scope && s.schema_url == ss.schema_url)
        {
            Some(s) => s.spans.extend(ss.spans),
            None => r.scope_spans.push(ss),
        }
    }
}

fn append_logs(into: &mut Vec<ResourceLogs>, rl: ResourceLogs) {
    let Some(r) = into
        .iter_mut()
        .find(|r| r.resource == rl.resource && r.schema_url == rl.schema_url)
    else {
        into.push(rl);
        return;
    };
    for sl in rl.scope_logs {
        match r
            .scope_logs
            .iter_mut()
            .find(|s| s.scope == sl.scope && s.schema_url == sl.schema_url)
        {
            Some(s) => s.log_records.extend(sl.log_records),
            None => r.scope_logs.push(sl),
        }
    }
}

/// Metrics of the same name stay separate, their points unmerged.
fn append_metrics(into: &mut Vec<ResourceMetrics>, rm: ResourceMetrics) {
    let Some(r) = into
        .iter_mut()
        .find(|r| r.resource == rm.resource && r.schema_url == rm.schema_url)
    else {
        into.push(rm);
        return;
    };
    for sm in rm.scope_metrics {
        match r
            .scope_metrics
            .iter_mut()
            .find(|s| s.scope == sm.scope && s.schema_url == sm.schema_url)
        {
            Some(s) => s.metrics.extend(sm.metrics),
            None => r.scope_metrics.push(sm),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::otlp::common::v1::{AnyValue, InstrumentationScope, KeyValue, any_value};
    use crate::otlp::logs::v1::{LogRecord, ScopeLogs};
    use crate::otlp::metrics::v1::{
        Gauge, Histogram, HistogramDataPoint, NumberDataPoint, ScopeMetrics,
    };
    use crate::otlp::resource::v1::Resource;
    use crate::otlp::trace::v1::{ScopeSpans, Span};

    fn resource(service: &str) -> Option<Resource> {
        Some(Resource {
            attributes: vec![KeyValue {
                key: "service.name".into(),
                value: Some(AnyValue {
                    value: Some(any_value::Value::StringValue(service.into())),
                }),
            }],
            ..Default::default()
        })
    }

    fn scope(name: &str) -> Option<InstrumentationScope> {
        Some(InstrumentationScope {
            name: name.into(),
            ..Default::default()
        })
    }

    fn logs(service: &str, scope_name: &str, bodies: &[&str]) -> OtlpBatch {
        let log_records = bodies
            .iter()
            .map(|b| LogRecord {
                body: Some(AnyValue {
                    value: Some(any_value::Value::StringValue((*b).into())),
                }),
                ..Default::default()
            })
            .collect();
        ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                resource: resource(service),
                scope_logs: vec![ScopeLogs {
                    scope: scope(scope_name),
                    log_records,
                    schema_url: String::new(),
                }],
                schema_url: String::new(),
            }],
        }
        .into()
    }

    fn spans(service: &str, n: u8) -> OtlpBatch {
        ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                resource: resource(service),
                scope_spans: vec![ScopeSpans {
                    scope: scope("s"),
                    spans: (0..n)
                        .map(|i| Span {
                            span_id: vec![i; 8],
                            ..Default::default()
                        })
                        .collect(),
                    schema_url: String::new(),
                }],
                schema_url: String::new(),
            }],
        }
        .into()
    }

    fn metrics(service: &str, scope_name: &str, data: Vec<metric::Data>) -> OtlpBatch {
        ExportMetricsServiceRequest {
            resource_metrics: vec![ResourceMetrics {
                resource: resource(service),
                scope_metrics: vec![ScopeMetrics {
                    scope: scope(scope_name),
                    metrics: data
                        .into_iter()
                        .map(|d| Metric {
                            name: "m".into(),
                            data: Some(d),
                            ..Default::default()
                        })
                        .collect(),
                    schema_url: String::new(),
                }],
                schema_url: String::new(),
            }],
        }
        .into()
    }

    fn gauge(points: usize) -> metric::Data {
        metric::Data::Gauge(Gauge {
            data_points: vec![NumberDataPoint::default(); points],
        })
    }

    fn histogram(points: usize) -> metric::Data {
        metric::Data::Histogram(Histogram {
            data_points: vec![HistogramDataPoint::default(); points],
            aggregation_temporality: 0,
        })
    }

    #[test]
    fn appending_joins_equal_resources_and_scopes() {
        let mut batch = logs("a", "x", &["1"]);
        batch.append(logs("b", "x", &["2"]));
        batch.append(logs("a", "x", &["3"]));
        batch.append(logs("a", "y", &["4", "5"]));
        batch.append(spans("a", 2));
        batch.append(spans("a", 1));

        assert_eq!(batch.len(), 8);
        assert_eq!((batch.spans(), batch.log_records()), (3, 5));
        let shape: Vec<usize> = batch
            .logs
            .resource_logs
            .iter()
            .flat_map(|r| &r.scope_logs)
            .map(|s| s.log_records.len())
            .collect();
        assert_eq!(shape, [2, 2, 1], "a: x, y; b: x");
        assert_eq!(batch.logs.resource_logs.len(), 2);
        assert_eq!(batch.traces.resource_spans.len(), 1);
        assert_eq!(batch.traces.resource_spans[0].scope_spans.len(), 1);
    }

    #[test]
    fn metrics_count_data_points() {
        let mut batch = metrics("a", "x", vec![gauge(2), histogram(3)]);
        batch.append(metrics("a", "x", vec![gauge(1)]));
        batch.append(metrics("a", "y", vec![histogram(1)]));
        batch.append(metrics("b", "x", vec![gauge(0)]));
        batch.append(spans("a", 1));

        assert_eq!(batch.data_points(), 7);
        assert_eq!(batch.len(), 8);
        let shape: Vec<usize> = batch
            .metrics
            .resource_metrics
            .iter()
            .flat_map(|r| &r.scope_metrics)
            .map(|s| s.metrics.len())
            .collect();
        assert_eq!(shape, [3, 1, 1], "a: x, y; b: x");
    }

    #[test]
    fn an_empty_batch_has_no_items() {
        assert!(OtlpBatch::default().is_empty());
        assert!(!spans("a", 1).is_empty());
        assert!(!metrics("a", "x", vec![gauge(1)]).is_empty());
        assert!(metrics("a", "x", vec![gauge(0)]).is_empty());
    }
}
