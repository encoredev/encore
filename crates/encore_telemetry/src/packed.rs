//! Packed buffers: how a host hands a span to the pipeline in one crossing.
//! Hosts encode; this module decodes. The layout carries a span end
//! (everything) and a span start (scope, attributes, and links only; the
//! other fields are ignored and may be zero).
//!
//! All integers are little-endian. `str` is a reference `(offset u32,
//! len u32)` into the data table, which ends the buffer; string references
//! are UTF-8. Sections follow the header in order, each sized by its count,
//! so section offsets follow from the counts.
//! Reserved bytes are written as zero and ignored.
//!
//! ```text
//! header, 120 bytes
//!   0 u8   version (1)
//!   1 u8   kind (INTERNAL=0 SERVER=1 CLIENT=2 PRODUCER=3 CONSUMER=4)
//!   2 u8   status code (UNSET=0 OK=1 ERROR=2)
//!   3 u8   trace flags
//!   4 u32  span attribute count: attributes [0, n) are the span's
//!   8 u32  attribute count: the span's, then event and link attributes
//!  12 u32  array item count
//!  16 u32  event count
//!  20 u32  link count
//!  24 str  name
//!  32 str  status message (read for ERROR only)
//!  40 str  tracestate
//!  48 [16] trace id
//!  64 [8]  span id
//!  72 [8]  parent span id (zero: none)
//!  80 u64  start unix nanos
//!  88 u64  start mono nanos
//!  96 u64  end unix nanos (zero: now)
//! 104 str  instrumentation scope name
//! 112 str  instrumentation scope version (empty: none)
//! attribute, 24 bytes each, at 120
//!   0 str  key
//!   8 u8   type: STR=0 BOOL=1 I64=2 F64=3
//!               STR_ARRAY=4 BOOL_ARRAY=5 I64_ARRAY=6 F64_ARRAY=7
//!   9 [7]  reserved
//!  16 [8]  value: STR: str
//!                 BOOL: u8 (0 or 1), [7] reserved
//!                 I64: i64; F64: f64
//!                 arrays: first item u32, item count u32
//! array item, 8 bytes each: str | u8 bool + [7] reserved | i64 | f64,
//!   typed by the attribute referencing it
//! event, 24 bytes each
//!   0 str  name
//!   8 u64  time unix nanos
//!  16 u32  first attribute, 20 u32 attribute count
//! link, 48 bytes each
//!   0 [16] trace id, 16 [8] span id, 24 u8 trace flags, 25 [3] reserved
//!  28 str  tracestate
//!  36 u32  first attribute, 40 u32 attribute count, 44 [4] reserved
//! data table: string contents
//! ```
//!
//! Links with a zero trace or span ID are skipped.

use opentelemetry::trace::{
    Event, Link, SpanContext, SpanId, SpanKind, Status, TraceFlags, TraceId,
};
use opentelemetry::{Array, KeyValue, StringValue, Value};

use super::context::parse_tracestate;
use super::ids::from_unix_nanos;
use super::pipeline::SpanStart;

pub const VERSION: u8 = 1;
pub const HEADER_LEN: usize = 120;
pub const ATTR_LEN: usize = 24;
pub const ITEM_LEN: usize = 8;
pub const EVENT_LEN: usize = 24;
pub const LINK_LEN: usize = 48;

