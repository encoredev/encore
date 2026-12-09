//! Per-tenant trace buffering limits.

use std::time::Duration;

/// A tenant's limits on buffering its traces.
///
/// A trace is decided at the earliest of: `trace_idle_timeout` after its
/// last span or payload event; `decision_timeout` after its first; on
/// reaching `span_limit` spans. While the tenant buffers more than
/// `cache_capacity` traces or `max_alloc` bytes, its oldest trace is
/// decided early. Its decisions are remembered for late items for
/// `decision_ttl`, at most the latest `decision_cache`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "binary", derive(serde::Deserialize))]
#[cfg_attr(feature = "binary", serde(default, deny_unknown_fields))]
pub struct Limits {
    /// Per-trace idle wait since last span/payload (default 5s).
    #[cfg_attr(
        feature = "binary",
        serde(deserialize_with = "crate::duration::deserialize")
    )]
    pub trace_idle_timeout: Duration,
    /// Per-trace maximum wait since first item (default 30s).
    #[cfg_attr(
        feature = "binary",
        serde(deserialize_with = "crate::duration::deserialize")
    )]
    pub decision_timeout: Duration,
    /// Spans per buffered trace before deciding (default 10,000).
    pub span_limit: usize,
    /// Buffered traces per tenant before deciding oldest (default 50,000).
    pub cache_capacity: usize,
    /// Per-tenant byte cap (default 256 MiB); global buffered-byte cap also applies.
    /// Bytes of encoded spans and payload events, with their resources and
    /// scopes; buffered decoded, they take several times as much memory.
    pub max_alloc: usize,
    /// Cached trace decisions per tenant (default 100,000); global cap also applies.
    pub decision_cache: usize,
    /// Cached-decision lifetime since decision, not last hit (default 60s).
    #[cfg_attr(
        feature = "binary",
        serde(deserialize_with = "crate::duration::deserialize")
    )]
    pub decision_ttl: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        DEFAULT_LIMITS
    }
}

/// Default [`Limits`] in [`SamplerConfig`](crate::SamplerConfig), sized for a
/// dedicated sampler of about 2 vCPU and 4 GiB. Encoded items take several
/// times as much memory when decoded.
pub const DEFAULT_LIMITS: Limits = Limits {
    trace_idle_timeout: Duration::from_secs(5),
    decision_timeout: Duration::from_secs(30),
    span_limit: 10_000,
    cache_capacity: 50_000,
    max_alloc: 256 << 20,
    decision_cache: 100_000,
    decision_ttl: Duration::from_secs(60),
};
