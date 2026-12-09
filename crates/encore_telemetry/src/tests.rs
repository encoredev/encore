use std::sync::Arc;

use crate::otlp::common::v1::any_value::Value;
use opentelemetry::trace::{
    Event, Link, Span as _, SpanKind, Status, TraceContextExt, Tracer as _, TracerProvider,
};
use opentelemetry::{Context, KeyValue};

use super::context::parse_tracestate;
use super::encode::SpanData;
use super::ids::{from_unix_nanos, parse_span_id, parse_trace_id, random_span_id, random_trace_id};
use super::limits::truncate_str;
use super::packed::{self, HEADER_LEN, PackedSpan, PackedStart};
use super::testing::{self, encode_packed, encode_packed_start};
use super::*;

fn ctx(tracestate: &str) -> SpanContext {
    SpanContext::new(
        random_trace_id(),
        random_span_id(),
        TraceFlags::SAMPLED,
        false,
        parse_tracestate(tracestate),
    )
}

fn child_of(ctx: &SpanContext) -> Context {
    Context::new().with_remote_span_context(ctx.clone())
}

#[test]
fn generated_ids_are_nonzero_and_roundtrip_hex() {
    for _ in 0..1000 {
        let t = random_trace_id();
        let s = random_span_id();
        assert!(t != TraceId::INVALID && s != SpanId::INVALID);
        assert_eq!(parse_trace_id(&t.to_string()), Ok(t));
        assert_eq!(parse_span_id(&s.to_string()), Ok(s));
    }
    assert!(parse_trace_id("xyz").is_err());
    assert!(parse_span_id("00zz000000000001").is_err());
    assert!(parse_span_id("b7ad6b716920333").is_err());
}

#[test]
fn traceparent_roundtrip() {
    let tp = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
    let c = SpanContext::parse_traceparent(tp, Some("vendor=x, foo=bar")).unwrap();
    assert_eq!(c.trace_id().to_string(), "0af7651916cd43dd8448eb211c80319c");
    assert_eq!(c.span_id().to_string(), "b7ad6b7169203331");
    assert_eq!(c.trace_flags(), TraceFlags::SAMPLED);
    assert_eq!(c.trace_state().header(), "vendor=x,foo=bar");
    assert!(c.is_remote());
    assert_eq!(c.to_traceparent(), tp);

    let unsampled = SpanContext::parse_traceparent(
        "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-00",
        None,
    )
    .unwrap();
    assert_eq!(unsampled.trace_flags(), TraceFlags::NOT_SAMPLED);

    // Future versions parse by their version-00 prefix.
    let future = SpanContext::parse_traceparent(
        "cc-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01-what-the-future",
        None,
    )
    .unwrap();
    assert_eq!(future.span_id(), c.span_id());

    let bytes = c.to_bytes();
    assert_eq!(&bytes[..16], &c.trace_id().to_bytes());
    assert_eq!(&bytes[16..24], &c.span_id().to_bytes());
    let back = SpanContext::from_bytes(&bytes).unwrap();
    assert_eq!(
        (back.trace_id(), back.span_id(), back.trace_flags()),
        (c.trace_id(), c.span_id(), TraceFlags::SAMPLED)
    );
    assert!(SpanContext::from_bytes(&bytes[..24]).is_none());
    assert!(SpanContext::from_bytes(&[0u8; 25]).is_none());
}

#[test]
fn tracestate_parsing() {
    assert_eq!(parse_tracestate("").header(), "");
    assert_eq!(parse_tracestate(" a=1 ,, b=2").header(), "a=1,b=2");
    // Invalid values are discarded.
    assert_eq!(parse_tracestate("a=1,nokey").header(), "");
    assert_eq!(parse_tracestate("A=1").header(), "");
}

#[test]
fn traceparent_rejects_malformed() {
    for tp in [
        "",
        "garbage",
        "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331",
        "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01-extra",
        "cc-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01x",
        "ff-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
        "00-00000000000000000000000000000000-b7ad6b7169203331-01",
        "00-0af7651916cd43dd8448eb211c80319c-0000000000000000-01",
        "00-0AF7651916CD43DD8448EB211C80319C-b7ad6b7169203331-01",
        "00-0af7651916cd43dd8448eb211c80319-b7ad6b7169203331-01",
        "00-0af7651916cd43dd8448eb211c80319c-b7ad6b716920333-01",
        "00_0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
        "00-0af7651916cd43dd8448eb211c80319g-b7ad6b7169203331-01",
    ] {
        assert!(
            SpanContext::parse_traceparent(tp, None).is_none(),
            "accepted {tp:?}"
        );
    }
}

#[test]
fn parents() {
    let (p, exp) = Pipeline::for_test();
    let t = p.tracer();

    let root = t.start_with_context("root", &Context::new());
    let root_ctx = root.span_context().clone();
    assert!(root_ctx.is_valid());
    assert_eq!(root_ctx.trace_flags(), TraceFlags::SAMPLED);
    assert_eq!(root_ctx.trace_state().header(), "");
    assert_eq!(root.parent_span_id(), None);

    let mut remote_parent = ctx("vendor=k:v");
    remote_parent = SpanContext::new(
        remote_parent.trace_id(),
        remote_parent.span_id(),
        TraceFlags::NOT_SAMPLED,
        true,
        remote_parent.trace_state().clone(),
    );
    let remote = t.start_with_context("remote", &child_of(&remote_parent));
    assert_eq!(remote.span_context().trace_id(), remote_parent.trace_id());
    assert_ne!(remote.span_context().span_id(), remote_parent.span_id());
    assert_eq!(remote.parent_span_id(), Some(remote_parent.span_id()));
    assert_eq!(remote.span_context().trace_state().header(), "vendor=k:v");
    // Parent-based: an unsampled parent's child is not recorded.
    assert_eq!(remote.span_context().trace_flags(), TraceFlags::NOT_SAMPLED);
    assert!(!remote.is_recording());

    // A local parent: the active span of the context.
    let local = t.start_with_context("local", &Context::new().with_span(root));
    assert_eq!(local.span_context().trace_id(), root_ctx.trace_id());
    assert_eq!(local.parent_span_id(), Some(root_ctx.span_id()));

    // An invalid parent starts a new trace.
    let orphan = t.start_with_context("o", &child_of(&SpanContext::NONE));
    assert!(orphan.span_context().is_valid());
    assert_eq!(orphan.parent_span_id(), None);

    drop((remote, local));
    let spans = exp.spans();
    assert!(!spans.iter().any(|s| s.name == "remote"));
    assert_eq!(testing::parent_id(testing::find_span(&spans, "root")), None);
    assert_eq!(
        testing::parent_id(testing::find_span(&spans, "local")),
        Some(root_ctx.span_id())
    );
}

