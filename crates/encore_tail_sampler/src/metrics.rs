use std::collections::BTreeMap;
use std::fmt::{Display, Write};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::{clock::now, sync::lock};

/// Operational metrics for one sampler pipeline and its destination workers.
#[derive(Debug, Default)]
pub struct Metrics {
    admitted: Signals,
    ingest_queue: Mutex<IngestQueue>,
    ingress_refused: [AtomicU64; IngressRefusal::ALL.len()],
    sampled_out: Signals,
    downstream_accepted: AtomicU64,
    lost: [AtomicU64; Loss::ALL.len()],
}

#[derive(Debug, Default)]
struct IngestQueue {
    next_id: u64,
    pending: BTreeMap<u64, Arc<IngestBatch>>,
}

#[derive(Debug)]
pub(crate) struct IngestBatch {
    id: u64,
    enqueued_at: Instant,
    items: AtomicUsize,
}

#[derive(Clone, Copy)]
pub(crate) enum IngressRefusal {
    GlobalInflight,
    TenantInflight,
    AuthUnavailable,
    PolicyUnavailable,
    Deadline,
    RateTenantTableFull,
    RateRequests,
    RateBytes,
    QueueFull,
    BytesFull,
    QueueClosed,
}

impl IngressRefusal {
    const ALL: [(Self, &'static str); 11] = [
        (Self::GlobalInflight, "global_inflight"),
        (Self::TenantInflight, "tenant_inflight"),
        (Self::AuthUnavailable, "auth_unavailable"),
        (Self::PolicyUnavailable, "policy_unavailable"),
        (Self::Deadline, "request_deadline"),
        (Self::RateTenantTableFull, "ingress_rate_tenant_table_full"),
        (Self::RateRequests, "ingress_rate_requests"),
        (Self::RateBytes, "ingress_rate_bytes"),
        (Self::QueueFull, "ingest_queue_full"),
        (Self::BytesFull, "ingest_bytes_full"),
        (Self::QueueClosed, "ingest_closed"),
    ];

    pub(crate) fn label(self) -> &'static str {
        Self::ALL[self as usize].1
    }
}

#[derive(Debug, Default)]
struct Signals {
    spans: AtomicU64,
    logs: AtomicU64,
}

#[derive(Clone, Copy)]
pub(crate) enum Loss {
    IngestCancelled,
    TraceByteLimit,
    TraceBufferCancelled,
    ForwardCancelled,
    TenantOutputBudget,
    GlobalOutputBudget,
    ExportQueueFull,
    ExportQueueClosed,
    ExportCancelled,
    ExportFailed,
    DownstreamRejected,
    DownstreamUnrouted,
}

impl Loss {
    const ALL: [(Self, &'static str); 12] = [
        (Self::IngestCancelled, "ingest_cancelled"),
        (Self::TraceByteLimit, "trace_byte_limit"),
        (Self::TraceBufferCancelled, "trace_buffer_cancelled"),
        (Self::ForwardCancelled, "forward_cancelled"),
        (Self::TenantOutputBudget, "tenant_output_budget"),
        (Self::GlobalOutputBudget, "global_output_budget"),
        (Self::ExportQueueFull, "export_queue_full"),
        (Self::ExportQueueClosed, "export_queue_closed"),
        (Self::ExportCancelled, "export_cancelled"),
        (Self::ExportFailed, "export_failed"),
        (Self::DownstreamRejected, "downstream_rejected"),
        (Self::DownstreamUnrouted, "downstream_unrouted"),
    ];

    pub(crate) fn label(self) -> &'static str {
        Self::ALL[self as usize].1
    }
}

impl Metrics {
    pub(crate) fn enqueue(&self, count: usize) -> Arc<IngestBatch> {
        let mut queue = lock(&self.ingest_queue);
        let batch = Arc::new(IngestBatch {
            id: queue.next_id,
            enqueued_at: now(),
            items: AtomicUsize::new(count),
        });
        queue.next_id += 1;
        queue.pending.insert(batch.id, batch.clone());
        batch
    }

    pub(crate) fn leave_queue(&self, batch: &IngestBatch) {
        if batch.items.fetch_sub(1, Relaxed) == 1 {
            lock(&self.ingest_queue).pending.remove(&batch.id);
        }
    }

