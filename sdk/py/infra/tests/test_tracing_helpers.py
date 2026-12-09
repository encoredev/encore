"""Encore spans share context with OpenTelemetry instrumentation."""

import asyncio

import pytest
from opentelemetry import trace
from opentelemetry.trace import StatusCode

from encore import tracing
from fake_tracing import FakeBackend


@pytest.fixture
def backend(monkeypatch):
    fake = FakeBackend()
    provider = tracing.TracerProvider(fake)
    monkeypatch.setattr(tracing, "tracer_provider", lambda: provider)
    return fake


def test_span_records_without_installing_a_global_provider(backend: FakeBackend):
    global_provider = trace.get_tracer_provider()
    with tracing.span("place_order", attributes={"order.id": 42}) as span:
        assert trace.get_current_span() is span
        span.set_attribute("paid", True)
    recorded = backend.only_span()
    assert recorded.name == "place_order"
    assert recorded.scope_name == "encore.sdk"
    assert recorded.attributes == {"order.id": 42, "paid": True}
    assert not span.is_recording()
    assert trace.get_tracer_provider() is global_provider


def test_nested_spans_restore_context(backend: FakeBackend):
    original = trace.get_current_span()
    with tracing.span("parent") as parent:
        with tracing.span("child"):
            pass
        assert trace.get_current_span() is parent
    assert trace.get_current_span() is original
    child, root = backend.spans()
    assert child.parent_span_id == root.span_id
    assert child.trace_id == root.trace_id


def test_span_uses_otel_parent(backend: FakeBackend):
    tracer = tracing.tracer_provider().get_tracer("application")
    with tracer.start_as_current_span("otel") as parent:
        with tracing.span("encore"):
            pass
        assert trace.get_current_span() is parent
    child, root = backend.spans()
    assert child.parent_span_id == root.span_id
    assert child.trace_id == root.trace_id


def test_span_records_and_propagates_exceptions(backend: FakeBackend):
    original = trace.get_current_span()
    with pytest.raises(ValueError, match="payment failed"):
        with tracing.span("pay"):
            raise ValueError("payment failed")
    recorded = backend.only_span()
    assert recorded.status_code == StatusCode.ERROR.value
    assert recorded.status_message == "ValueError: payment failed"
    assert recorded.events == ["exception"]
    assert trace.get_current_span() is original


async def test_span_context_isolated_between_tasks(backend: FakeBackend):
    async def child():
        with tracing.span("child") as span:
            await asyncio.sleep(0)
            assert trace.get_current_span() is span

    with tracing.span("parent"):
        await asyncio.gather(child(), child())
    first, second, root = backend.spans()
    assert first.parent_span_id == second.parent_span_id == root.span_id
    assert first.span_id != second.span_id
