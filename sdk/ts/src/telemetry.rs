//! The JS bridge to the telemetry pipeline: span start/end from
//! `infra/internal/otel`, and span contexts as 25-byte buffers (see
//! [`SpanContextExt::to_bytes`]).

use encore_sdk_core::system_test::host_context;
use encore_sdk_core::telemetry::context::{CONTEXT_BYTES_LEN, parse_tracestate};
use encore_sdk_core::telemetry::ids::from_unix_nanos;
use encore_sdk_core::telemetry::opentelemetry::Context;
use encore_sdk_core::telemetry::opentelemetry::trace::{Span as _, TraceContextExt, Tracer as _};
use encore_sdk_core::telemetry::{self, Span, SpanContext, SpanContextExt, Tracer, packed};
use napi::bindgen_prelude::{BigInt, Buffer};
use napi_derive::napi;

/// The context infra operations start their spans in: the host's active
/// span context, 25 bytes, as their parent. Empty without a valid context.
///
/// Under test the bytes may go on, with the wire form of the Request Context
/// field that holds the id of the test the call is made for: the host keeps
/// its fields to itself, so this is how the spans the core records for the
/// call come to carry the test's id, as the host's own do. The 25 bytes
/// before it are zero where the call has no span.
pub fn parent_context(buf: Option<impl AsRef<[u8]>>) -> Context {
    let Some(buf) = buf else {
        return Context::new();
    };
    let buf = buf.as_ref();
    let (span, test) = buf.split_at(buf.len().min(CONTEXT_BYTES_LEN));
    host_context(span, test)
}

#[napi(object)]
pub struct SpanStartResult {
    /// The span's 25-byte context.
    pub ctx: Buffer,
    pub tracestate: String,
    pub start_unix_nanos: BigInt,
    pub start_mono_nanos: BigInt,
}

/// Span lifecycle calls into the telemetry pipeline.
#[napi]
pub struct Pipeline {
    tracer: Tracer,
}

impl Pipeline {
    pub fn new(pipeline: telemetry::Pipeline) -> Self {
        Self {
            tracer: pipeline.tracer(),
        }
    }
}

#[napi]
impl Pipeline {
    /// Starts a span. `parent`: 25-byte context, with `tracestate`.
    /// `packed`: start scope, attributes, and links in the packed layout.
    #[napi]
    pub fn start_span(
        &self,
        name: String,
        kind: u32,
        parent: Option<Buffer>,
        tracestate: Option<String>,
        start_unix_nanos: Option<BigInt>,
        packed: Buffer,
    ) -> napi::Result<SpanStartResult> {
        let kind = u8::try_from(kind)
            .ok()
            .and_then(packed::kind_from_u8)
            .ok_or_else(|| invalid_arg(format!("invalid span kind {kind}")))?;
        let start = packed::decode_start(&packed).map_err(|e| invalid_arg(e.to_string()))?;
        let parent_cx = match parent.as_deref().and_then(SpanContext::from_bytes) {
            Some(ctx) => {
                let tracestate = tracestate.as_deref().map(parse_tracestate);
                Context::new().with_remote_span_context(SpanContext::new(
                    ctx.trace_id(),
                    ctx.span_id(),
                    ctx.trace_flags(),
                    true,
                    tracestate.unwrap_or_default(),
                ))
            }
            None => Context::new(),
        };
        let tracer = self
            .tracer
            .pipeline()
            .scoped_tracer(&start.scope_name, &start.scope_version);
        let mut builder = tracer
            .span_builder(name)
            .with_kind(kind)
            .with_attributes(start.attrs)
            .with_links(start.links);
        if let Some(t) = start_unix_nanos {
            builder = builder.with_start_time(from_unix_nanos(t.get_u64().1));
        }
        let res = builder.start_with_context(&tracer, &parent_cx).into_start();
        Ok(SpanStartResult {
            ctx: res.ctx.to_bytes().to_vec().into(),
            tracestate: res.ctx.trace_state().header(),
            start_unix_nanos: BigInt::from(res.start_unix_nanos),
            start_mono_nanos: BigInt::from(res.start_mono_nanos),
        })
    }