#[test]
fn builder_start_time() {
    let (p, exp) = Pipeline::for_test();
    let t = p.tracer();
    let start = from_unix_nanos(1_700_000_000_000_000_000);
    let mut span = t
        .span_builder("s")
        .with_start_time(start)
        .start_with_context(&t, &Context::new());
    assert_eq!(span.start().start_unix_nanos, 1_700_000_000_000_000_000);
    span.end();
    let done = &exp.spans()[0];
    assert_eq!(done.start_time_unix_nano, 1_700_000_000_000_000_000);
    // Back-dated: the duration covers the time since that start.
    assert!(done.end_time_unix_nano > done.start_time_unix_nano);
}

#[test]
fn limits_truncate_on_char_boundaries() {
    assert_eq!(truncate_str("héllo", 2), "h");
    assert_eq!(truncate_str("héllo", 3), "hé");
    assert_eq!(truncate_str("abc", 10), "abc");
    assert_eq!(truncate_str("日本語", 4), "日");

    let limits = Limits {
        max_attrs: 2,
        max_attr_value_len: 4,
        max_events: 1,
        max_links: 1,
    };
    let data = SpanData {
        name: "n".into(),
        kind: None,
        attrs: vec![
            KeyValue::new("s", "日本語"),
            KeyValue::new(
                "a",
                opentelemetry::Value::Array(vec![opentelemetry::StringValue::from("aéé")].into()),
            ),
            KeyValue::new("dropped", true),
        ],
        events: vec![
            Event::new("e", from_unix_nanos(1), vec![], 0),
            Event::new("dropped", from_unix_nanos(2), vec![], 0),
        ],
        links: vec![Link::new(ctx(""), vec![], 0), Link::new(ctx(""), vec![], 0)],
        status: Status::error("ééé"),
    };
    let span = encode::finished_span(&ctx(""), None, 1, 2, data, &limits);
    let attrs = testing::attrs(&span);
    assert_eq!(attrs["s"], Value::StringValue("日".into()));
    let Value::ArrayValue(arr) = &attrs["a"] else {
        panic!("not an array");
    };
    assert_eq!(arr.values[0].value, Some(Value::StringValue("aé".into())));
    assert_eq!(
        (span.attributes.len(), span.dropped_attributes_count),
        (2, 1)
    );
    assert_eq!((span.events.len(), span.dropped_events_count), (1, 1));
    assert_eq!((span.links.len(), span.dropped_links_count), (1, 1));
    assert_eq!(span.status.unwrap().message, "éé");
}

#[test]
fn only_the_finished_span_is_exported() {
    let (p, exp) = Pipeline::for_test();
    let t = p.tracer();
    let mut span = t
        .span_builder("op")
        .with_kind(SpanKind::Client)
        .with_attributes([KeyValue::new("k", "v")])
        .start_with_context(&t, &Context::new());
    let start = span.start().clone();
    assert!(exp.items().is_empty());

    span.set_attribute(KeyValue::new("k", "w"));
    span.set_status(result_status(&Err::<(), _>("boom")));
    span.set_status(Status::Unset);
    span.end();
    span.end();
    drop(span);
    let items = exp.drain();
    let [Item::Span(done)] = items.as_slice() else {
        panic!("unexpected items {items:?}");
    };
    let done = &done.span;
    assert_eq!(testing::span_id(done), start.ctx.span_id());
    assert_eq!(testing::str_attr(done, "k"), Some("w"));
    assert_eq!(done.attributes.len(), 1);
    assert_eq!(done.start_time_unix_nano, start.start_unix_nanos);
    assert!(done.end_time_unix_nano >= done.start_time_unix_nano);
    assert_eq!(done.status.as_ref().unwrap().message, "boom");
    assert_eq!(done.status.as_ref().unwrap().code, 2);
}

#[test]
fn drop_ends_and_into_start_does_not() {
    let (p, exp) = Pipeline::for_test();
    let t = p.tracer();
    drop(t.start_with_context("dropped", &Context::new()));
    assert_eq!(exp.spans().len(), 1);

    let span = t.start_with_context("handed", &Context::new());
    let start = span.into_start();
    assert_eq!(exp.spans().len(), 1);

    let mut resumed = Span::resume(
        &t,
        start.clone(),
        "renamed",
        SpanKind::Server,
        None,
        vec![KeyValue::new("a", 1i64)],
        vec![],
        vec![],
        Status::Ok,
    );
    resumed.end_with_timestamp(from_unix_nanos(start.start_unix_nanos + 5));
    let spans = exp.spans();
    let s = testing::find_span(&spans, "renamed");
    assert_eq!(testing::span_id(s), start.ctx.span_id());
    assert_eq!(s.end_time_unix_nano, start.start_unix_nanos + 5);
    assert_eq!(s.status.as_ref().unwrap().code, 1);
}

