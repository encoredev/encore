//! Trace and span ID generation and strict hex parsing, and the clocks
//! spans are timed with.

use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use opentelemetry::trace::{SpanId, TraceId};

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ParseIdError {
    #[error("invalid id length {got}, expected {want} hex characters")]
    InvalidLength { got: usize, want: usize },
    #[error("invalid hex character {0:?}")]
    InvalidHex(char),
}

/// A random non-zero trace ID.
pub fn random_trace_id() -> TraceId {
    loop {
        let id = TraceId::from_bytes(rand::random());
        if id != TraceId::INVALID {
            return id;
        }
    }
}

/// A random non-zero span ID.
pub fn random_span_id() -> SpanId {
    loop {
        let id = SpanId::from_bytes(rand::random());
        if id != SpanId::INVALID {
            return id;
        }
    }
}

/// Parses exactly 32 hex characters.
pub fn parse_trace_id(s: &str) -> Result<TraceId, ParseIdError> {
    let mut bytes = [0u8; 16];
    parse_hex(s, &mut bytes)?;
    Ok(TraceId::from_bytes(bytes))
}

/// Parses exactly 16 hex characters.
pub fn parse_span_id(s: &str) -> Result<SpanId, ParseIdError> {
    let mut bytes = [0u8; 8];
    parse_hex(s, &mut bytes)?;
    Ok(SpanId::from_bytes(bytes))
}

fn parse_hex(s: &str, out: &mut [u8]) -> Result<(), ParseIdError> {
    if s.len() != out.len() * 2 {
        return Err(ParseIdError::InvalidLength {
            got: s.len(),
            want: out.len() * 2,
        });
    }
    for (i, pair) in s.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        out[i] = (hex_digit(pair[0])? << 4) | hex_digit(pair[1])?;
    }
    Ok(())
}

fn hex_digit(c: u8) -> Result<u8, ParseIdError> {
    match c {
        b'0'..=b'9' => Ok(c - b'0'),
        b'a'..=b'f' => Ok(c - b'a' + 10),
        b'A'..=b'F' => Ok(c - b'A' + 10),
        _ => Err(ParseIdError::InvalidHex(c as char)),
    }
}

/// The process-wide monotonic clock, in nanoseconds. Only differences are
/// meaningful. Readings start at 2^62 so instants before the first reading
/// (back-dated span starts) are representable.
pub fn mono_nanos() -> u64 {
    const BASE: u64 = 1 << 62;
    static ANCHOR: OnceLock<Instant> = OnceLock::new();
    BASE + ANCHOR.get_or_init(Instant::now).elapsed().as_nanos() as u64
}

/// Wall-clock nanoseconds since the Unix epoch.
pub fn wall_clock_nanos() -> u64 {
    unix_nanos(SystemTime::now())
}

/// Nanoseconds since the Unix epoch; zero before it.
pub fn unix_nanos(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

/// The time `nanos` after the Unix epoch.
pub fn from_unix_nanos(nanos: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_nanos(nanos)
}
