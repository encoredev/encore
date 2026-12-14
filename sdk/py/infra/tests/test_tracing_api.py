"""The ``opentelemetry-api`` implementation over a fake pipeline."""

from __future__ import annotations

import asyncio
import os
import struct

import pytest
from opentelemetry import context, trace
from opentelemetry.trace import (
    Link,
    NonRecordingSpan,
    SpanContext,
    SpanKind,
    Status,
    StatusCode,
    TraceFlags,
    TraceState,
)

from encore.internal import reqfields
from encore.tracing import TracerProvider, tracer_provider
from encore.tracing._context import active_ctx_bytes
from encore.tracing._encode import MAX_COUNT
from encore.tracing._span import Span
from fake_tracing import FakeBackend, decode_span

tracer = tracer_provider().get_tracer(__name__)


def test_installs_no_global():
    assert isinstance(tracer_provider(), TracerProvider)
    assert tracer_provider() is tracer_provider()
    assert not isinstance(trace.get_tracer_provider(), TracerProvider)
    assert not trace.get_tracer("app").start_span("s").get_span_context().is_valid


def test_opts_into_stable_http_semconv():
    assert os.environ["OTEL_SEMCONV_STABILITY_OPT_IN"] == "http"


def test_spans_carry_the_tracer_scope(backend: FakeBackend):
    lib = tracer_provider().get_tracer("lib", "1.2.3")
    assert tracer_provider().get_tracer("lib", "1.2.3") is lib
    assert tracer_provider().get_tracer("lib") is not lib
    lib.start_span("s").end()
    start = decode_span(backend.starts[0].packed)
    assert (start.scope_name, start.scope_version) == ("lib", "1.2.3")
    s = backend.only_span()
    assert (s.scope_name, s.scope_version) == ("lib", "1.2.3")


def test_start_crosses_once_and_end_packs_once(backend: FakeBackend):
    span = tracer.start_span("op", kind=SpanKind.CLIENT, attributes={"a": 1})
    assert len(backend.starts) == 1
    assert backend.starts[0].kind == SpanKind.CLIENT.value
    assert backend.starts[0].parent is None
    assert backend.ends == []

    span.set_attribute("b", "x")
    span.add_event("e")
    span.update_name("op2")
    span.end()
    span.end()

    s = backend.only_span()
    assert s.name == "op2"
    assert s.kind == SpanKind.CLIENT.value
    assert s.attributes == {"a": 1, "b": "x"}
    assert s.events == ["e"]
    assert s.parent_span_id == ""
    assert s.end_unix_nanos == 0
    assert not span.is_recording()


def test_ended_spans_ignore_changes(backend: FakeBackend):
    span = tracer.start_span("op")
    span.end()
    span.set_attribute("a", 1)
    span.set_status(StatusCode.ERROR)
    assert backend.only_span().attributes == {}


def test_children_parent_on_the_current_span(backend: FakeBackend):
    with tracer.start_as_current_span("parent") as parent:
        assert isinstance(parent, Span)
        assert trace.get_current_span() is parent
        assert active_ctx_bytes() == parent.ctx_bytes
        with tracer.start_as_current_span("child"):
            pass
    assert active_ctx_bytes() is None

    child, root = backend.spans()
    assert child.name == "child"
    assert child.parent_span_id == root.span_id
    assert child.trace_id == root.trace_id
    assert backend.starts[1].parent == parent.ctx_bytes


async def test_context_follows_asyncio_tasks(backend: FakeBackend):
    async def child() -> None:
        with tracer.start_as_current_span("child"):
            await asyncio.sleep(0)

    with tracer.start_as_current_span("parent"):
        await asyncio.gather(child(), child())

    spans = {s.span_id: s for s in backend.spans()}
    parent = next(s for s in spans.values() if s.name == "parent")
    children = [s for s in spans.values() if s.name == "child"]
    assert len(children) == 2
    assert all(c.parent_span_id == parent.span_id for c in children)


def test_remote_parent_and_tracestate(backend: FakeBackend):
    sc = SpanContext(
        0xAB,
        0xCD,
        is_remote=True,
        trace_flags=TraceFlags(1),
        trace_state=TraceState([("k", "v")]),
    )
    ctx = trace.set_span_in_context(NonRecordingSpan(sc))
    span = tracer.start_span("op", context=ctx)
    start = backend.starts[0]
    assert (
        start.parent == (0xAB).to_bytes(16, "big") + (0xCD).to_bytes(8, "big") + b"\x01"
    )
    assert start.tracestate == "k=v"
    assert span.get_span_context().trace_id == 0xAB
    assert span.get_span_context().trace_state.to_header() == "k=v"
    span.end()
    assert backend.only_span().parent_span_id == f"{0xCD:016x}"


def test_invalid_parent_starts_a_root(backend: FakeBackend):
    ctx = trace.set_span_in_context(trace.INVALID_SPAN)
    tracer.start_span("op", context=ctx).end()
    assert backend.starts[0].parent is None
    assert backend.only_span().parent_span_id == ""


def test_exceptions_set_status_and_record_an_event(backend: FakeBackend):
    with pytest.raises(ValueError):
        with tracer.start_as_current_span("op"):
            raise ValueError("boom")
    s = backend.only_span()
    assert s.status_code == StatusCode.ERROR.value
    assert s.status_message == "ValueError: boom"
    assert s.events == ["exception"]


def test_ok_is_final_and_unset_never_overrides(backend: FakeBackend):
    span = tracer.start_span("op")
    span.set_status(Status(StatusCode.ERROR, "x"))
    span.set_status(StatusCode.UNSET)
    span.set_status(StatusCode.OK)
    span.set_status(StatusCode.ERROR, "y")
    span.end()
    s = backend.only_span()
    assert s.status_code == StatusCode.OK.value
    assert s.status_message == ""