#[test]
fn scopes_group_the_export() {
    let (p, exp) = Pipeline::for_test();
    p.tracer().start_with_context("a", &Context::new()).end();
    TracerProvider::tracer(&p, "lib")
        .start_with_context("b", &Context::new())
        .end();
    p.tracer().start_with_context("c", &Context::new()).end();
    let req = encode::export_request(p.resource(), exp.drain());
    let scopes = &req.resource_spans[0].scope_spans;
    assert_eq!(scopes.len(), 2);
    let encore = scopes[0].scope.as_ref().unwrap();
    assert_eq!(encore.name, "encore.sdk");
    assert_eq!(encore.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(scopes[0].spans.len(), 2);
    assert_eq!(scopes[1].scope.as_ref().unwrap().name, "lib");
    assert_eq!(scopes[1].spans.len(), 1);
}

#[test]
fn noop_assigns_ids_and_records_nothing() {
    let p = Pipeline::noop();
    let t = p.tracer();
    let root = t.start_with_context("r", &Context::new());
    assert!(root.span_context().is_valid());
    let child = t.start_with_context("c", &child_of(root.span_context()));
    assert_eq!(
        child.span_context().trace_id(),
        root.span_context().trace_id()
    );
}

#[test]
fn unexported_decides_sampling_and_records_nothing() {
    for (ratio, sampled) in [(0.0, false), (1.0, true)] {
        let p = Pipeline::unexported(ratio);
        let root = p.tracer().start_with_context("r", &Context::new());
        assert!(root.span_context().is_valid());
        assert_eq!(root.span_context().is_sampled(), sampled);
        let child = p
            .tracer()
            .start_with_context("c", &child_of(root.span_context()));
        assert_eq!(
            child.span_context().trace_id(),
            root.span_context().trace_id()
        );
        assert_eq!(child.span_context().is_sampled(), sampled);
    }
}

#[tokio::test]
async fn every_exporter_is_sent_spans_and_payload_events() {
    let exp = Arc::new(CollectingExporter::default());
    let p = Pipeline::start(
        Resource::default(),
        exp.clone(),
        &tokio::runtime::Handle::current(),
        Limits::default(),
        1.0,
        BatchConfig::default(),
        BatchConfig::default(),
    );
    assert!(p.exports_payloads());
    let span = p.tracer().start_with_context("s", &Context::new());
    p.emit_payload_event(LogRecord {
        trace_context: Some(TraceContext {
            trace_id: span.span_context().trace_id(),
            span_id: span.span_context().span_id(),
            trace_flags: None,
        }),
        ..Default::default()
    });
    drop(span);
    p.shutdown().await;
    assert_eq!(exp.spans().len(), 1);
    assert_eq!(exp.logs().len(), 1);
    let items = exp.items();
    let payload = items.iter().find_map(|item| item.log()).unwrap();
    assert_eq!(payload.scope.name(), "encore.runtime");
}

fn full_span() -> PackedSpan {
    PackedSpan {
        start: SpanStart {
            ctx: ctx("vendor=k:v"),
            start_unix_nanos: 1_700_000_000_000_000_000,
            start_mono_nanos: 42,
        },
        scope_name: "lib".into(),
        scope_version: "1.2.3".into(),
        name: "svc.Endpoint".into(),
        kind: SpanKind::Consumer,
        parent_span_id: Some(random_span_id()),
        attrs: vec![
            KeyValue::new("s", "héllo"),
            KeyValue::new("b", true),
            KeyValue::new("i", -7i64),
            KeyValue::new("f", 1.5f64),
            KeyValue::new(
                "sa",
                opentelemetry::Value::Array(
                    vec![
                        opentelemetry::StringValue::from("x"),
                        opentelemetry::StringValue::from(""),
                    ]
                    .into(),
                ),
            ),
            KeyValue::new("ba", opentelemetry::Value::Array(vec![true, false].into())),
            KeyValue::new(
                "ia",
                opentelemetry::Value::Array(vec![1i64, i64::MIN].into()),
            ),
            KeyValue::new("fa", opentelemetry::Value::Array(vec![0.5f64].into())),
        ],
        events: vec![Event::new(
            "exception",
            from_unix_nanos(1_700_000_000_000_000_500),
            vec![KeyValue::new("exception.message", "boom")],
            0,
        )],
        links: vec![Link::new(ctx("k=v"), vec![KeyValue::new("l", 3i64)], 0)],
        status: Status::error("boom"),
        end_unix_nanos: Some(1_700_000_000_000_001_000),
    }
}

#[test]
fn packed_roundtrip() {
    let span = full_span();
    let buf = encode_packed(&span);
    assert_eq!(packed::decode_span(&buf).unwrap(), span);

    let empty = PackedSpan {
        scope_name: String::new(),
        scope_version: String::new(),
        name: String::new(),
        kind: SpanKind::Internal,
        parent_span_id: None,
        attrs: vec![],
        links: vec![],
        events: vec![],
        status: Status::Unset,
        end_unix_nanos: None,
        ..span.clone()
    };
    assert_eq!(packed::decode_span(&encode_packed(&empty)).unwrap(), empty);

    let start = PackedStart {
        scope_name: span.scope_name.clone(),
        scope_version: span.scope_version.clone(),
        attrs: span.attrs.clone(),
        links: span.links.clone(),
    };
    assert_eq!(
        packed::decode_start(&encode_packed_start(&start)).unwrap(),
        start
    );
}

#[test]
fn host_spans_export_under_their_scope() {
    let (p, exp) = Pipeline::for_test();
    let start = packed::decode_start(&encode_packed_start(&PackedStart {
        scope_name: "lib".into(),
        scope_version: "1.2.3".into(),
        attrs: vec![],
        links: vec![],
    }))
    .unwrap();
    let span = p
        .scoped_tracer(&start.scope_name, &start.scope_version)
        .start_with_context("host", &Context::new())
        .into_start();
    p.tracer()
        .start_with_context("infra", &Context::new())
        .end();

    let end = PackedSpan {
        start: span,
        scope_name: "lib".into(),
        scope_version: "1.2.3".into(),
        name: "host".into(),
        kind: SpanKind::Server,
        parent_span_id: None,
        attrs: vec![],
        links: vec![],
        events: vec![],
        status: Status::Unset,
        end_unix_nanos: None,
    };
    let end = packed::decode_span(&encode_packed(&end)).unwrap();
    Span::resume(
        &p.scoped_tracer(&end.scope_name, &end.scope_version),
        end.start,
        end.name,
        end.kind,
        end.parent_span_id,
        end.attrs,
        end.links,
        end.events,
        end.status,
    )
    .end();
    // An empty version is none.
    p.scoped_tracer("bare", "")
        .start_with_context("bare", &Context::new())
        .end();

    let req = encode::export_request(p.resource(), exp.drain());
    let scopes: Vec<_> = req.resource_spans[0]
        .scope_spans
        .iter()
        .map(|s| {
            let scope = s.scope.as_ref().unwrap();
            let names: Vec<_> = s.spans.iter().map(|s| s.name.as_str()).collect();
            (scope.name.as_str(), scope.version.as_str(), names)
        })
        .collect();
    assert_eq!(
        scopes,
        vec![
            ("encore.sdk", env!("CARGO_PKG_VERSION"), vec!["infra"]),
            ("lib", "1.2.3", vec!["host"]),
            ("bare", "", vec!["bare"]),
        ]
    );
    let (a, b) = (
        p.scoped_tracer("lib", "1.2.3"),
        p.scoped_tracer("lib", "1.2.3"),
    );
    assert!(std::ptr::eq(a.scope(), b.scope()), "scopes are interned");
}

#[test]
fn packed_rejects_malformed() {
    let span = full_span();
    let buf = encode_packed(&span);

    // Every truncation fails without panicking.
    for n in 0..buf.len() {
        assert!(
            packed::decode_span(&buf[..n]).is_err(),
            "accepted {n} bytes"
        );
    }

    let mut bad = buf.clone();
    bad[0] = 9;
    assert_eq!(
        packed::decode_span(&bad),
        Err(PackedError::UnsupportedVersion(9))
    );

    let mut bad = buf.clone();
    bad[1] = 5;
    assert_eq!(packed::decode_span(&bad), Err(PackedError::InvalidKind(5)));

    let mut bad = buf.clone();
    bad[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(packed::decode_span(&bad).is_err());

    // First attribute's type.
    let mut bad = buf.clone();
    bad[HEADER_LEN + 8] = 99;
    assert_eq!(
        packed::decode_span(&bad),
        Err(PackedError::InvalidAttrType(99))
    );

    // First attribute's key length.
    let mut bad = buf.clone();
    bad[HEADER_LEN + 4..HEADER_LEN + 8].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(
        packed::decode_span(&bad),
        Err(PackedError::OutOfRange("string"))
    );

    let zero_ctx = PackedSpan {
        start: SpanStart {
            ctx: SpanContext::NONE,
            ..span.start.clone()
        },
        ..span
    };
    assert_eq!(
        packed::decode_span(&encode_packed(&zero_ctx)),
        Err(PackedError::InvalidContext)
    );
}

#[tokio::test(flavor = "current_thread")]
async fn drops_when_the_queue_is_full() {
    let exp = Arc::new(CollectingExporter::default());
    let batch = BatchConfig {
        queue_capacity: 3,
        ..BatchConfig::default()
    };
    let p = Pipeline::start(
        Resource::default(),
        exp.clone(),
        &tokio::runtime::Handle::current(),
        Limits::default(),
        1.0,
        batch,
        BatchConfig::default(),
    );
    let t = p.tracer();
    // The worker does not run until this task yields.
    for _ in 0..5 {
        t.start_with_context("s", &Context::new()).end();
    }
    assert_eq!(p.dropped(), 2);
    p.shutdown().await;
    assert_eq!(exp.spans().len(), 3);
}

#[tokio::test]
async fn flush_drains() {
    let exp = Arc::new(CollectingExporter::default());
    let p = Pipeline::start(
        Resource::default(),
        exp.clone(),
        &tokio::runtime::Handle::current(),
        Limits::default(),
        1.0,
        BatchConfig::default(),
        BatchConfig::default(),
    );
    let t = p.tracer();
    let n = 2 * BatchConfig::default().max_batch_items;
    for _ in 0..n {
        t.start_with_context("s", &Context::new()).end();
    }
    p.shutdown().await;
    assert_eq!(exp.spans().len(), n);
    assert_eq!(p.dropped(), 0);

    // Intake is closed after shutdown.
    t.start_with_context("late", &Context::new()).end();
    assert_eq!(exp.items().len(), n);
}

#[test]
fn batch_and_limit_env_overrides() {
    let env = |k: &str| -> Option<String> {
        match k {
            "OTEL_BSP_MAX_QUEUE_SIZE" => Some("100".into()),
            "OTEL_BSP_MAX_EXPORT_BATCH_SIZE" => Some("1000".into()),
            "OTEL_BSP_SCHEDULE_DELAY" => Some("50".into()),
            "OTEL_SPAN_ATTRIBUTE_COUNT_LIMIT" => Some("7".into()),
            "OTEL_SPAN_LINK_COUNT_LIMIT" => Some("nope".into()),
            _ => None,
        }
    };
    let b = BatchConfig::default().with_env(env);
    assert_eq!(b.queue_capacity, 100);
    assert_eq!(b.max_batch_items, 100, "batch capped by the queue");
    assert_eq!(b.batch_timeout, std::time::Duration::from_millis(50));
    let l = Limits::default().with_env(env);
    assert_eq!(l.max_attrs, 7);
    assert_eq!(l.max_links, Limits::default().max_links);
}

#[test]
fn payload_events_take_the_current_span() {
    use opentelemetry::logs::{AnyValue, Severity};

    let (p, exp) = Pipeline::for_test();
    let p = p.with_sdk_payload_scope();
    let span = p.tracer().start_with_context("op", &Context::new());
    let sc = span.span_context().clone();
    let cx = Context::new().with_span(span);
    {
        let _guard = cx.attach();
        p.emit_payload_event(LogRecord {
            severity_number: Some(Severity::Info),
            body: Some("payload".into()),
            attrs: vec![
                ("k".into(), 1.into()),
                ("m".into(), AnyValue::from_iter([("b", 2i64), ("a", 1i64)])),
            ],
            ..Default::default()
        });
    }
    // Outside the span, with an explicit one.
    let other = ctx("");
    p.emit_payload_event(LogRecord {
        trace_context: Some(TraceContext {
            trace_id: other.trace_id(),
            span_id: other.span_id(),
            trace_flags: None,
        }),
        ..Default::default()
    });
    // Outside any span: dropped, no tail sampler would take it.
    p.emit_payload_event(LogRecord::default());

    let logs = exp.logs();
    let [inside, explicit] = logs.as_slice() else {
        panic!("want two events, got {logs:?}");
    };
    assert_eq!(inside.trace_id, sc.trace_id().to_bytes());
    assert_eq!(inside.span_id, sc.span_id().to_bytes());
    assert_eq!(inside.flags, 1);
    assert_eq!(inside.severity_number, 9);
    assert!(inside.observed_time_unix_nano > 0);
    assert_eq!(inside.time_unix_nano, 0, "timestamp unset");
    let map = match &inside.attributes[1].value.as_ref().unwrap().value {
        Some(Value::KvlistValue(kvs)) => kvs
            .values
            .iter()
            .map(|kv| kv.key.as_str())
            .collect::<Vec<_>>(),
        other => panic!("want a map, got {other:?}"),
    };
    assert_eq!(map, ["a", "b"], "maps sorted by key");
    assert_eq!(explicit.trace_id, other.trace_id().to_bytes());
    assert_eq!(explicit.flags, 0);
    for r in &logs {
        assert_eq!(r.event_name, semconv::event::ENCORE_PAYLOAD);
    }

    let items = exp.items();
    let scopes: Vec<_> = items
        .iter()
        .filter_map(|i| Some(i.log()?.scope.name().to_string()))
        .collect();
    assert_eq!(scopes, ["encore.sdk", "encore.sdk"]);
}

#[test]
fn log_attributes_follow_limits() {
    let limits = Limits {
        max_attrs: 1,
        max_attr_value_len: 3,
        ..Limits::default()
    };
    let r = LogRecord {
        attrs: vec![("a".into(), "abcdef".into()), ("b".into(), 1.into())],
        body: Some("a body longer than the limit".into()),
        ..Default::default()
    };
    let otlp = encode::log_record(r, 42, &limits);
    assert_eq!(otlp.attributes.len(), 1);
    assert_eq!(otlp.dropped_attributes_count, 1);
    assert_eq!(
        otlp.attributes[0].value.as_ref().unwrap().value,
        Some(Value::StringValue("abc".into()))
    );
    assert_eq!(
        otlp.body.unwrap().value,
        Some(Value::StringValue("a body longer than the limit".into()))
    );
    assert_eq!(otlp.observed_time_unix_nano, 42);
}

#[tokio::test(flavor = "current_thread")]
async fn payload_events_queue_separately() {
    let exp = Arc::new(CollectingExporter::default());
    let p = Pipeline::start(
        Resource::default(),
        exp.clone(),
        &tokio::runtime::Handle::current(),
        Limits::default(),
        1.0,
        BatchConfig::default(),
        BatchConfig {
            queue_capacity: 2,
            ..BatchConfig::default()
        },
    );
    // The workers do not run until this task yields.
    let other = ctx("");
    for _ in 0..3 {
        p.emit_payload_event(LogRecord {
            trace_context: Some(TraceContext {
                trace_id: other.trace_id(),
                span_id: other.span_id(),
                trace_flags: None,
            }),
            ..Default::default()
        });
    }
    p.tracer().start_with_context("s", &Context::new()).end();
    assert_eq!(p.dropped(), 1);
    p.shutdown().await;
    assert_eq!(exp.logs().len(), 2);
    assert_eq!(exp.spans().len(), 1);
}

#[test]
fn payload_batch_env_overrides() {
    let env = |k: &str| -> Option<String> {
        match k {
            "OTEL_BLRP_MAX_QUEUE_SIZE" => Some("100".into()),
            "OTEL_BLRP_MAX_EXPORT_BATCH_SIZE" => Some("10".into()),
            "OTEL_BLRP_SCHEDULE_DELAY" => Some("50".into()),
            "OTEL_BSP_MAX_QUEUE_SIZE" => Some("7".into()),
            _ => None,
        }
    };
    let b = BatchConfig::default().with_payloads_env(env);
    assert_eq!(b.queue_capacity, 100);
    assert_eq!(b.max_batch_items, 10);
    assert_eq!(b.batch_timeout, std::time::Duration::from_millis(50));
    assert_eq!(BatchConfig::default().with_env(env).queue_capacity, 7);
}

fn trace_id_low(low: u64, high_byte: u8) -> TraceId {
    let mut b = [0u8; 16];
    b[0] = 1;
    b[8..].copy_from_slice(&low.to_be_bytes());
    b[8] = high_byte;
    TraceId::from_bytes(b)
}

#[test]
fn head_sampling_decides_on_the_trace_id() {
    use super::sampling::sampled;

    // The 56 least significant bits are the randomness; byte 8 is ignored.
    let max = trace_id_low((1 << 56) - 1, 0xab);
    let zero = trace_id_low(0, 0xff);
    for id in [max, zero] {
        assert!(sampled(id, 1.0));
        assert!(!sampled(id, 0.0));
    }
    assert!(sampled(max, 0.5) && sampled(max, 1e-9));
    assert!(!sampled(zero, 0.999_999));
    let half = trace_id_low(1 << 55, 0);
    assert!(sampled(half, 0.5));
    assert!(!sampled(trace_id_low((1 << 55) - 1, 0), 0.5));
    // Out-of-range ratios clamp; NaN records everything.
    assert!(sampled(zero, 2.0) && !sampled(max, -1.0) && sampled(zero, f64::NAN));

    // Deterministic, consistent across ratios, and close to the ratio.
    let ids: Vec<_> = (0..20_000).map(|_| random_trace_id()).collect();
    let share = |r: f64| ids.iter().filter(|id| sampled(**id, r)).count() as f64 / 20_000.0;
    assert!((share(0.25) - 0.25).abs() < 0.02, "{}", share(0.25));
    for id in &ids {
        assert_eq!(sampled(*id, 0.3), sampled(*id, 0.3));
        if sampled(*id, 0.2) {
            assert!(sampled(*id, 0.6));
        }
    }
}

#[test]
fn unsampled_parent_records_nothing() {
    let (p, exp) = Pipeline::for_test();
    let t = p.tracer();
    let parent = SpanContext::new(
        random_trace_id(),
        random_span_id(),
        TraceFlags::NOT_SAMPLED,
        true,
        parse_tracestate("k=v"),
    );
    let mut span = t
        .span_builder("op")
        .with_attributes([KeyValue::new("a", 1i64)])
        .start_with_context(&t, &child_of(&parent));
    let sc = span.span_context().clone();
    assert!(sc.is_valid() && !sc.is_sampled());
    assert_eq!(sc.trace_id(), parent.trace_id());
    assert_ne!(sc.span_id(), parent.span_id());
    assert_eq!(sc.trace_state().header(), "k=v");
    assert_eq!(span.parent_span_id(), Some(parent.span_id()));
    assert!(!span.is_recording());
    span.set_attribute(KeyValue::new("b", 2i64));
    span.add_event("e", vec![]);

    // Children follow, so propagation keeps the flag.
    let cx = Context::new().with_span(span);
    let child = t.start_with_context("child", &cx);
    assert_eq!(child.span_context().trace_id(), sc.trace_id());
    assert!(!child.span_context().is_sampled() && !child.is_recording());
    assert_eq!(child.span_context().to_traceparent().get(53..), Some("00"));
    drop(child);

    // A host span resumed from an unsampled start ends silently.
    let start = t.start_with_context("host", &cx).into_start();
    assert!(!start.ctx.is_sampled());
    drop(Span::resume(
        &t,
        start,
        "host",
        SpanKind::Internal,
        Some(sc.span_id()),
        vec![],
        vec![],
        vec![],
        Status::Unset,
    ));
    drop(cx);
    assert!(exp.items().is_empty(), "{:?}", exp.items());
}

#[test]
fn payload_events_in_unsampled_traces_are_dropped() {
    let (p, exp) = Pipeline::for_test();
    let sampled = p.tracer().start_with_context("s", &Context::new());
    let unsampled = SpanContext::new(
        random_trace_id(),
        random_span_id(),
        TraceFlags::NOT_SAMPLED,
        true,
        TraceState::NONE,
    );
    let in_trace = |sc: &SpanContext, flags| LogRecord {
        trace_context: Some(TraceContext {
            trace_id: sc.trace_id(),
            span_id: sc.span_id(),
            trace_flags: flags,
        }),
        ..Default::default()
    };
    p.emit_payload_event(in_trace(sampled.span_context(), Some(TraceFlags::SAMPLED)));
    p.emit_payload_event(in_trace(&unsampled, Some(TraceFlags::NOT_SAMPLED)));
    // Exported without flags: its trace's decision is unknown.
    p.emit_payload_event(in_trace(&unsampled, None));
    {
        let _guard = child_of(&unsampled).attach();
        p.emit_payload_event(LogRecord::default());
    }

    let flags: Vec<_> = exp.logs().into_iter().map(|r| r.flags).collect();
    assert_eq!(flags, [1, 0]);
}

#[test]
fn roots_apply_the_head_ratio() {
    let (never, exp) = Pipeline::for_test_with_head_ratio(0.0);
    let t = never.tracer();
    let root = t.start_with_context("root", &Context::new());
    assert!(root.span_context().is_valid() && !root.span_context().is_sampled());
    assert!(!root.is_recording());
    // Parent-based: a sampled parent is recorded whatever the ratio.
    let child = t.start_with_context("child", &child_of(&ctx("")));
    assert!(child.span_context().is_sampled() && child.is_recording());
    drop((root, child));
    let spans = exp.spans();
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].name, "child");

    let (always, exp) = Pipeline::for_test_with_head_ratio(1.0);
    let root = always.tracer().start_with_context("root", &Context::new());
    assert!(root.span_context().is_sampled());
    drop(root);
    assert_eq!(exp.spans().len(), 1);
    assert_eq!(Pipeline::for_test().0.head_sampler().default_ratio(), 1.0);
}

