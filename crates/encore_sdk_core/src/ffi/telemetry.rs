//! Host spans: start and end spans the host keeps state for, and span
//! contexts as 25-byte buffers
//! (`trace_id[16] span_id[8] flags[1]`, see [`SpanContextExt::to_bytes`]).
//!
//! A span crosses twice: [`encore_span_start`] assigns its ids and clocks,
//! [`encore_span_end`] takes everything else in one packed buffer (layout in
//! `telemetry::packed`). The runtime keeps no per-span state in between.

use std::ffi::c_char;

use opentelemetry::Context;
use opentelemetry::trace::{Span as _, TraceContextExt, Tracer as _};

use super::abi::*;
use crate::telemetry::context::{CONTEXT_BYTES_LEN, parse_tracestate};
use crate::telemetry::ids::from_unix_nanos;
use crate::telemetry::{Pipeline, Span, SpanContext, SpanContextExt, SpanStart, packed};
use crate::test_data::host_context;

/// The bit of the flags byte of an infra operation's `parent` that says the
/// bytes go on after the 25: with one byte, a length, and that many bytes,
/// the wire form of the Request Context field that holds the id of the test
/// the operation is done for. Under test, a host sets it on the parent of
/// what it does in a context holding that field: the host keeps its fields
/// to itself, so this is how the spans the core records for the operation
/// come to carry the test's id (`encore.test.id`), as the host's own do. The
/// 25 bytes are zero, but for the bit, where the operation has no span. A
/// host must never pass the bit on from a context it was handed.
pub const ENCORE_SPAN_PARENT_TEST: u8 = 0x80;

/// The context infra operations start their spans in: the host's active
/// span context, `parent` (25 bytes or NULL), as their parent, and under
/// test the test the operation is done for, where the host says
/// ([`ENCORE_SPAN_PARENT_TEST`]). Empty without either.
///
/// # Safety
/// `parent` must be NULL or point to 25 readable bytes, followed, where their
/// last has [`ENCORE_SPAN_PARENT_TEST`] set, by a readable length byte and
/// that many readable bytes.
pub(crate) unsafe fn parent_context(parent: *const u8) -> Context {
    if parent.is_null() {
        return Context::new();
    }
    let mut span = [0u8; CONTEXT_BYTES_LEN];
    span.copy_from_slice(std::slice::from_raw_parts(parent, CONTEXT_BYTES_LEN));
    let flags = &mut span[CONTEXT_BYTES_LEN - 1];
    let carries_test = *flags & ENCORE_SPAN_PARENT_TEST != 0;
    *flags &= !ENCORE_SPAN_PARENT_TEST;
    if !carries_test {
        return host_context(&span, &[]);
    }
    let len = *parent.add(CONTEXT_BYTES_LEN) as usize;
    let test = std::slice::from_raw_parts(parent.add(CONTEXT_BYTES_LEN + 1), len);
    host_context(&span, test)
}

