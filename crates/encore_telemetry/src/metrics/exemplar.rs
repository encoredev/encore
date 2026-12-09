//! Exemplars: measurements kept with their trace, as samples of a series.
//!
//! The filter is trace-based: a measurement taken in a sampled span, the
//! current context's or one a host names, may become an exemplar.

use std::sync::Mutex;
use std::time::SystemTime;

use opentelemetry::trace::{SpanContext, SpanId, TraceContextExt, TraceId};
use opentelemetry::{Context, KeyValue};
use rand::Rng;

use super::NumberValue;

/// A measurement kept with the span it was taken in.
#[derive(Debug, Clone, PartialEq)]
pub struct Exemplar {
    /// The measurement's attributes its series does not have: those of a
    /// measurement in the overflow series.
    pub filtered_attributes: Vec<KeyValue>,
    pub time: SystemTime,
    pub value: NumberValue,
    pub trace_id: TraceId,
    pub span_id: SpanId,
}

/// The sampled span in the current context.
pub(super) fn sampled_span() -> Option<(TraceId, SpanId)> {
    Context::map_current(|cx| {
        if !cx.has_active_span() {
            return None;
        }
        sampled(Some(cx.span().span_context()))
    })
}

/// `span`, if sampled.
pub(super) fn sampled(span: Option<&SpanContext>) -> Option<(TraceId, SpanId)> {
    let span = span?;
    (span.is_sampled() && span.is_valid()).then(|| (span.trace_id(), span.span_id()))
}

/// How a series keeps exemplars.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Slots {
    /// One per histogram bucket, the last measurement in it.
    Aligned(usize),
    /// Up to this many, sampled uniformly from the measurements offered
    /// since the previous collection.
    Sampled(usize),
}

/// A series' exemplars; allocated at the first one offered.
#[derive(Debug, Default)]
pub(super) struct Reservoir(Mutex<State>);

#[derive(Debug, Default)]
struct State {
    slots: Vec<Option<Exemplar>>,
    /// Measurements offered since the previous collection.
    offered: u64,
}

impl Reservoir {
    /// Offers a measurement, in `bucket` for aligned slots; `exemplar` makes
    /// its exemplar if it is kept.
    pub(super) fn offer(&self, slots: Slots, bucket: usize, exemplar: impl FnOnce() -> Exemplar) {
        let mut state = self.0.lock().unwrap_or_else(|p| p.into_inner());
        let (n, slot) = match slots {
            Slots::Aligned(n) => (n, bucket),
            Slots::Sampled(n) => {
                state.offered += 1;
                let slot = if state.offered <= n as u64 {
                    (state.offered - 1) as usize
                } else {
                    rand::thread_rng().gen_range(0..state.offered) as usize
                };
                (n, slot)
            }
        };
        if slot >= n {
            return;
        }
        if state.slots.len() < n {
            state.slots.resize(n, None);
        }
        state.slots[slot] = Some(exemplar());
    }

    /// The exemplars kept, emptied; sampling starts over.
    pub(super) fn collect(&self) -> Vec<Exemplar> {
        let mut state = self.0.lock().unwrap_or_else(|p| p.into_inner());
        state.offered = 0;
        std::mem::take(&mut state.slots)
            .into_iter()
            .flatten()
            .collect()
    }
}