mod head_rules {
    use encore_runtimecfg::sampling::{Head, SamplingRule, sampling_rule};

    use super::*;
    use crate::sampling::{HeadSampler, TraceRoot, sampled};

    fn rule(ratio: f64, scope: sampling_rule::Scope) -> SamplingRule {
        SamplingRule {
            rate: ratio,

            scope: Some(scope),
        }
    }

    fn endpoint(service: &str, endpoint: &str) -> sampling_rule::Scope {
        sampling_rule::Scope::Endpoint(sampling_rule::Endpoint {
            service: service.into(),
            endpoint: endpoint.into(),
        })
    }

    fn subscription(topic: &str, subscription: &str) -> sampling_rule::Scope {
        sampling_rule::Scope::PubsubSubscription(sampling_rule::PubSubSubscription {
            topic: topic.into(),
            subscription: subscription.into(),
        })
    }

    /// Default 0.5; `users` 0.25 but `users.Get` 1; topic `signups` 0.75
    /// but its `welcome` 0.
    fn sampler() -> HeadSampler {
        use sampling_rule::Scope;
        HeadSampler::from_proto(
            &Head {
                ratio: Some(0.5),
                rules: vec![
                    rule(0.25, Scope::Service("users".into())),
                    rule(1.0, endpoint("users", "Get")),
                    rule(0.75, Scope::Topic("signups".into())),
                    rule(0.0, subscription("signups", "welcome")),
                ],
            },
            |err| panic!("{err}"),
        )
        .unwrap()
    }

