//! W3C Trace Context formats of a [`SpanContext`] the OTel API lacks: the
//! `traceparent` header (the API crate has no propagator) and the host wire
//! form.

use opentelemetry::trace::{SpanContext, SpanId, TraceFlags, TraceId, TraceState};

use super::ids::{parse_span_id, parse_trace_id};

/// Length of [`SpanContextExt::to_bytes`].
pub const CONTEXT_BYTES_LEN: usize = 25;

/// W3C formats of a span context.
pub trait SpanContextExt: Sized {
    /// The W3C `traceparent` header value (version 00).
    fn to_traceparent(&self) -> String;

    /// Parses a W3C `traceparent` header value and an optional `tracestate`
    /// into a remote context. Returns `None` for malformed input or all-zero
    /// IDs. Versions above 00 are parsed by their version-00 prefix, as the
    /// spec requires.
    fn parse_traceparent(traceparent: &str, tracestate: Option<&str>) -> Option<Self>;

    /// The host wire form: `trace_id[16] span_id[8] flags[1]`. The
    /// tracestate travels separately.
    fn to_bytes(&self) -> [u8; CONTEXT_BYTES_LEN];

    /// Parses [`Self::to_bytes`] into a local context with an empty
    /// tracestate. Returns `None` for a wrong length or zero IDs.
    fn from_bytes(bytes: &[u8]) -> Option<Self>;
}

impl SpanContextExt for SpanContext {
    fn to_traceparent(&self) -> String {
        format!(
            "00-{}-{}-{:02x}",
            self.trace_id(),
            self.span_id(),
            self.trace_flags().to_u8()
        )
    }

    fn parse_traceparent(traceparent: &str, tracestate: Option<&str>) -> Option<SpanContext> {
        const LEN: usize = 55;
        let tp = traceparent.trim().as_bytes();
        if tp.len() < LEN {
            return None;
        }
        let version = std::str::from_utf8(&tp[0..2]).ok()?;
        if !is_lower_hex(version) || version == "ff" {
            return None;
        }
        if version == "00" && tp.len() != LEN {
            return None;
        }
        if tp.len() > LEN && tp[LEN] != b'-' {
            return None;
        }
        if tp[2] != b'-' || tp[35] != b'-' || tp[52] != b'-' {
            return None;
        }
        let tp = std::str::from_utf8(&tp[..LEN]).ok()?;
        let (trace_id, span_id, flags) = (&tp[3..35], &tp[36..52], &tp[53..55]);
        if !is_lower_hex(trace_id) || !is_lower_hex(span_id) || !is_lower_hex(flags) {
            return None;
        }
        let ctx = SpanContext::new(
            parse_trace_id(trace_id).ok()?,
            parse_span_id(span_id).ok()?,
            TraceFlags::new(u8::from_str_radix(flags, 16).ok()?),
            true,
            tracestate.map(parse_tracestate).unwrap_or_default(),
        );
        ctx.is_valid().then_some(ctx)
    }

    fn to_bytes(&self) -> [u8; CONTEXT_BYTES_LEN] {
        let mut out = [0u8; CONTEXT_BYTES_LEN];
        out[..16].copy_from_slice(&self.trace_id().to_bytes());
        out[16..24].copy_from_slice(&self.span_id().to_bytes());
        out[24] = self.trace_flags().to_u8();
        out
    }

    fn from_bytes(bytes: &[u8]) -> Option<SpanContext> {
        let bytes: &[u8; CONTEXT_BYTES_LEN] = bytes.try_into().ok()?;
        let ctx = SpanContext::new(
            TraceId::from_bytes(bytes[..16].try_into().ok()?),
            SpanId::from_bytes(bytes[16..24].try_into().ok()?),
            TraceFlags::new(bytes[24]),
            false,
            TraceState::NONE,
        );
        ctx.is_valid().then_some(ctx)
    }
}

/// Parses a W3C `tracestate` value. List members are trimmed and empty ones
/// skipped; an invalid value is discarded, as the spec requires.
pub fn parse_tracestate(s: &str) -> TraceState {
    let members = s
        .split(',')
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(|m| m.split_once('='));
    let Some(pairs) = members.collect::<Option<Vec<_>>>() else {
        return TraceState::NONE;
    };
    if pairs.is_empty() {
        return TraceState::NONE;
    }
    TraceState::from_key_value(pairs).unwrap_or_default()
}

fn is_lower_hex(s: &str) -> bool {
    s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}