pub const TYPE_STR: u8 = 0;
pub const TYPE_BOOL: u8 = 1;
pub const TYPE_I64: u8 = 2;
pub const TYPE_F64: u8 = 3;
pub const TYPE_STR_ARRAY: u8 = 4;
pub const TYPE_BOOL_ARRAY: u8 = 5;
pub const TYPE_I64_ARRAY: u8 = 6;
pub const TYPE_F64_ARRAY: u8 = 7;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PackedError {
    #[error("packed span: truncated")]
    Truncated,
    #[error("packed span: unsupported version {0}")]
    UnsupportedVersion(u8),
    #[error("packed span: invalid kind {0}")]
    InvalidKind(u8),
    #[error("packed span: invalid status code {0}")]
    InvalidStatus(u8),
    #[error("packed span: invalid attribute type {0}")]
    InvalidAttrType(u8),
    #[error("packed span: {0} out of range")]
    OutOfRange(&'static str),
    #[error("packed span: invalid utf-8")]
    InvalidUtf8,
    #[error("packed span: zero trace or span id")]
    InvalidContext,
}

/// A decoded span end buffer.
#[derive(Debug, Clone, PartialEq)]
pub struct PackedSpan {
    pub start: SpanStart,
    pub scope_name: String,
    /// Empty: none.
    pub scope_version: String,
    pub name: String,
    pub kind: SpanKind,
    pub parent_span_id: Option<SpanId>,
    pub attrs: Vec<KeyValue>,
    pub links: Vec<Link>,
    pub events: Vec<Event>,
    pub status: Status,
    /// The end time; now when `None`.
    pub end_unix_nanos: Option<u64>,
}

/// A decoded span start buffer.
#[derive(Debug, Clone, PartialEq)]
pub struct PackedStart {
    pub scope_name: String,
    /// Empty: none.
    pub scope_version: String,
    pub attrs: Vec<KeyValue>,
    pub links: Vec<Link>,
}

/// The span kind of a packed discriminant (the OTel API order).
pub fn kind_from_u8(v: u8) -> Option<SpanKind> {
    Some(match v {
        0 => SpanKind::Internal,
        1 => SpanKind::Server,
        2 => SpanKind::Client,
        3 => SpanKind::Producer,
        4 => SpanKind::Consumer,
        _ => return None,
    })
}

/// The packed discriminant of a span kind.
pub fn kind_to_u8(kind: &SpanKind) -> u8 {
    match kind {
        SpanKind::Internal => 0,
        SpanKind::Server => 1,
        SpanKind::Client => 2,
        SpanKind::Producer => 3,
        SpanKind::Consumer => 4,
    }
}

/// Decodes a span end buffer. Fails on zero trace or span IDs.
pub fn decode_span(buf: &[u8]) -> Result<PackedSpan, PackedError> {
    let raw = decode(buf)?;
    if !raw.ctx.is_valid() {
        return Err(PackedError::InvalidContext);
    }
    Ok(PackedSpan {
        start: SpanStart {
            ctx: raw.ctx,
            start_unix_nanos: raw.start_unix_nanos,
            start_mono_nanos: raw.start_mono_nanos,
        },
        scope_name: raw.scope_name,
        scope_version: raw.scope_version,
        name: raw.name,
        kind: raw.kind,
        parent_span_id: raw.parent_span_id,
        attrs: raw.attrs,
        links: raw.links,
        events: raw.events,
        status: raw.status,
        end_unix_nanos: raw.end_unix_nanos,
    })
}

/// Decodes the scope, attributes, and links of a span start buffer.
pub fn decode_start(buf: &[u8]) -> Result<PackedStart, PackedError> {
    let raw = decode(buf)?;
    Ok(PackedStart {
        scope_name: raw.scope_name,
        scope_version: raw.scope_version,
        attrs: raw.attrs,
        links: raw.links,
    })
}

struct Raw {
    scope_name: String,
    scope_version: String,
    kind: SpanKind,
    status: Status,
    name: String,
    ctx: SpanContext,
    parent_span_id: Option<SpanId>,
    start_unix_nanos: u64,
    start_mono_nanos: u64,
    end_unix_nanos: Option<u64>,
    attrs: Vec<KeyValue>,
    events: Vec<Event>,
    links: Vec<Link>,
}

struct Reader<'a> {
    buf: &'a [u8],
    table: &'a [u8],
}