    fn ep<'a>(service: &'a str, endpoint: Option<&'a str>) -> TraceRoot<'a> {
        TraceRoot::Endpoint { service, endpoint }
    }

    fn sub<'a>(topic: &'a str, subscription: &'a str) -> TraceRoot<'a> {
        TraceRoot::Subscription {
            topic,
            subscription,
        }
    }

    #[test]
    fn the_most_specific_rule_wins() {
        let s = sampler();
        for (root, want) in [
            (ep("users", Some("Get")), 1.0),
            (ep("users", Some("List")), 0.25),
            (ep("users", None), 0.25),
            (ep("orders", Some("Get")), 0.5),
            (sub("signups", "welcome"), 0.0),
            (sub("signups", "audit"), 0.75),
            (sub("orders", "welcome"), 0.5),
            (TraceRoot::Unknown, 0.5),
            // A service's rule does not match a topic of its name.
            (sub("users", "x"), 0.5),
        ] {
            assert_eq!(s.ratio(root), want, "{root:?}");
        }
    }

    #[test]
    fn without_rules_every_root_takes_the_ratio() {
        let s = HeadSampler::from_proto(
            &Head {
                ratio: Some(0.3),
                rules: vec![],
            },
            |err| panic!("{err}"),
        )
        .unwrap();
        for root in [ep("a", Some("b")), sub("t", "s"), TraceRoot::Unknown] {
            assert_eq!(s.ratio(root), 0.3);
        }
        assert_eq!(HeadSampler::from(0.3), s);
    }

