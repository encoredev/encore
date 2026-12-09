//! The Python bridge to the telemetry pipeline: span start/end from
//! `encore.tracing`, and span contexts as 25-byte buffers (see
//! [`SpanContextExt::to_bytes`]).

use encore_sdk_core::system_test::host_context;
use encore_sdk_core::telemetry::context::{CONTEXT_BYTES_LEN, parse_tracestate};
use encore_sdk_core::telemetry::ids::from_unix_nanos;
use encore_sdk_core::telemetry::opentelemetry::Context;
use encore_sdk_core::telemetry::opentelemetry::trace::{Span as _, TraceContextExt, Tracer as _};
use encore_sdk_core::telemetry::{self, Span, SpanContext, SpanContextExt, Tracer, packed};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::PyBytes;

/// The parent infra operations start their spans with, from what the host
/// hands them: its active span context, 25 bytes, zero without a valid one,
/// and after them, where the host's context holds it, the value of the
/// Request Context field `encore-test` in its wire form.
///
/// The core starts an operation's spans in a context of nothing else, so
/// the field is what puts the test's id on them (`encore.test.id`), which
/// the host's own spans have from the host: the core records the fields of
/// a span's context that the app declares traced, as a test session
/// declares this one. Empty for no buffer, and for one that is neither.
pub fn parent_context(buf: Option<&[u8]>) -> Context {
    let Some(buf) = buf else {
        return Context::new();
    };
    let (span, test) = buf.split_at(buf.len().min(CONTEXT_BYTES_LEN));
    host_context(span, test)
}

/// A started span: 25-byte context, tracestate, start clocks.
type StartResult = ([u8; 25], String, u64, u64);

/// Span lifecycle calls into the telemetry pipeline. Synchronous: no call
/// waits on I/O.
#[pyclass(frozen)]
pub struct Pipeline {
    tracer: Tracer,
}

impl Pipeline {
    pub fn new(pipeline: telemetry::Pipeline) -> Self {
        Self {
            tracer: pipeline.tracer(),
        }
    }

    fn start(
        &self,
        name: String,
        kind: u32,
        parent: Option<&[u8]>,
        tracestate: Option<&str>,
        start_unix_nanos: Option<u64>,
        packed: &[u8],
    ) -> Result<StartResult, String> {
        let kind = u8::try_from(kind)
            .ok()
            .and_then(packed::kind_from_u8)
            .ok_or_else(|| format!("invalid span kind {kind}"))?;
        let start = packed::decode_start(packed).map_err(|e| e.to_string())?;
        let parent_cx = match parent.and_then(SpanContext::from_bytes) {
            Some(ctx) => Context::new().with_remote_span_context(SpanContext::new(
                ctx.trace_id(),
                ctx.span_id(),
                ctx.trace_flags(),
                true,
                tracestate.map(parse_tracestate).unwrap_or_default(),
            )),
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
            builder = builder.with_start_time(from_unix_nanos(t));
        }
        let res = builder.start_with_context(&tracer, &parent_cx).into_start();
        Ok((
            res.ctx.to_bytes(),
            res.ctx.trace_state().header(),
            res.start_unix_nanos,
            res.start_mono_nanos,
        ))
    }

    fn end(&self, packed: &[u8]) -> Result<(), String> {
        let p = packed::decode_span(packed).map_err(|e| e.to_string())?;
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
}

#[pymethods]
impl Pipeline {
    /// Starts a span. `parent`: 25-byte context, with `tracestate`.
    /// `packed`: start scope, attributes, and links in the packed layout.
    /// Returns the span's 25-byte context, tracestate, and start clocks
    /// (unix, monotonic nanoseconds).
    #[pyo3(signature = (name, kind, parent, tracestate, start_unix_nanos, packed) -> "tuple[bytes, str, int, int]")]
    #[allow(clippy::too_many_arguments)]
    fn start_span<'py>(
        &self,
        py: Python<'py>,
        name: String,
        kind: u32,
        parent: Option<&[u8]>,
        tracestate: Option<&str>,
        start_unix_nanos: Option<u64>,
        packed: &[u8],
    ) -> PyResult<(Bound<'py, PyBytes>, String, u64, u64)> {
        let (ctx, tracestate, unix, mono) = self
            .start(name, kind, parent, tracestate, start_unix_nanos, packed)
            .map_err(PyValueError::new_err)?;
        Ok((PyBytes::new(py, &ctx), tracestate, unix, mono))
    }