impl<'a> Reader<'a> {
    fn bytes<const N: usize>(&self, off: usize) -> Result<[u8; N], PackedError> {
        off.checked_add(N)
            .and_then(|end| self.buf.get(off..end))
            .and_then(|b| b.try_into().ok())
            .ok_or(PackedError::Truncated)
    }

    fn u8(&self, off: usize) -> Result<u8, PackedError> {
        self.buf.get(off).copied().ok_or(PackedError::Truncated)
    }

    fn u32(&self, off: usize) -> Result<usize, PackedError> {
        Ok(u32::from_le_bytes(self.bytes(off)?) as usize)
    }

    fn u64(&self, off: usize) -> Result<u64, PackedError> {
        Ok(u64::from_le_bytes(self.bytes(off)?))
    }

    fn data(&self, off: usize) -> Result<&'a [u8], PackedError> {
        let start = self.u32(off)?;
        let len = self.u32(off + 4)?;
        start
            .checked_add(len)
            .and_then(|end| self.table.get(start..end))
            .ok_or(PackedError::OutOfRange("string"))
    }

    fn str(&self, off: usize) -> Result<&'a str, PackedError> {
        std::str::from_utf8(self.data(off)?).map_err(|_| PackedError::InvalidUtf8)
    }

    fn string(&self, off: usize) -> Result<String, PackedError> {
        self.str(off).map(str::to_owned)
    }
}

fn section(off: usize, count: usize, len: usize) -> Result<usize, PackedError> {
    count
        .checked_mul(len)
        .and_then(|n| n.checked_add(off))
        .ok_or(PackedError::OutOfRange("section"))
}

fn range(first: usize, count: usize, len: usize, what: &'static str) -> Result<(), PackedError> {
    match first.checked_add(count) {
        Some(end) if end <= len => Ok(()),
        _ => Err(PackedError::OutOfRange(what)),
    }
}

fn decode(buf: &[u8]) -> Result<Raw, PackedError> {
    if buf.len() < HEADER_LEN {
        return Err(PackedError::Truncated);
    }
    if buf[0] != VERSION {
        return Err(PackedError::UnsupportedVersion(buf[0]));
    }
    let head = Reader { buf, table: &[] };
    let span_attr_count = head.u32(4)?;
    let attr_count = head.u32(8)?;
    let item_count = head.u32(12)?;
    let event_count = head.u32(16)?;
    let link_count = head.u32(20)?;
    if span_attr_count > attr_count {
        return Err(PackedError::OutOfRange("span attribute count"));
    }

    let attrs_off = HEADER_LEN;
    let items_off = section(attrs_off, attr_count, ATTR_LEN)?;
    let events_off = section(items_off, item_count, ITEM_LEN)?;
    let links_off = section(events_off, event_count, EVENT_LEN)?;
    let table_off = section(links_off, link_count, LINK_LEN)?;
    let table = buf.get(table_off..).ok_or(PackedError::Truncated)?;
    let r = Reader { buf, table };

    let kind = kind_from_u8(buf[1]).ok_or(PackedError::InvalidKind(buf[1]))?;
    let status = match buf[2] {
        0 => Status::Unset,
        1 => Status::Ok,
        2 => Status::error(r.string(32)?),
        c => return Err(PackedError::InvalidStatus(c)),
    };

    let mut attrs = decode_attrs(&r, attrs_off, attr_count, items_off, item_count)?;

    let slice = |first: usize, count: usize, what| -> Result<Vec<KeyValue>, PackedError> {
        range(first, count, attr_count, what)?;
        Ok(attrs[first..first + count].to_vec())
    };

    let mut events = Vec::with_capacity(event_count);
    for i in 0..event_count {
        let off = events_off + i * EVENT_LEN;
        events.push(Event::new(
            r.string(off)?,
            from_unix_nanos(r.u64(off + 8)?),
            slice(r.u32(off + 16)?, r.u32(off + 20)?, "event attributes")?,
            0,
        ));
    }

    let mut links = Vec::with_capacity(link_count);
    for i in 0..link_count {
        let off = links_off + i * LINK_LEN;
        let ctx = SpanContext::new(
            TraceId::from_bytes(r.bytes(off)?),
            SpanId::from_bytes(r.bytes(off + 16)?),
            TraceFlags::new(r.u8(off + 24)?),
            false,
            parse_tracestate(r.str(off + 28)?),
        );
        let attrs = slice(r.u32(off + 36)?, r.u32(off + 40)?, "link attributes")?;
        if ctx.is_valid() {
            links.push(Link::new(ctx, attrs, 0));
        }
    }

    // The span's own come first: kept, not copied, as they are most of them.
    range(0, span_attr_count, attr_count, "span attributes")?;
    attrs.truncate(span_attr_count);
    let parent = SpanId::from_bytes(r.bytes(72)?);
    let end = r.u64(96)?;
    Ok(Raw {
        scope_name: r.string(104)?,
        scope_version: r.string(112)?,
        kind,
        status,
        name: r.string(24)?,
        ctx: SpanContext::new(
            TraceId::from_bytes(r.bytes(48)?),
            SpanId::from_bytes(r.bytes(64)?),
            TraceFlags::new(buf[3]),
            false,
            parse_tracestate(r.str(40)?),
        ),
        parent_span_id: (parent != SpanId::INVALID).then_some(parent),
        start_unix_nanos: r.u64(80)?,
        start_mono_nanos: r.u64(88)?,
        end_unix_nanos: (end != 0).then_some(end),
        attrs,
        events,
        links,
    })
}