    pub(crate) fn refuse_ingress(&self, reason: IngressRefusal) {
        self.ingress_refused[reason as usize].fetch_add(1, Relaxed);
    }

    pub(crate) fn admit(&self, logs: bool, count: u64) {
        let counter = if logs {
            &self.admitted.logs
        } else {
            &self.admitted.spans
        };
        counter.fetch_add(count, Relaxed);
    }

    pub(crate) fn sample_out(&self, spans: u64, logs: u64) {
        self.sampled_out.spans.fetch_add(spans, Relaxed);
        self.sampled_out.logs.fetch_add(logs, Relaxed);
    }

    pub(crate) fn accept_downstream(&self, count: u64) {
        if count != 0 {
            self.downstream_accepted.fetch_add(count, Relaxed);
        }
    }

    pub(crate) fn lose(&self, reason: Loss, count: u64) {
        if count != 0 {
            self.lost[reason as usize].fetch_add(count, Relaxed);
        }
    }

    /// Renders Prometheus text format 0.0.4. Queue gauges use the same per-batch counts.
    pub fn prometheus_text(&self) -> String {
        let mut text = String::new();
        for (name, help, counters) in [
            (
                "admitted_items",
                "Valid items admitted to the sampler queue.",
                &self.admitted,
            ),
            (
                "sampled_out_items",
                "Admitted items intentionally dropped by sampling policy.",
                &self.sampled_out,
            ),
        ] {
            let name = family(&mut text, name, help);
            sample(&mut text, &name, ",signal=\"traces\"", &counters.spans);
            sample(&mut text, &name, ",signal=\"logs\"", &counters.logs);
        }
        let name = family(
            &mut text,
            "downstream_accepted_items",
            "Destination copies acknowledged as accepted by exporters.",
        );
        sample(&mut text, &name, "", &self.downstream_accepted);
        let name = family(
            &mut text,
            "unexpected_lost_items",
            "Unexpected terminal losses of admitted items or destination copies, by stage.",
        );
        for (reason, label) in Loss::ALL {
            sample(
                &mut text,
                &name,
                &format!(",reason=\"{label}\""),
                &self.lost[reason as usize],
            );
        }
        let name = family(
            &mut text,
            "retryable_ingress_refused_requests",
            "OTLP export requests refused retryably before enqueue, by reason.",
        );
        for (reason, label) in IngressRefusal::ALL {
            sample(
                &mut text,
                &name,
                &format!(",reason=\"{label}\""),
                &self.ingress_refused[reason as usize],
            );
        }
        let (items, age_seconds) = {
            let queue = lock(&self.ingest_queue);
            let mut items = 0;
            let mut oldest = None;
            // A batch can reach zero while its last item waits to remove it.
            for batch in queue.pending.values() {
                let remaining = batch.items.load(Relaxed);
                if remaining > 0 {
                    items += remaining;
                    oldest.get_or_insert(batch.enqueued_at);
                }
            }
            let age = oldest.map_or(0.0, |at| now().saturating_duration_since(at).as_secs_f64());
            (items, age)
        };
        gauge(
            &mut text,
            "ingest_queued_items",
            "Admitted spans and payload logs pending in the sampler ingest queue.",
            items,
        );
        gauge(
            &mut text,
            "ingest_oldest_pending_age_seconds",
            "Seconds since enqueue of the oldest pending ingest item, or zero when empty.",
            age_seconds,
        );
        text
    }
}

fn family(text: &mut String, metric: &str, help: &str) -> String {
    let name = format!("encore_tail_sampler_{metric}_total");
    writeln!(text, "# HELP {name} {help}\n# TYPE {name} counter").unwrap();
    name
}

fn sample(text: &mut String, name: &str, labels: &str, count: &AtomicU64) {
    write_sample(text, name, labels, count.load(Relaxed));
}

fn gauge(text: &mut String, metric: &str, help: &str, value: impl Display) {
    let name = format!("encore_tail_sampler_{metric}");
    writeln!(text, "# HELP {name} {help}\n# TYPE {name} gauge").unwrap();
    write_sample(text, &name, "", value);
}

fn write_sample(text: &mut String, name: &str, labels: &str, value: impl Display) {
    writeln!(text, "{name}{{service=\"tail-sampler\"{labels}}} {value}").unwrap();
}