    #[test]
    fn invalid_rules_are_skipped() {
        let head = Head {
            ratio: Some(0.5),
            rules: vec![
                rule(2.0, endpoint("a", "b")),
                rule(0.25, endpoint("a", "b")),
                rule(0.75, endpoint("a", "b")),
            ],
        };
        let mut skipped = Vec::new();
        let s = HeadSampler::from_proto(&head, |err| skipped.push(err.to_string())).unwrap();
        assert_eq!(
            skipped,
            [
                "rule 0: ratio 2 is not from 0 to 1",
                "rules 1 and 2 have the same scope: endpoint a.b",
            ]
        );
        assert_eq!(s.ratio(ep("a", Some("b"))), 0.25);
        assert_eq!(s.default_ratio(), 0.5);

        let head = Head {
            ratio: Some(2.0),
            ..head
        };
        let err = HeadSampler::from_proto(&head, |_| {}).unwrap_err();
        assert_eq!(err.to_string(), "ratio 2 is not from 0 to 1");
    }

    #[test]
    fn an_overridden_default_keeps_the_rules() {
        let s = sampler().with_default_ratio(0.0);
        assert_eq!(s.ratio(ep("users", Some("Get"))), 1.0);
        assert_eq!(s.ratio(TraceRoot::Unknown), 0.0);
    }