    /// Ends a span. `packed`: the finished span in the packed layout.
    #[napi]
    pub fn end_span(&self, packed: Buffer) -> napi::Result<()> {
        let p = packed::decode_span(&packed).map_err(|e| invalid_arg(e.to_string()))?;
        let mut span = Span::resume(
            &self
                .tracer
                .pipeline()
                .scoped_tracer(&p.scope_name, &p.scope_version),
            p.start,
            p.name,
            p.kind,
            p.parent_span_id,
            p.attrs,
            p.links,
            p.events,
            p.status,
        );
        match p.end_unix_nanos {
            Some(t) => span.end_with_timestamp(from_unix_nanos(t)),
            None => span.end(),
        }
        Ok(())
    }

    /// The number of telemetry items dropped because the queue was full.
    #[napi]
    pub fn dropped(&self) -> BigInt {
        BigInt::from(self.tracer.pipeline().dropped())
    }
}

fn invalid_arg(msg: String) -> napi::Error {
    napi::Error::new(napi::Status::InvalidArg, msg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use encore_sdk_core::reqctx;
    use encore_sdk_core::system_test::TEST_FIELD;
    use encore_sdk_core::telemetry::ids::{parse_span_id, parse_trace_id};
    use encore_sdk_core::telemetry::opentelemetry::trace::{SpanKind, Status};
    use encore_sdk_core::telemetry::opentelemetry::{Array, KeyValue, StringValue, Value};
    use encore_sdk_core::telemetry::packed::PackedStart;
    use encore_sdk_core::telemetry::testing::encode_packed_start;
    use encore_sdk_core::telemetry::{SpanId, TraceFlags, TraceId};

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    fn attr_map(attrs: &[KeyValue]) -> Vec<(&str, &Value)> {
        attrs.iter().map(|a| (a.key.as_str(), &a.value)).collect()
    }

    #[test]
    fn parent_context_decodes_a_valid_context() {
        let mut bytes = vec![1u8; 16];
        bytes.extend([2u8; 8]);
        bytes.push(1);
        let cx = parent_context(Some(&bytes));
        let ctx = cx.span().span_context().clone();
        assert_eq!(ctx.trace_id(), TraceId::from_bytes([1; 16]));
        assert_eq!(ctx.span_id(), SpanId::from_bytes([2; 8]));
        assert_eq!(ctx.trace_flags(), TraceFlags::SAMPLED);

        let invalid = |cx: Context| !cx.span().span_context().is_valid();
        assert!(invalid(parent_context(None::<&[u8]>)));
        assert!(invalid(parent_context(Some(&bytes[..24]))));
        assert!(invalid(parent_context(Some([1u8; 26]))));
        assert!(invalid(parent_context(Some([0u8; 25]))));
    }

    #[test]
    fn parent_context_takes_the_test_a_call_is_made_for() {
        let test_of = |cx: &Context| reqctx::Values::of(cx).get(TEST_FIELD).map(str::to_string);
        let mut bytes = vec![1u8; 16];
        bytes.extend([2u8; 8]);
        bytes.push(1);
        assert_eq!(test_of(&parent_context(Some(&bytes))), None);

        // The field's wire form, after the span.
        bytes.extend(b"InQxIg");
        let cx = parent_context(Some(&bytes));
        assert_eq!(test_of(&cx).as_deref(), Some("InQxIg"));
        assert_eq!(
            cx.span().span_context().span_id(),
            SpanId::from_bytes([2; 8])
        );

        // A call with no span has the test all the same.
        let mut spanless = vec![0u8; 25];
        spanless.extend(b"InQxIg");
        let cx = parent_context(Some(&spanless));
        assert_eq!(test_of(&cx).as_deref(), Some("InQxIg"));
        assert!(!cx.span().span_context().is_valid());

        // What is no wire form is no context at all.
        let mut wrong = bytes[..25].to_vec();
        wrong.extend(b"not base64url!");
        let cx = parent_context(Some(&wrong));
        assert_eq!(test_of(&cx), None);
        assert!(!cx.span().span_context().is_valid());
    }

    #[test]
    fn spans_started_under_parent_context_are_its_children() {
        use encore_sdk_core::telemetry::opentelemetry::trace::FutureExt as _;
        use encore_sdk_core::telemetry::testing::{find_span, parent_id, trace_id};

        let (p, exp) = telemetry::Pipeline::for_test();
        let tracer = p.tracer();
        let mut bytes = vec![1u8; 16];
        bytes.extend([2u8; 8]);
        bytes.push(1);

        futures::executor::block_on(
            async { tracer.start_with_context("op", &Context::current()).end() }
                .with_context(parent_context(Some(&bytes))),
        );

        let spans = exp.spans();
        let s = find_span(&spans, "op");
        assert_eq!(parent_id(s), Some(SpanId::from_bytes([2; 8])));
        assert_eq!(trace_id(s), TraceId::from_bytes([1; 16]));
    }

    #[test]
    fn roots_follow_the_head_ratio() {
        for (ratio, sampled) in [(0.0, false), (1.0, true)] {
            let (p, _) = telemetry::Pipeline::for_test_with_head_ratio(ratio);
            let start = encode_packed_start(&PackedStart {
                scope_name: "lib".into(),
                scope_version: "".into(),
                attrs: vec![],
                links: vec![],
            });
            let res = Pipeline::new(p)
                .start_span("op".into(), 0, None, None, None, start.into())
                .unwrap();
            let ctx = SpanContext::from_bytes(&res.ctx).unwrap();
            assert_eq!(ctx.is_sampled(), sampled, "ratio {ratio}");
        }
    }

    #[test]
    fn decodes_the_golden_buffer() {
        let buf = unhex(
            include_str!("../../../crates/encore_telemetry/src/testdata/golden.hex").trim_end(),
        );
        let span = packed::decode_span(&buf).unwrap();
        let start = &span.start;

        assert_eq!(
            start.ctx.trace_id(),
            parse_trace_id("0102030405060708090a0b0c0d0e0f10").unwrap()
        );
        assert_eq!(
            start.ctx.span_id(),
            parse_span_id("0a0b0c0d0e0f1011").unwrap()
        );
        assert_eq!(start.ctx.trace_flags(), TraceFlags::SAMPLED);
        assert_eq!(start.ctx.trace_state().header(), "vendor=k:v,other=x");
        assert_eq!(start.start_unix_nanos, 1_700_000_000_000_000_000);
        assert_eq!(start.start_mono_nanos, 42);

        assert_eq!(span.scope_name, "svc");
        assert_eq!(span.scope_version, "1.2.3");
        assert_eq!(span.name, "svc.Op");
        assert_eq!(span.kind, SpanKind::Client);
        assert_eq!(span.status, Status::error("boom"));
        assert_eq!(
            span.parent_span_id,
            Some(parse_span_id("1112131415161718").unwrap())
        );
        assert_eq!(span.end_unix_nanos, Some(1_700_000_000_000_001_000));

        let strs = |v: &[&'static str]| {
            Value::Array(Array::String(
                v.iter().map(|s| StringValue::from(*s)).collect(),
            ))
        };
        assert_eq!(
            attr_map(&span.attrs),
            vec![
                ("s", &Value::from("héllo")),
                ("b", &Value::Bool(true)),
                ("i", &Value::I64(-7)),
                ("f", &Value::F64(1.5)),
                ("big", &Value::I64(9007199254740993)),
                ("sa", &strs(&["x", "y"])),
                ("ba", &Value::Array(vec![true, false].into())),
                ("ia", &Value::Array(vec![1i64, -2, 3].into())),
                ("fa", &Value::Array(vec![1.5f64, 2.0].into())),
            ]
        );

        assert_eq!(span.events.len(), 2);
        assert_eq!(span.events[0].name, "exception");
        assert_eq!(
            span.events[0].timestamp,
            from_unix_nanos(1_700_000_000_000_000_500)
        );
        assert_eq!(
            attr_map(&span.events[0].attributes),
            vec![("exception.message", &Value::from("boom"))]
        );
        assert_eq!(span.events[1].name, "retry");
        assert_eq!(
            span.events[1].timestamp,
            from_unix_nanos(1_700_000_000_000_000_700)
        );
        assert!(span.events[1].attributes.is_empty());

        assert_eq!(span.links.len(), 1);
        let link = &span.links[0].span_context;
        assert_eq!(
            link.trace_id(),
            parse_trace_id("3132333435363738393a3b3c3d3e3f40").unwrap()
        );
        assert_eq!(link.span_id(), parse_span_id("4142434445464748").unwrap());
        assert_eq!(link.trace_flags(), TraceFlags::SAMPLED);
        assert_eq!(link.trace_state().header(), "k=v");
        assert_eq!(
            attr_map(&span.links[0].attributes),
            vec![("l", &Value::I64(3))]
        );
    }
}