def test_decorator(backend: FakeBackend):
    @tracer.start_as_current_span("decorated")
    async def f() -> int:
        return 1

    assert asyncio.run(f()) == 1
    assert backend.only_span().name == "decorated"


def test_links_and_start_time(backend: FakeBackend):
    sc = SpanContext(0x1, 0x2, is_remote=False, trace_flags=TraceFlags(1))
    span = tracer.start_span("op", links=[Link(sc, {"l": 1})], start_time=5)
    assert backend.starts[0].start_unix_nanos == 5
    assert struct.unpack_from("<I", backend.starts[0].packed, 20)[0] == 0
    span.end(end_time=9)
    assert backend.only_span().end_unix_nanos == 9
    assert struct.unpack_from("<I", backend.ends[0], 20)[0] == 1


def test_only_roots_send_the_endpoint_for_sampling_within_the_limit(
    backend: FakeBackend,
):
    attrs = {"encore.endpoint.name": "checkout"}
    with tracer.start_as_current_span("root", attributes=attrs):
        tracer.start_span("child", attributes=attrs).end()
    assert decode_span(backend.starts[0].packed).attributes == attrs
    assert decode_span(backend.starts[1].packed).attributes == {}
    assert backend.spans()[0].attributes == attrs

    full = {f"k{i}": i for i in range(MAX_COUNT)}
    tracer.start_span("full", attributes={**full, **attrs}).end()
    assert (
        "encore.endpoint.name" not in decode_span(backend.starts[2].packed).attributes
    )


def test_a_failing_end_does_not_raise(backend: FakeBackend, monkeypatch):
    span = tracer.start_span("op")

    def fail(_: bytes) -> None:
        raise ValueError("bad buffer")

    monkeypatch.setattr(backend, "end_span", fail)
    span.end()


def test_active_ctx_bytes_of_a_foreign_span():
    sc = SpanContext(0x1, 0x2, is_remote=True, trace_flags=TraceFlags(1))
    token = context.attach(trace.set_span_in_context(NonRecordingSpan(sc)))
    try:
        assert active_ctx_bytes() == bytes(15) + b"\x01" + bytes(7) + b"\x02\x01"
    finally:
        context.detach(token)


def test_active_ctx_bytes_end_with_the_test_a_context_is_for():
    # The runtime starts its spans from these bytes alone: the test a request
    # is made for follows the span, for its spans to be found by too.
    field = reqfields.encode("0123456789abcdef")
    ctx = reqfields.with_fields({"encore-test": field, "other": field})
    assert active_ctx_bytes(ctx) == bytes(25) + field.encode()
    sc = SpanContext(0x1, 0x2, is_remote=True, trace_flags=TraceFlags(1))
    ctx = trace.set_span_in_context(NonRecordingSpan(sc), ctx)
    span = bytes(15) + b"\x01" + bytes(7) + b"\x02\x01"
    assert active_ctx_bytes(ctx) == span + field.encode()
    # A value that is not in a field's wire form is left out.
    forged = reqfields.with_fields({"encore-test": "not base64url!"}, ctx)
    assert active_ctx_bytes(forged) == span


def test_span_is_the_api_span():
    assert issubclass(Span, trace.Span)


def test_exposes_name_and_kind(backend: FakeBackend):
    # Contrib instrumentations read `span.kind`, an SDK `ReadableSpan` property.
    span = tracer.start_span("op", kind=SpanKind.SERVER)
    assert isinstance(span, Span)
    span.update_name("GET /")
    assert span.kind == SpanKind.SERVER
    assert span.name == "GET /"
    span.end()


def _unsampled_parent() -> SpanContext:
    return SpanContext(
        0x0102030405060708090A0B0C0D0E0F10,
        0x1112131415161718,
        is_remote=True,
        trace_flags=TraceFlags(0),
    )


def test_a_span_under_an_unsampled_parent_is_not_recording(backend: FakeBackend):
    parent = _unsampled_parent()
    ctx = trace.set_span_in_context(NonRecordingSpan(parent))
    span = tracer.start_span("s", ctx, attributes={"a": 1}, links=[Link(parent)])
    assert not span.is_recording()
    sc = span.get_span_context()
    assert sc.trace_id == parent.trace_id
    assert sc.span_id != parent.span_id
    assert not sc.trace_flags.sampled
    start = backend.starts[0]
    assert start.parent is not None and start.parent[24] == 0
    assert decode_span(start.packed).attributes == {}
    assert struct.unpack_from("<I", start.packed, 20)[0] == 0

    class UnformattedError(Exception):
        def __str__(self):
            raise AssertionError("an unsampled span must not format exceptions")

    span.record_exception(UnformattedError())

    with trace.use_span(span):
        child = tracer.start_span("c")
    assert child.get_span_context().trace_id == parent.trace_id
    assert not child.get_span_context().trace_flags.sampled
    assert not child.is_recording()
    child.end()
    span.end()
    assert backend.ends == []


def test_a_root_the_runtime_did_not_sample_is_not_recording(backend: FakeBackend):
    backend.root_flags = 0
    span = tracer.start_span("root", attributes={"a": 1})
    assert not span.is_recording()
    assert not span.get_span_context().trace_flags.sampled
    span.end()
    assert backend.ends == []


def test_a_span_under_a_sampled_parent_records(backend: FakeBackend):
    p = _unsampled_parent()
    parent = SpanContext(p.trace_id, p.span_id, True, TraceFlags(1))
    ctx = trace.set_span_in_context(NonRecordingSpan(parent))
    span = tracer.start_span("s", ctx, attributes={"a": 1})
    assert span.is_recording()
    span.end()
    assert backend.only_span().attributes == {"a": 1}