    #[test]
    fn decisions_are_deterministic_on_the_trace_id() {
        let s = sampler();
        for _ in 0..200 {
            let id = random_trace_id();
            for root in [ep("users", Some("List")), sub("signups", "audit")] {
                let flags = s.flags(id, root);
                assert_eq!(flags, s.flags(id, root));
                assert_eq!(flags.is_sampled(), sampled(id, s.ratio(root)));
                assert_eq!(s.client_flags(id, root), s.client_flags(id, root));
            }
            assert!(s.flags(id, ep("users", Some("Get"))).is_sampled());
            assert!(!s.flags(id, sub("signups", "welcome")).is_sampled());
            assert!(s.client_flags(id, ep("users", Some("Get"))).is_sampled());
            assert!(!s.client_flags(id, sub("signups", "welcome")).is_sampled());
        }
    }

    #[test]
    fn a_root_span_takes_its_rule() {
        let (p, exp) = Pipeline::for_test_with_head_ratio(sampler());
        let t = p.tracer();
        let dropped = t.build_with_root(
            t.span_builder("process welcome"),
            &Context::new(),
            sub("signups", "welcome"),
        );
        assert!(dropped.span_context().is_valid() && !dropped.span_context().is_sampled());
        let kept = t.build_with_root(
            t.span_builder("GET users"),
            &Context::new(),
            ep("users", Some("Get")),
        );
        assert!(kept.span_context().is_sampled());
        // A valid parent's flag wins over the rule.
        let child = t.build_with_root(
            t.span_builder("child"),
            &child_of(&ctx("")),
            sub("signups", "welcome"),
        );
        assert!(child.span_context().is_sampled());
        drop((dropped, kept, child));
        let names: Vec<_> = exp.spans().into_iter().map(|s| s.name).collect();
        assert_eq!(names, ["GET users", "child"]);
    }
}

#[test]
fn explicit_root_sampling_overrides_the_ratio_but_not_parents() {
    for (ratio, sampled, flags) in [(1.0, false, 0), (0.0, true, 1)] {
        let (p, exp) = Pipeline::for_test_with_head_ratio(ratio);
        let t = p.tracer();
        let root = t.build_with_sampling(t.span_builder("root"), &Context::new(), sampled);
        assert!(root.span_context().is_valid());
        assert_eq!(root.span_context().trace_flags().to_u8(), flags);
        assert_eq!(root.is_recording(), sampled);
        let root_id = root.span_context().trace_id();
        drop(root);
        let spans = exp.spans();
        assert_eq!(spans.len(), usize::from(sampled));
        for span in spans {
            assert_eq!(crate::testing::parent_id(&span), None);
        }
        for parent_flags in [0x02, 0x03] {
            let parent = SpanContext::new(
                random_trace_id(),
                random_span_id(),
                TraceFlags::new(parent_flags),
                true,
                TraceState::from_key_value([("vendor", "abc")]).unwrap(),
            );
            let child = t.build_with_sampling(t.span_builder("child"), &child_of(&parent), sampled);
            assert_eq!(child.span_context().trace_flags(), parent.trace_flags());
            assert_eq!(child.span_context().trace_id(), parent.trace_id());
            assert_eq!(child.span_context().trace_state(), parent.trace_state());
            assert_ne!(root_id, parent.trace_id());
        }
    }
}