    /// Ends a span. `packed`: the finished span in the packed layout.
    #[pyo3(signature = (packed) -> "None")]
    fn end_span(&self, packed: &[u8]) -> PyResult<()> {
        self.end(packed).map_err(PyValueError::new_err)
    }

    /// The number of telemetry items dropped because the queue was full.
    #[pyo3(signature = () -> "int")]
    fn dropped(&self) -> u64 {
        self.tracer.pipeline().dropped()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use encore_sdk_core::reqctx;
    use encore_sdk_core::system_test::TEST_FIELD;
    use encore_sdk_core::telemetry::opentelemetry::KeyValue;
    use encore_sdk_core::telemetry::opentelemetry::trace::{SpanKind, Status};
    use encore_sdk_core::telemetry::packed::{PackedSpan, PackedStart};
    use encore_sdk_core::telemetry::testing::{
        encode_packed, encode_packed_start, i64_attr, parent_id, span_id, str_attr, trace_id,
    };
    use encore_sdk_core::telemetry::{SpanId, TraceFlags, TraceId, TraceState};

    fn start_buf(attrs: Vec<KeyValue>) -> Vec<u8> {
        encode_packed_start(&PackedStart {
            scope_name: "lib".into(),
            scope_version: "1.2.3".into(),
            attrs,
            links: vec![],
        })
    }

    fn ctx_bytes(trace: u8, span: u8) -> Vec<u8> {
        let mut b = vec![trace; 16];
        b.extend([span; 8]);
        b.push(1);
        b
    }

    #[test]
    fn parent_context_decodes_a_valid_context() {
        let bytes = ctx_bytes(1, 2);
        let cx = parent_context(Some(&bytes));
        let ctx = cx.span().span_context().clone();
        assert_eq!(ctx.trace_id(), TraceId::from_bytes([1; 16]));
        assert_eq!(ctx.span_id(), SpanId::from_bytes([2; 8]));
        assert_eq!(ctx.trace_flags(), TraceFlags::SAMPLED);

        let invalid = |cx: Context| !cx.span().span_context().is_valid();
        assert!(invalid(parent_context(None)));
        assert!(invalid(parent_context(Some(&bytes[..24]))));
        assert!(invalid(parent_context(Some(&[1u8; 26]))));
        assert!(invalid(parent_context(Some(&[0u8; 25]))));
    }

    #[test]
    fn parent_context_holds_the_test_the_host_s_context_does() {
        let field = |cx: &Context| reqctx::Values::of(cx).get(TEST_FIELD).map(str::to_owned);
        let mut bytes = ctx_bytes(1, 2);
        assert_eq!(field(&parent_context(Some(&bytes))), None);

        bytes.extend(b"ImFiYyI");
        let cx = parent_context(Some(&bytes));
        assert_eq!(field(&cx).as_deref(), Some("ImFiYyI"));
        assert_eq!(
            cx.span().span_context().span_id(),
            SpanId::from_bytes([2; 8])
        );

        // Without a span, as where the host records none.
        let mut bytes = vec![0u8; 25];
        bytes.extend(b"ImFiYyI");
        let cx = parent_context(Some(&bytes));
        assert_eq!(field(&cx).as_deref(), Some("ImFiYyI"));
        assert!(!cx.span().span_context().is_valid());
    }

    #[test]
    fn spans_started_under_parent_context_are_its_children() {
        use encore_sdk_core::telemetry::opentelemetry::trace::FutureExt as _;
        use encore_sdk_core::telemetry::testing::find_span;

        let (p, exp) = telemetry::Pipeline::for_test();
        let tracer = p.tracer();
        let parent = parent_context(Some(&ctx_bytes(1, 2)));

        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(
            rt.spawn(
                async move { tracer.start_with_context("op", &Context::current()).end() }
                    .with_context(parent),
            ),
        )
        .unwrap();

        let spans = exp.spans();
        let s = find_span(&spans, "op");
        assert_eq!(parent_id(s), Some(SpanId::from_bytes([2; 8])));
        assert_eq!(trace_id(s), TraceId::from_bytes([1; 16]));
    }

    #[test]
    fn starts_and_ends_a_span_under_a_remote_parent() {
        let (p, exp) = telemetry::Pipeline::for_test();
        let pipeline = Pipeline::new(p);
        let parent = ctx_bytes(3, 4);
        let start = start_buf(vec![KeyValue::new("a", "x")]);
        let (ctx, tracestate, unix, mono) = pipeline
            .start(
                "op".into(),
                2,
                Some(&parent),
                Some("k=v"),
                Some(1_700_000_000_000_000_000),
                &start,
            )
            .unwrap();
        let sc = SpanContext::from_bytes(&ctx).unwrap();
        assert_eq!(sc.trace_id(), TraceId::from_bytes([3; 16]));
        assert_ne!(sc.span_id(), SpanId::from_bytes([4; 8]));
        assert_eq!(tracestate, "k=v");
        assert_eq!(unix, 1_700_000_000_000_000_000);
        assert!(exp.spans().is_empty());

        let end = encode_packed(&PackedSpan {
            start: telemetry::SpanStart {
                ctx: SpanContext::new(
                    sc.trace_id(),
                    sc.span_id(),
                    sc.trace_flags(),
                    false,
                    TraceState::from_key_value([("k", "v")]).unwrap(),
                ),
                start_unix_nanos: unix,
                start_mono_nanos: mono,
            },
            scope_name: "lib".into(),
            scope_version: "1.2.3".into(),
            name: "op renamed".into(),
            kind: SpanKind::Client,
            parent_span_id: Some(SpanId::from_bytes([4; 8])),
            attrs: vec![KeyValue::new("a", "x"), KeyValue::new("n", 7)],
            links: vec![],
            events: vec![],
            status: Status::error("boom"),
            end_unix_nanos: Some(unix + 1_000),
        });
        pipeline.end(&end).unwrap();

        let spans = exp.spans();
        assert_eq!(spans.len(), 1);
        let s = &spans[0];
        assert_eq!(s.name, "op renamed");
        assert_eq!(trace_id(s), sc.trace_id());
        assert_eq!(span_id(s), sc.span_id());
        assert_eq!(parent_id(s), Some(SpanId::from_bytes([4; 8])));
        assert_eq!(str_attr(s, "a"), Some("x"));
        assert_eq!(i64_attr(s, "n"), Some(7));
        assert_eq!(s.end_time_unix_nano - s.start_time_unix_nano, 1_000);
        for item in exp.items() {
            let scope = &item.span().unwrap().scope;
            assert_eq!(scope.name(), "lib");
            assert_eq!(scope.version(), Some("1.2.3"));
        }
    }

    #[test]
    fn starts_a_root_without_a_valid_parent() {
        let (p, _exp) = telemetry::Pipeline::for_test();
        let pipeline = Pipeline::new(p);
        let start = start_buf(vec![]);
        let (ctx, ..) = pipeline
            .start("op".into(), 0, Some(&[0u8; 25]), None, None, &start)
            .unwrap();
        assert!(SpanContext::from_bytes(&ctx).is_some());
    }

    #[test]
    fn roots_follow_the_head_ratio() {
        for (ratio, sampled) in [(0.0, false), (1.0, true)] {
            let (p, _) = telemetry::Pipeline::for_test_with_head_ratio(ratio);
            let pipeline = Pipeline::new(p);
            let (ctx, ..) = pipeline
                .start("op".into(), 0, None, None, None, &start_buf(vec![]))
                .unwrap();
            let ctx = SpanContext::from_bytes(&ctx).unwrap();
            assert_eq!(ctx.is_sampled(), sampled, "ratio {ratio}");
        }
    }

    #[test]
    fn rejects_bad_input() {
        let (p, _exp) = telemetry::Pipeline::for_test();
        let pipeline = Pipeline::new(p);
        let start = start_buf(vec![]);
        assert!(
            pipeline
                .start("op".into(), 9, None, None, None, &start)
                .is_err()
        );
        assert!(
            pipeline
                .start("op".into(), 0, None, None, None, &[1, 2])
                .is_err()
        );
        assert!(pipeline.end(&[1, 2]).is_err());
    }
}
