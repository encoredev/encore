"""The ``opentelemetry-api`` meter provider over fake and real meters."""

from __future__ import annotations

from typing import Any

import pytest
from opentelemetry import metrics, trace
from opentelemetry.metrics import CallbackOptions, Observation
from opentelemetry.trace import NonRecordingSpan, SpanContext, TraceFlags

from encore.internal.runtime import runtime
from encore.tracing import tracer_provider
from encore.tracing._context import active_ctx_bytes
from encore.metrics import MeterProvider, meter_provider
from encore.metrics._provider import COLLECT_TIMEOUT_MILLIS
from fake_metrics import FakeMeters
from fake_tracing import FakeBackend


@pytest.fixture
def meters() -> FakeMeters:
    return FakeMeters()


@pytest.fixture
def provider(meters: FakeMeters) -> MeterProvider:
    return MeterProvider(meters)


def test_is_not_the_global():
    assert isinstance(meter_provider(), MeterProvider)
    assert meter_provider() is meter_provider()
    assert metrics.get_meter_provider() is not meter_provider()


def test_a_refused_collector_is_logged(caplog: pytest.LogCaptureFixture):
    class Refusing(FakeMeters):
        def set_collector(self, collect) -> None:
            raise RuntimeError("a collector is set")

    with caplog.at_level("WARNING", logger="encore.metrics._provider"):
        MeterProvider(Refusing())
    assert "a collector is set" in caplog.text


def test_registers_each_instrument_once_in_its_scope(
    provider: MeterProvider, meters: FakeMeters
):
    meter = provider.get_meter("lib", "1.2.3", "https://schema", {"a": [1]})
    assert provider.get_meter("lib", "1.2.3", "https://schema", {"a": [1]}) is meter
    assert provider.get_meter("lib") is not meter
    c = meter.create_counter("calls", "{call}", "Calls made.")
    assert meter.create_counter("calls", "{call}", "Calls made.") is c
    h = meter.create_histogram(
        "latency", "s", explicit_bucket_boundaries_advisory=[0.1, 1]
    )
    meter.create_up_down_counter("queued")
    meter.create_gauge("temperature", "Cel")
    assert [i.registration for i in meters.instruments] == [
        (
            "lib",
            "1.2.3",
            "https://schema",
            {"a": [1]},
            "counter",
            "calls",
            "{call}",
            "Calls made.",
            None,
        ),
        (
            "lib",
            "1.2.3",
            "https://schema",
            {"a": [1]},
            "histogram",
            "latency",
            "s",
            "",
            [0.1, 1],
        ),
        (
            "lib",
            "1.2.3",
            "https://schema",
            {"a": [1]},
            "up_down_counter",
            "queued",
            "",
            "",
            None,
        ),
        (
            "lib",
            "1.2.3",
            "https://schema",
            {"a": [1]},
            "gauge",
            "temperature",
            "Cel",
            "",
            None,
        ),
    ]
    assert isinstance(c, metrics.Counter)
    assert isinstance(h, metrics.Histogram)


def test_measurements_cross_with_their_attributes(
    provider: MeterProvider, meters: FakeMeters
):
    meter = provider.get_meter("lib")
    attrs = {"route": "/users", "status": 200}
    meter.create_counter("c").add(2, attrs)
    meter.create_up_down_counter("u").add(-1)
    meter.create_histogram("h").record(0.5, attrs)
    meter.create_gauge("g").set(7.5)
    assert [i.records for i in meters.instruments] == [
        [(2, attrs, None)],
        [(-1, None, None)],
        [(0.5, attrs, None)],
        [(7.5, None, None)],
    ]
    assert meters.instruments[0].records[0][1] is attrs