#[test]
fn a_sampled_build_overrides_the_head_ratio() {
    let (never, exp) = Pipeline::for_test_with_head_ratio(0.0);
    let t = never.tracer();
    let forced = t.build_sampled(t.span_builder("forced"), &Context::new());
    assert!(forced.span_context().is_sampled() && forced.is_recording());
    // A parent's flag still wins: it only decides a new trace.
    let unsampled = SpanContext::new(
        random_trace_id(),
        random_span_id(),
        TraceFlags::NOT_SAMPLED,
        false,
        TraceState::NONE,
    );
    let child = t.build_sampled(t.span_builder("child"), &child_of(&unsampled));
    assert!(!child.span_context().is_sampled());
    drop((forced, child));
    let spans = exp.spans();
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].name, "forced");
}

#[test]
fn head_ratio_env_overrides() {
    use super::sampling::{SamplerEnvError, head_ratio_with_env};

    let env = |sampler: Option<&'static str>, arg: Option<&'static str>| {
        move |k: &str| match k {
            "OTEL_TRACES_SAMPLER" => sampler.map(String::from),
            "OTEL_TRACES_SAMPLER_ARG" => arg.map(String::from),
            _ => None,
        }
    };
    assert_eq!(head_ratio_with_env(0.3, env(None, Some("0.9"))), Ok(0.3));
    assert_eq!(
        head_ratio_with_env(0.3, env(Some("parentbased_traceidratio"), Some(" 0.5 "))),
        Ok(0.5)
    );
    assert_eq!(
        head_ratio_with_env(0.3, env(Some("parentbased_traceidratio"), None)),
        Ok(1.0)
    );
    assert_eq!(
        head_ratio_with_env(0.3, env(Some("parentbased_always_on"), None)),
        Ok(1.0)
    );
    for arg in ["1.5", "-1", "half", "NaN"] {
        assert_eq!(
            head_ratio_with_env(0.3, env(Some("parentbased_traceidratio"), Some(arg))),
            Err(SamplerEnvError::BadArg(arg.into()))
        );
    }
    for sampler in ["always_off", "traceidratio", "jaeger_remote"] {
        assert_eq!(
            head_ratio_with_env(0.3, env(Some(sampler), None)),
            Err(SamplerEnvError::Unsupported(sampler.into()))
        );
    }
}

/// A span started in a context gets the attributes the hook says of it,
/// before its own, which win.
#[test]
fn spans_get_the_attributes_of_their_context() {
    #[derive(Clone)]
    struct Tenant(&'static str);

    let (p, exp) = Pipeline::for_test();
    p.set_context_attributes(Arc::new(|cx: &Context| match cx.get::<Tenant>() {
        Some(t) => vec![
            KeyValue::new("tenant", t.0),
            KeyValue::new("own", "inherited"),
        ],
        None => Vec::new(),
    }));
    let t = p.tracer();
    let cx = Context::new().with_value(Tenant("acme"));
    t.span_builder("in")
        .with_attributes([KeyValue::new("own", "span")])
        .start_with_context(&t, &cx)
        .end();
    t.start_with_context("outside", &Context::new()).end();

    let spans = exp.spans();
    let keys = |name: &str| -> Vec<(String, String)> {
        testing::find_span(&spans, name)
            .attributes
            .iter()
            .map(|kv| {
                let value = match kv.value.as_ref().and_then(|v| v.value.as_ref()) {
                    Some(Value::StringValue(s)) => s.clone(),
                    other => format!("{other:?}"),
                };
                (kv.key.clone(), value)
            })
            .collect()
    };
    assert_eq!(
        keys("in"),
        [
            ("tenant".to_string(), "acme".to_string()),
            ("own".to_string(), "span".to_string()),
        ]
    );
    assert!(keys("outside").is_empty());
}

/// Waits up to `within` for `exp` to hold `n` spans.
async fn spans_within(exp: &CollectingExporter, n: usize, within: std::time::Duration) -> bool {
    let deadline = tokio::time::Instant::now() + within;
    while tokio::time::Instant::now() < deadline {
        if exp.spans().len() >= n {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    exp.spans().len() >= n
}

/// A full batch is exported at once, though its timeout is far off; a batch
/// short of full waits out its timeout, as it gathers the items recorded
/// meanwhile without being woken by each.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_batch_exports_at_once_and_a_short_one_at_its_timeout() {
    let exp = Arc::new(CollectingExporter::default());
    let batch = BatchConfig {
        queue_capacity: 64,
        max_batch_items: 4,
        batch_timeout: std::time::Duration::from_secs(30),
    };
    let p = Pipeline::start(
        Resource::default(),
        exp.clone(),
        &tokio::runtime::Handle::current(),
        Limits::default(),
        1.0,
        batch,
        BatchConfig::default(),
    );
    let t = p.tracer();
    for _ in 0..4 {
        t.start_with_context("s", &Context::new()).end();
    }
    assert!(
        spans_within(&exp, 4, std::time::Duration::from_secs(2)).await,
        "a full batch waited for its timeout"
    );
    p.shutdown().await;

    let exp = Arc::new(CollectingExporter::default());
    let p = Pipeline::start(
        Resource::default(),
        exp.clone(),
        &tokio::runtime::Handle::current(),
        Limits::default(),
        1.0,
        BatchConfig {
            batch_timeout: std::time::Duration::from_millis(100),
            ..batch
        },
        BatchConfig::default(),
    );
    let t = p.tracer();
    t.start_with_context("first", &Context::new()).end();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    t.start_with_context("second", &Context::new()).end();
    assert!(
        spans_within(&exp, 2, std::time::Duration::from_secs(2)).await,
        "a short batch was not exported at its timeout"
    );
    assert_eq!(exp.items().len(), 2);
    p.shutdown().await;
}