fn decode_attrs(
    r: &Reader,
    attrs_off: usize,
    attr_count: usize,
    items_off: usize,
    item_count: usize,
) -> Result<Vec<KeyValue>, PackedError> {
    let mut attrs = Vec::with_capacity(attr_count.min(1024));
    for i in 0..attr_count {
        let off = attrs_off + i * ATTR_LEN;
        let key = r.string(off)?;
        let value = attr_value(r, off + 8, off + 16, items_off, item_count)?;
        attrs.push(KeyValue::new(key, value));
    }
    Ok(attrs)
}

fn attr_value(
    r: &Reader,
    type_off: usize,
    v: usize,
    items_off: usize,
    item_count: usize,
) -> Result<Value, PackedError> {
    let ty = r.u8(type_off)?;
    let items = || -> Result<std::ops::Range<usize>, PackedError> {
        let (first, count) = (r.u32(v)?, r.u32(v + 4)?);
        range(first, count, item_count, "array items")?;
        Ok(first..first + count)
    };
    let item = |i: usize| items_off + i * ITEM_LEN;
    Ok(match ty {
        TYPE_STR => Value::from(r.string(v)?),
        TYPE_BOOL => Value::Bool(r.u8(v)? != 0),
        TYPE_I64 => Value::I64(i64::from_le_bytes(r.bytes(v)?)),
        TYPE_F64 => Value::F64(f64::from_le_bytes(r.bytes(v)?)),
        TYPE_STR_ARRAY => Value::Array(Array::String(
            items()?
                .map(|i| r.string(item(i)).map(StringValue::from))
                .collect::<Result<_, _>>()?,
        )),
        TYPE_BOOL_ARRAY => Value::Array(Array::Bool(
            items()?
                .map(|i| r.u8(item(i)).map(|b| b != 0))
                .collect::<Result<_, _>>()?,
        )),
        TYPE_I64_ARRAY => Value::Array(Array::I64(
            items()?
                .map(|i| r.bytes(item(i)).map(i64::from_le_bytes))
                .collect::<Result<_, _>>()?,
        )),
        TYPE_F64_ARRAY => Value::Array(Array::F64(
            items()?
                .map(|i| r.bytes(item(i)).map(f64::from_le_bytes))
                .collect::<Result<_, _>>()?,
        )),
        t => return Err(PackedError::InvalidAttrType(t)),
    })
}