/// Start a span.
///
/// `kind` is the packed span kind (INTERNAL=0 SERVER=1 CLIENT=2 PRODUCER=3
/// CONSUMER=4). `parent` is the parent's 25-byte context or NULL for a root;
/// `tracestate` its W3C tracestate or NULL. `start_unix_nanos` is the start
/// time, 0 for now. `(packed, packed_len)` holds the instrumentation scope,
/// start attributes, and links in the packed layout. Of the attributes, all
/// the runtime reads is `encore.endpoint.name` on a span that roots a trace,
/// which picks the trace's sampling rule: a host may leave the rest, and the
/// links, to the span's end, which records them.
///
/// On success writes the span's 25-byte context to `out_ctx`, its tracestate
/// to `*out_tracestate` (owned; release with [`encore_string_free`]) and its
/// clocks to `*out_start_unix` / `*out_start_mono`. End it with
/// [`encore_span_end`], passing them back in the packed buffer.
///
/// # Safety
/// `rt` must be a valid runtime handle. `name` must be a valid C string.
/// `parent` must be NULL or point to 25 readable bytes; `tracestate` NULL or a
/// valid C string. `(packed, packed_len)` must describe a valid byte range.
/// `out_ctx` must point to 25 writable bytes; the other out-parameters must be
/// writable. `out_err` must be NULL or point to a writable `char*`.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn encore_span_start(
    rt: *mut EncoreRuntime,
    name: *const c_char,
    kind: u8,
    parent: *const u8,
    tracestate: *const c_char,
    start_unix_nanos: u64,
    packed: *const u8,
    packed_len: usize,
    out_ctx: *mut u8,
    out_tracestate: *mut *mut c_char,
    out_start_unix: *mut u64,
    out_start_mono: *mut u64,
    out_err: *mut *mut c_char,
) -> EncoreStatus {
    guard(out_err, || {
        let Some(rt) = runtime_ref(rt, out_err) else {
            return ENCORE_ERR;
        };
        let Some(name) = cstr(name, out_err, "span name") else {
            return ENCORE_ERR;
        };
        let Ok(tracestate) = opt_cstr(tracestate, out_err, "tracestate") else {
            return ENCORE_ERR;
        };
        if out_ctx.is_null()
            || out_tracestate.is_null()
            || out_start_unix.is_null()
            || out_start_mono.is_null()
        {
            set_err(
                out_err,
                "encore: span start out-parameters must not be null",
            );
            return ENCORE_ERR;
        }
        let parent =
            (!parent.is_null()).then(|| std::slice::from_raw_parts(parent, CONTEXT_BYTES_LEN));
        match span_start(
            rt.rt().telemetry(),
            name,
            kind,
            parent,
            tracestate,
            start_unix_nanos,
            bytes(packed, packed_len),
        ) {
            Ok(start) => {
                std::ptr::copy_nonoverlapping(
                    start.ctx.to_bytes().as_ptr(),
                    out_ctx,
                    CONTEXT_BYTES_LEN,
                );
                *out_tracestate = owned_cstring(start.ctx.trace_state().header());
                *out_start_unix = start.start_unix_nanos;
                *out_start_mono = start.start_mono_nanos;
                ENCORE_OK
            }
            Err(msg) => {
                set_err(out_err, msg);
                ENCORE_ERR
            }
        }
    })
}

/// End a span started with [`encore_span_start`]. `(packed, len)` is the
/// finished span in the packed layout.
///
/// # Safety
/// `rt` must be a valid runtime handle. `(packed, len)` must describe a valid
/// byte range. `out_err` must be NULL or point to a writable `char*`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_span_end(
    rt: *mut EncoreRuntime,
    packed: *const u8,
    len: usize,
    out_err: *mut *mut c_char,
) -> EncoreStatus {
    guard(out_err, || {
        let Some(rt) = runtime_ref(rt, out_err) else {
            return ENCORE_ERR;
        };
        match span_end(rt.rt().telemetry(), bytes(packed, len)) {
            Ok(()) => ENCORE_OK,
            Err(msg) => {
                set_err(out_err, msg);
                ENCORE_ERR
            }
        }
    })
}

/// The number of telemetry items dropped because a queue was full; 0 for a
/// NULL handle.
///
/// # Safety
/// `rt` must be NULL or a valid runtime handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn encore_telemetry_dropped(rt: *mut EncoreRuntime) -> u64 {
    rt.as_ref().map_or(0, |rt| rt.rt().telemetry().dropped())
}