def test_disabled_instruments_skip_attributes_and_span_lookup(
    monkeypatch: pytest.MonkeyPatch,
):
    class Disabled(FakeMeters):
        enabled = False

    def unexpected(context):
        pytest.fail("looked up a span with no metrics destination")

    monkeypatch.setattr("encore.metrics._instrument.span_ctx", unexpected)
    meters = Disabled()
    meter = MeterProvider(meters).get_meter("lib")
    attrs = {"method": "GET"}
    meter.create_counter("c").add(2, attrs)
    meter.create_up_down_counter("u").add(-1, attrs)
    meter.create_histogram("h").record(0.5, attrs)
    meter.create_gauge("g").set(7.5, attrs)
    assert [i.records for i in meters.instruments] == [
        [(2, None, None)],
        [(-1, None, None)],
        [(0.5, None, None)],
        [(7.5, None, None)],
    ]


def test_measurements_carry_the_sampled_span(
    provider: MeterProvider, meters: FakeMeters, backend: FakeBackend
):
    c = provider.get_meter("lib").create_counter("c")
    sampled = SpanContext(0x1, 0x2, is_remote=True, trace_flags=TraceFlags(1))
    unsampled = SpanContext(0x1, 0x2, is_remote=True, trace_flags=TraceFlags(0))
    with trace.use_span(NonRecordingSpan(sampled)):
        c.add(1)
    with trace.use_span(NonRecordingSpan(unsampled)):
        c.add(1)
    # In a given context rather than the current one.
    c.add(1, context=trace.set_span_in_context(NonRecordingSpan(sampled)))
    with tracer_provider().get_tracer("t").start_as_current_span("s"):
        current = active_ctx_bytes()
        c.add(1)
    backend.root_flags = 0
    with tracer_provider().get_tracer("t").start_as_current_span("unsampled"):
        c.add(1)
    spans = [r[2] for r in meters.instruments[0].records]
    ctx = bytes(15) + b"\x01" + bytes(7) + b"\x02" + b"\x01"
    assert spans == [ctx, None, ctx, current, None]


def test_a_collection_runs_every_callback_once(
    provider: MeterProvider, meters: FakeMeters
):
    meter = provider.get_meter("lib")
    seen: list[CallbackOptions] = []

    def cpu(options: CallbackOptions):
        seen.append(options)
        return [Observation(0.25, {"cpu": 0}), Observation(0.5, {"cpu": 1})]

    def queued():
        options = yield
        while True:
            seen.append(options)
            options = yield [Observation(3)]

    def failing(options: CallbackOptions):
        yield Observation(1)
        raise RuntimeError("boom")

    gauge = meter.create_observable_gauge("cpu", [cpu, failing])
    counter = meter.create_observable_up_down_counter("queued", [queued()])
    meter.create_observable_counter("none")
    assert isinstance(gauge, metrics.ObservableGauge)
    assert isinstance(counter, metrics.ObservableUpDownCounter)
    assert meters.collect is not None
    for _ in range(2):
        assert meters.collect() == [
            (0, 0.25, {"cpu": 0}),
            (0, 0.5, {"cpu": 1}),
            (1, 3, None),
        ]
    assert [o.timeout_millis for o in seen] == [COLLECT_TIMEOUT_MILLIS] * 4


def test_the_runtime_takes_every_attribute_value(monkeypatch: pytest.MonkeyPatch):
    meter = MeterProvider(runtime().meters()).get_meter("lib", "1", None, {"k": "v"})
    with pytest.raises(TypeError):
        meter.create_counter("invalid_amount").add("1")  # ty: ignore[invalid-argument-type]
    # Test processes have no metrics destination. Exercise native
    # attribute conversion as in a process with an exporter.
    monkeypatch.setattr(meter, "_enabled", True)
    for c in [
        meter.create_counter("c"),
        meter.create_histogram("h", explicit_bucket_boundaries_advisory=[1, 2]),
    ]:
        attrs_list: list[Any] = [
            None,
            {},
            {"s": "x", "b": True, "i": 2**70, "f": 0.5, "n": None, 1: "x"},
            {"a": ["x", "y"], "m": [1, "x"], "e": [], "t": (1.0, 2.0)},
            {"o": object()},
        ]
        for attrs in attrs_list:
            c.add(1, attrs) if isinstance(c, metrics.Counter) else c.record(1, attrs)
    g = meter.create_observable_gauge("g", [lambda _: [Observation(1, {"a": 1})]])
    assert isinstance(g, metrics.ObservableGauge)
