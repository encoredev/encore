//! Validated, match-first tail sampling rules.

use std::{cell::OnceCell, sync::Arc, time::Duration};

use encore_telemetry::otlp::common::v1::{KeyValue, any_value};
use encore_telemetry::otlp::trace::v1::status;

use crate::item::{SpanItem, TraceId};

#[cfg(feature = "binary")]
mod deserialize;

const MAX_NODES: usize = 256;
const MAX_FILTER_DEPTH: usize = 16;
const MAX_COMPARISON_BYTES: usize = 16 * 1024;
const SPAN_PREFIX: &str = "span.attributes.";
const RESOURCE_PREFIX: &str = "resource.attributes.";

/// Validated sampling rules in first-match order.
#[derive(Debug, Clone, PartialEq)]
pub struct SamplingPolicy(Arc<[SamplingRule]>);

/// The filter must match one span; the rate applies to the whole trace.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(
    feature = "binary",
    derive(serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct SamplingRule {
    #[cfg_attr(
        feature = "binary",
        serde(default, deserialize_with = "deserialize::present")
    )]
    filter: Option<Filter>,
    rate: f64,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(
    feature = "binary",
    derive(serde::Deserialize),
    serde(rename_all = "snake_case")
)]
pub enum Filter {
    Comparison(
        #[cfg_attr(feature = "binary", serde(deserialize_with = "deserialize::object"))] Comparison,
    ),
    And(Vec<Filter>),
    Or(Vec<Filter>),
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(
    feature = "binary",
    derive(serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct Comparison {
    pub field: String,
    pub op: Operator,
    pub value: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(
    feature = "binary",
    derive(serde::Deserialize),
    serde(rename_all = "snake_case")
)]
pub enum Operator {
    Eq,
    Ne,
    Gt,
    Gte,
    Lt,
    Lte,
}

#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "binary", derive(serde::Deserialize), serde(untagged))]
pub enum Value {
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
}

/// Invalid ordered rules; diagnostics contain no configured values.
#[derive(Debug, thiserror::Error)]
pub enum PolicyError {
    #[error("invalid sampling rule count")]
    RuleCount,
    #[error("too many sampling rules and filter nodes")]
    NodeCount,
    #[error("sampling filter is nested too deeply")]
    FilterDepth,
    #[error("empty sampling group")]
    EmptyGroup,
    #[error("sampling comparisons exceed text limit")]
    ComparisonBytes,
    #[error("invalid sampling comparison")]
    InvalidComparison,
    #[error("sampling rate out of range 0-1")]
    InvalidRate,
}

impl SamplingRule {
    pub fn new(filter: Option<Filter>, rate: f64) -> Self {
        Self { filter, rate }
    }
}

impl SamplingPolicy {
    /// Validates ordered rules. A rule without a filter matches every trace.
    pub fn new(rules: Vec<SamplingRule>) -> Result<Self, PolicyError> {
        let count = rules.len();
        if count == 0 || count > MAX_NODES {
            return Err(PolicyError::RuleCount);
        }
        let mut nodes = MAX_NODES - count;
        let mut bytes = MAX_COMPARISON_BYTES;
        for rule in &rules {
            if !(0.0..=1.0).contains(&rule.rate) {
                return Err(PolicyError::InvalidRate);
            }
            if let Some(filter) = &rule.filter {
                filter.validate(1, &mut nodes, &mut bytes)?;
            }
        }
        Ok(Self(rules.into()))
    }

    /// A single unconditional rule using only the trace-ID rate.
    pub fn rate(rate: f64) -> Result<Self, PolicyError> {
        Self::new(vec![SamplingRule::new(None, rate)])
    }

    /// A single unconditional rate-one rule. Trace buffering limits still apply.
    pub fn keep_all() -> Self {
        Self::rate(1.0).expect("valid rate")
    }

    #[cfg(test)]
    pub(crate) fn shares_rules_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub(crate) fn keeps(&self, view: &TraceView<'_>) -> bool {
        self.0
            .iter()
            .find(|rule| {
                rule.filter
                    .as_ref()
                    .is_none_or(|filter| view.spans.iter().any(|span| filter.matches(span, view)))
            })
            .is_some_and(|rule| matches_rate(view.trace_id, rate_threshold(rule.rate)))
    }
}

impl Filter {
    fn validate(
        &self,
        depth: usize,
        nodes: &mut usize,
        bytes: &mut usize,
    ) -> Result<(), PolicyError> {
        if depth > MAX_FILTER_DEPTH {
            return Err(PolicyError::FilterDepth);
        }
        *nodes = nodes.checked_sub(1).ok_or(PolicyError::NodeCount)?;
        match self {
            Self::Comparison(cmp) => cmp.validate(bytes),
            Self::And(children) | Self::Or(children) if children.is_empty() => {
                Err(PolicyError::EmptyGroup)
            }
            Self::And(children) | Self::Or(children) => children
                .iter()
                .try_for_each(|child| child.validate(depth + 1, nodes, bytes)),
        }
    }

    fn matches(&self, span: &SpanItem, trace: &TraceView<'_>) -> bool {
        match self {
            Self::Comparison(cmp) => cmp.matches(span, trace),
            Self::And(children) => children.iter().all(|child| child.matches(span, trace)),
            Self::Or(children) => children.iter().any(|child| child.matches(span, trace)),
        }
    }
}

impl Operator {
    fn equality(self) -> bool {
        matches!(self, Self::Eq | Self::Ne)
    }

    fn compare<T: PartialOrd>(self, actual: T, expected: T) -> bool {
        match self {
            Self::Eq => actual == expected,
            Self::Ne => actual != expected,
            Self::Gt => actual > expected,
            Self::Gte => actual >= expected,
            Self::Lt => actual < expected,
            Self::Lte => actual <= expected,
        }
    }
}

impl Value {
    fn duration(&self) -> Option<Duration> {
        match self {
            Self::Int(value) => u64::try_from(*value).ok().map(Duration::from_secs),
            Self::Float(value) => Duration::try_from_secs_f64(*value).ok(),
            _ => None,
        }
    }

    fn text_len(&self) -> usize {
        match self {
            Self::String(value) => value.len(),
            Self::Bool(_) | Self::Int(_) | Self::Float(_) => 0,
        }
    }

    fn matches_attr(&self, op: Operator, actual: &any_value::Value) -> bool {
        use any_value::Value as Otel;
        match (self, actual) {
            (Self::Bool(a), Otel::BoolValue(b)) => op.compare(b, a),
            (Self::Int(a), Otel::IntValue(b)) => op.compare(b, a),
            (Self::Float(a), Otel::DoubleValue(b)) => b.is_finite() && op.compare(b, a),
            (Self::String(a), Otel::StringValue(b)) => op.compare(b, a),
            _ => false,
        }
    }
}

fn status_code(item: &SpanItem) -> status::StatusCode {
    item.span
        .status
        .as_ref()
        .map_or(status::StatusCode::Unset, |status| status.code())
}

impl Comparison {
    pub fn new(field: impl Into<String>, op: Operator, value: Value) -> Self {
        Self {
            field: field.into(),
            op,
            value,
        }
    }

    fn validate(&self, bytes: &mut usize) -> Result<(), PolicyError> {
        let eq = self.op.equality();
        let valid = match (self.field.as_str(), &self.value) {
            ("trace.duration" | "span.duration", value) => value.duration().is_some(),
            ("trace.is_error" | "span.is_error", Value::Bool(_)) => eq,
            ("span.status.code", Value::String(value)) => {
                eq && matches!(value.as_str(), "ERROR" | "OK" | "UNSET")
            }
            ("span.kind", Value::Int(value)) => eq && (0..=5).contains(value),
            ("scope.name" | "span.name", Value::String(value)) => eq && !value.is_empty(),
            (field, value)
                if [SPAN_PREFIX, RESOURCE_PREFIX].iter().any(|prefix| {
                    field
                        .strip_prefix(prefix)
                        .is_some_and(|key| !key.is_empty())
                }) =>
            {
                match value {
                    Value::Float(value) => value.is_finite(),
                    Value::Int(_) => true,
                    _ => eq,
                }
            }
            _ => false,
        };
        if !valid {
            return Err(PolicyError::InvalidComparison);
        }
        *bytes = bytes
            .checked_sub(self.field.len())
            .and_then(|n| n.checked_sub(self.value.text_len()))
            .ok_or(PolicyError::ComparisonBytes)?;
        Ok(())
    }

    fn matches(&self, item: &SpanItem, trace: &TraceView<'_>) -> bool {
        let op = self.op;
        let attr = |attrs: &[KeyValue], key: &str| {
            attrs.iter().any(|attr| {
                attr.key == key
                    && attr
                        .value
                        .as_ref()
                        .and_then(|value| value.value.as_ref())
                        .is_some_and(|value| self.value.matches_attr(op, value))
            })
        };
        match (self.field.as_str(), &self.value) {
            ("trace.duration", value) => op.compare(
                trace.duration(),
                value.duration().expect("validated duration"),
            ),
            ("span.duration", value) => {
                let elapsed = item
                    .span
                    .end_time_unix_nano
                    .saturating_sub(item.span.start_time_unix_nano);
                op.compare(
                    Duration::from_nanos(elapsed),
                    value.duration().expect("validated duration"),
                )
            }
            ("trace.is_error", Value::Bool(value)) => op.compare(trace.is_error(), *value),
            ("span.is_error", Value::Bool(value)) => {
                op.compare(status_code(item) == status::StatusCode::Error, *value)
            }
            ("span.status.code", Value::String(value)) => {
                let code = match status_code(item) {
                    status::StatusCode::Unset => "UNSET",
                    status::StatusCode::Ok => "OK",
                    status::StatusCode::Error => "ERROR",
                };
                op.compare(code, value.as_str())
            }
            ("span.kind", Value::Int(value)) => op.compare(i64::from(item.span.kind), *value),
            ("span.name", Value::String(value)) => op.compare(&item.span.name, value),
            ("scope.name", Value::String(value)) => item
                .origin
                .scope
                .as_ref()
                .is_some_and(|scope| op.compare(&scope.name, value)),
            (field, _) => {
                if let Some(key) = field.strip_prefix(SPAN_PREFIX) {
                    attr(&item.span.attributes, key)
                } else if let Some(key) = field.strip_prefix(RESOURCE_PREFIX) {
                    item.origin
                        .resource
                        .as_ref()
                        .is_some_and(|resource| attr(&resource.attributes, key))
                } else {
                    false
                }
            }
        }
    }
}

/// A trace's observed spans and lazily computed trace fields.
#[derive(Debug)]
pub(crate) struct TraceView<'a> {
    pub trace_id: TraceId,
    pub spans: &'a [SpanItem],
    duration: OnceCell<Duration>,
    is_error: OnceCell<bool>,
}

impl<'a> TraceView<'a> {
    pub(crate) fn new(trace_id: TraceId, spans: &'a [SpanItem]) -> Self {
        Self {
            trace_id,
            spans,
            duration: OnceCell::new(),
            is_error: OnceCell::new(),
        }
    }

    fn duration(&self) -> Duration {
        *self.duration.get_or_init(|| {
            let mut start = u64::MAX;
            let mut end = 0u64;
            for s in self.spans {
                start = start.min(s.span.start_time_unix_nano);
                end = end.max(s.span.end_time_unix_nano);
            }
            Duration::from_nanos(end.saturating_sub(start))
        })
    }

    fn is_error(&self) -> bool {
        *self.is_error.get_or_init(|| {
            self.spans
                .iter()
                .any(|span| status_code(span) == status::StatusCode::Error)
        })
    }
}

fn rate_threshold(rate: f64) -> u128 {
    (rate * (1u128 << 64) as f64) as u128
}

fn matches_rate(trace_id: TraceId, threshold: u128) -> bool {
    // The low 8 bytes carry the randomness (W3C trace-id).
    let value = u64::from_be_bytes(trace_id.0[8..].try_into().expect("8 bytes"));
    u128::from(value) < threshold
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unconditional_rule_shadows_later_rules_and_no_match_drops() {
        let filtered = SamplingRule::new(
            Some(Filter::Comparison(Comparison::new(
                "span.kind",
                Operator::Eq,
                Value::Int(2),
            ))),
            1.0,
        );
        let view = TraceView::new(TraceId([1; 16]), &[]);
        let filtered_only = SamplingPolicy::new(vec![filtered.clone()]).unwrap();
        assert!(!filtered_only.keeps(&view));
        let shadowed = SamplingPolicy::new(vec![
            SamplingRule::new(None, 0.0),
            filtered,
            SamplingRule::new(None, 1.0),
        ])
        .unwrap();
        assert!(!shadowed.keeps(&view));
    }

    #[test]
    fn rates_use_the_low_trace_id_word_with_a_strict_threshold() {
        let keeps = |rate, suffix: u64| {
            let mut id = [0xff; 16];
            id[8..].copy_from_slice(&suffix.to_be_bytes());
            SamplingPolicy::rate(rate)
                .unwrap()
                .keeps(&TraceView::new(TraceId(id), &[]))
        };
        assert!(!keeps(0.0, 0));
        assert!(keeps(1.0, u64::MAX));
        assert!(keeps(0.5, (1 << 63) - 1));
        assert!(!keeps(0.5, 1 << 63));
        assert!(SamplingPolicy::rate(f64::NAN).is_err());
    }
}