fn span_start(
    pipeline: &Pipeline,
    name: &str,
    kind: u8,
    parent: Option<&[u8]>,
    tracestate: Option<&str>,
    start_unix_nanos: u64,
    packed: &[u8],
) -> Result<SpanStart, String> {
    let kind =
        packed::kind_from_u8(kind).ok_or_else(|| format!("encore: invalid span kind {kind}"))?;
    let start = packed::decode_start(packed).map_err(|e| format!("encore: {e}"))?;
    let tracer = &pipeline.scoped_tracer(&start.scope_name, &start.scope_version);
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
    let mut builder = tracer
        .span_builder(name.to_owned())
        .with_kind(kind)
        .with_attributes(start.attrs)
        .with_links(start.links);
    if start_unix_nanos != 0 {
        builder = builder.with_start_time(from_unix_nanos(start_unix_nanos));
    }
    Ok(builder.start_with_context(tracer, &parent_cx).into_start())
}

fn span_end(pipeline: &Pipeline, packed: &[u8]) -> Result<(), String> {
    let p = packed::decode_span(packed).map_err(|e| format!("encore: {e}"))?;
    let mut span = Span::resume(
        &pipeline.scoped_tracer(&p.scope_name, &p.scope_version),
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

#[cfg(test)]
mod tests {
    use opentelemetry::KeyValue;
    use opentelemetry::trace::{Link, SpanKind, Status, TraceFlags};

    use super::*;
    use crate::reqctx;
    use crate::telemetry::packed::{PackedSpan, PackedStart};
    use crate::telemetry::propagation::TEST_FIELD;
    use crate::telemetry::testing::{
        encode_packed, encode_packed_start, find_span, parent_id, span_id, str_attr, trace_id,
    };
    use crate::telemetry::{SpanId, TraceId};

    fn start_buf(attrs: Vec<KeyValue>) -> Vec<u8> {
        encode_packed_start(&PackedStart {
            scope_name: "lib".into(),
            scope_version: "1.2.3".into(),
            attrs,
            links: vec![],
        })
    }

    fn parent_bytes() -> [u8; CONTEXT_BYTES_LEN] {
        let mut b = [0u8; CONTEXT_BYTES_LEN];
        b[..16].fill(1);
        b[16..24].fill(2);
        b[24] = 1;
        b
    }

    #[test]
    fn parent_context_decodes_a_valid_context() {
        let bytes = parent_bytes();
        let cx = unsafe { parent_context(bytes.as_ptr()) };
        let ctx = cx.span().span_context().clone();
        assert_eq!(ctx.trace_id(), TraceId::from_bytes([1; 16]));
        assert_eq!(ctx.span_id(), SpanId::from_bytes([2; 8]));
        assert_eq!(ctx.trace_flags(), TraceFlags::SAMPLED);

        let null = unsafe { parent_context(std::ptr::null()) };
        assert!(!null.span().span_context().is_valid());
        let zero = unsafe { parent_context([0u8; CONTEXT_BYTES_LEN].as_ptr()) };
        assert!(!zero.span().span_context().is_valid());
    }

    #[test]
    fn parent_context_takes_the_test_an_operation_is_done_for() {
        let test_of = |cx: &Context| reqctx::Values::of(cx).get(TEST_FIELD).map(str::to_string);
        assert_eq!(
            test_of(&unsafe { parent_context(parent_bytes().as_ptr()) }),
            None
        );

        // The field's wire form, after the span: its flags without the bit.
        let flagged = |span: [u8; CONTEXT_BYTES_LEN], test: &[u8]| {
            let mut bytes = span.to_vec();
            bytes[CONTEXT_BYTES_LEN - 1] |= ENCORE_SPAN_PARENT_TEST;
            bytes.push(test.len() as u8);
            bytes.extend(test);
            bytes
        };
        let cx = unsafe { parent_context(flagged(parent_bytes(), b"InQxIg").as_ptr()) };
        assert_eq!(test_of(&cx).as_deref(), Some("InQxIg"));
        let ctx = cx.span().span_context().clone();
        assert_eq!(ctx.span_id(), SpanId::from_bytes([2; 8]));
        assert_eq!(ctx.trace_flags(), TraceFlags::SAMPLED);

        // An operation with no span is done for the test all the same.
        let cx = unsafe { parent_context(flagged([0; CONTEXT_BYTES_LEN], b"InQxIg").as_ptr()) };
        assert_eq!(test_of(&cx).as_deref(), Some("InQxIg"));
        assert!(!cx.span().span_context().is_valid());

        // What is no wire form is not read at all.
        let cx = unsafe { parent_context(flagged(parent_bytes(), b"not base64url!").as_ptr()) };
        assert_eq!(test_of(&cx), None);
        assert!(!cx.span().span_context().is_valid());
    }

    #[test]
    fn spans_started_under_parent_context_are_its_children() {
        use opentelemetry::trace::{FutureExt as _, Span as _, Tracer as _};

        let (p, exp) = Pipeline::for_test();
        let tracer = p.tracer();
        let cx = unsafe { parent_context(parent_bytes().as_ptr()) };

        let rt = tokio::runtime::Runtime::new().unwrap();
        super::super::abi::block_on(
            rt.handle(),
            async move { tracer.start_with_context("op", &Context::current()).end() }
                .with_context(cx),
        );

        let spans = exp.spans();
        let s = find_span(&spans, "op");
        assert_eq!(parent_id(s), Some(SpanId::from_bytes([2; 8])));
        assert_eq!(trace_id(s), TraceId::from_bytes([1; 16]));
    }

    #[test]
    fn start_and_end_round_trip() {
        let (pipeline, exp) = Pipeline::for_test();
        let parent = parent_bytes();
        let start_packed = start_buf(vec![KeyValue::new("a", "x")]);
        let start = span_start(
            &pipeline,
            "op",
            2,
            Some(&parent),
            Some("k=v"),
            1_700_000_000_000_000_000,
            &start_packed,
        )
        .unwrap();
        assert_eq!(start.ctx.trace_id(), TraceId::from_bytes([1; 16]));
        assert_eq!(start.ctx.trace_state().header(), "k=v");
        assert_eq!(start.start_unix_nanos, 1_700_000_000_000_000_000);

        // Exported once ended.
        assert!(exp.items().is_empty());

        let end = encode_packed(&PackedSpan {
            start: start.clone(),
            scope_name: "lib".into(),
            scope_version: "1.2.3".into(),
            name: "op renamed".into(),
            kind: SpanKind::Client,
            parent_span_id: Some(SpanId::from_bytes([2; 8])),
            attrs: vec![KeyValue::new("b", "y")],
            links: Vec::<Link>::new(),
            events: vec![],
            status: Status::error("boom"),
            end_unix_nanos: Some(1_700_000_000_000_001_000),
        });
        span_end(&pipeline, &end).unwrap();

        let spans = exp.spans();
        let s = find_span(&spans, "op renamed");
        assert_eq!(trace_id(s), start.ctx.trace_id());
        assert_eq!(span_id(s), start.ctx.span_id());
        assert_eq!(parent_id(s), Some(SpanId::from_bytes([2; 8])));
        assert_eq!(str_attr(s, "b"), Some("y"));
        assert_eq!(s.end_time_unix_nano, 1_700_000_000_000_001_000);
        for item in exp.items() {
            let scope = &item.span().unwrap().scope;
            assert_eq!(scope.name(), "lib");
            assert_eq!(scope.version(), Some("1.2.3"));
        }
    }

    #[test]
    fn host_crossings_of_an_unsampled_trace_emit_nothing() {
        let (pipeline, exp) = Pipeline::for_test();
        let mut parent = parent_bytes();
        parent[24] = 0;
        let link = Link::with_context(
            unsafe { parent_context(parent.as_ptr()) }
                .span()
                .span_context()
                .clone(),
        );
        let start_packed = encode_packed_start(&PackedStart {
            scope_name: "lib".into(),
            scope_version: "".into(),
            attrs: vec![KeyValue::new("a", "x")],
            links: vec![link.clone()],
        });
        let start = span_start(&pipeline, "op", 0, Some(&parent), None, 0, &start_packed).unwrap();
        assert_eq!(start.ctx.trace_id(), TraceId::from_bytes([1; 16]));
        assert_ne!(start.ctx.span_id(), SpanId::from_bytes([2; 8]));
        assert_eq!(start.ctx.trace_flags(), TraceFlags::NOT_SAMPLED);

        let end = encode_packed(&PackedSpan {
            start,
            scope_name: "lib".into(),
            scope_version: "".into(),
            name: "op".into(),
            kind: SpanKind::Internal,
            parent_span_id: Some(SpanId::from_bytes([2; 8])),
            attrs: vec![KeyValue::new("b", "y")],
            links: vec![link],
            events: vec![opentelemetry::trace::Event::new(
                "e",
                std::time::SystemTime::now(),
                vec![],
                0,
            )],
            status: Status::error("boom"),
            end_unix_nanos: None,
        });
        span_end(&pipeline, &end).unwrap();
        assert!(exp.items().is_empty(), "{:?}", exp.items());
    }

    #[test]
    fn start_without_parent_is_a_root() {
        let (pipeline, _) = Pipeline::for_test();
        let start = span_start(&pipeline, "root", 0, None, None, 0, &start_buf(vec![])).unwrap();
        assert!(start.ctx.is_valid());
        assert!(start.start_unix_nanos > 0);
    }

    #[test]
    fn a_root_takes_the_rules_of_the_hosted_service() {
        use crate::telemetry::HeadSampler;
        use crate::telemetry::semconv::attr::ENCORE_ENDPOINT_NAME;
        use encore_runtimecfg::sampling::sampling_rule::{Endpoint, Scope};
        use encore_runtimecfg::sampling::{Head, SamplingRule};

        let rule = |ratio, scope| SamplingRule {
            rate: ratio,

            scope: Some(scope),
        };
        let head = Head {
            ratio: None,
            rules: vec![
                rule(0.0, Scope::Service("users".into())),
                rule(
                    1.0,
                    Scope::Endpoint(Endpoint {
                        service: "users".into(),
                        endpoint: "Get".into(),
                    }),
                ),
            ],
        };
        let sampler = HeadSampler::from_proto(&head, |err| panic!("{err}"))
            .unwrap()
            .with_service("users");
        let (pipeline, _) = Pipeline::for_test_with_head_ratio(sampler);
        let sampled = |attrs, parent: Option<&[u8]>| {
            span_start(&pipeline, "op", 0, parent, None, 0, &start_buf(attrs))
                .unwrap()
                .ctx
                .is_sampled()
        };
        assert!(!sampled(vec![], None), "the service's rule");
        assert!(
            sampled(vec![KeyValue::new(ENCORE_ENDPOINT_NAME, "Get")], None),
            "the endpoint's rule"
        );
        assert!(
            sampled(vec![], Some(&parent_bytes())),
            "a child follows its parent"
        );
    }

    #[test]
    fn roots_follow_the_head_ratio() {
        for (ratio, flags) in [(0.0, TraceFlags::NOT_SAMPLED), (1.0, TraceFlags::SAMPLED)] {
            let (pipeline, _) = Pipeline::for_test_with_head_ratio(ratio);
            let start =
                span_start(&pipeline, "root", 0, None, None, 0, &start_buf(vec![])).unwrap();
            assert!(start.ctx.is_valid());
            assert_eq!(start.ctx.trace_flags(), flags, "ratio {ratio}");
        }
    }

    #[test]
    fn rejects_invalid_input() {
        let (pipeline, _) = Pipeline::for_test();
        let packed = start_buf(vec![]);
        assert!(
            span_start(&pipeline, "x", 9, None, None, 0, &packed)
                .unwrap_err()
                .contains("invalid span kind")
        );
        assert!(span_start(&pipeline, "x", 0, None, None, 0, &[1, 2]).is_err());
        assert!(span_end(&pipeline, &[0u8; 4]).is_err());
    }
}
