"""An app's metrics reach its metrics destination.

The app runs in a child process exporting to a local OTLP receiver, and exports
what it recorded at exit.
"""

import os
import subprocess
import sys

from otlp_receiver import Receiver, metrics, runtime_config

APP = """
from opentelemetry import metrics
from opentelemetry.metrics import Observation

from encore.metrics import meter_provider
from encore.tracing import tracer_provider

# Not exported: the runtime installs no global meter provider.
metrics.get_meter("early").create_counter("before_registration").add(1)
metrics.set_meter_provider(meter_provider())
meter = metrics.get_meter("app", "1.0")
calls = meter.create_counter("calls", "{call}")
with tracer_provider().get_tracer("app").start_as_current_span("request"):
    calls.add(4, {"route": "/users", "ok": True, "n": -3})
calls.add(1.5)
meter.create_observable_gauge(
    "cpu", [lambda _: [Observation(0.25, {"cpu": 0}), Observation(0.5, {"cpu": 1})]]
)
"""

ENCORE = """
from typing import TypedDict

from encore import metrics


class Outcome(TypedDict):
    method: str
    status: int


orders = metrics.Counter("orders_placed", unit="{order}")
in_flight = metrics.UpDownCounter("requests_in_flight", scope="shared")
jobs = metrics.Gauge("jobs_queued", scope="global")
latency = metrics.HistogramGroup[Outcome]("request_latency", unit="s", buckets=[0.1, 1])

orders.increment()
orders.add(2)
in_flight.increment()
in_flight.increment()
in_flight.decrement()
jobs.set(7)
ok = latency.with_labels({"method": "GET", "status": 200})
ok.record(0.05)
ok.record(0.5)
"""


def _env(config: str) -> dict[str, str]:
    env = {
        key: value for key, value in os.environ.items() if not key.startswith("ENCORE_")
    }
    env["ENCORE_RUNTIME_CONFIG"] = config
    return env


def export(app: str) -> list[dict]:
    """The metrics `app` exported."""
    traces, receiver = Receiver(), Receiver()
    try:
        out = subprocess.run(
            [sys.executable, "-c", app],
            env=_env(runtime_config(traces.endpoint, metrics=receiver.endpoint)),
            capture_output=True,
            text=True,
            timeout=30,
        )
        assert out.returncode == 0, out.stderr
    finally:
        traces.close()
        receiver.close()
    return [m for body in receiver.requests for m in metrics(body)]


def test_otel_api_metrics_reach_the_destination():
    exported = {m["name"]: m for m in export(APP)}
    calls = exported["calls"]
    assert (calls["service"], calls["scope"], calls["unit"], calls["kind"]) == (
        "svc",
        "app",
        "{call}",
        "sum",
    )
    points = sorted(calls["points"], key=lambda p: len(p[0]))
    assert [(p[0], p[1]) for p in points] == [
        ({}, 1.5),
        ({"route": "/users", "ok": True, "n": -3}, 4.0),
    ]
    # Taken in a sampled span: an exemplar.
    assert len(points[1][2]) == 1 and len(points[1][2][0]) == 8
    assert points[0][2] == []

    cpu = exported["cpu"]
    assert cpu["kind"] == "gauge"
    assert sorted((p[0]["cpu"], p[1]) for p in cpu["points"]) == [(0, 0.25), (1, 0.5)]
    assert "before_registration" not in exported


def test_encore_metrics_reach_the_destination():
    exported = {m["name"]: m for m in export(ENCORE)}
    assert {m["scope"] for m in exported.values()} == {"encore.sdk"}
    # A service's own is exported as `<service>.<name>`.
    orders = exported["svc.orders_placed"]
    assert (orders["kind"], orders["unit"], orders["points"]) == (
        "sum",
        "{order}",
        [({}, 3.0, [])],
    )
    assert exported["requests_in_flight"]["points"] == [({}, 1.0, [])]
    assert exported["jobs_queued"]["kind"] == "gauge"
    assert exported["jobs_queued"]["points"] == [({}, 7.0, [])]
    latency = exported["svc.request_latency"]
    assert (latency["kind"], latency["unit"], latency["points"]) == (
        "histogram",
        "s",
        [({"method": "GET", "status": 200}, (2, 0.55, [0.1, 1.0]), [])],
    )


SECOND_COLLECTOR = """
from encore.internal.runtime import runtime

meters = runtime().meters()
meters.set_collector(lambda: [])
try:
    meters.set_collector(lambda: [])
except RuntimeError as err:
    print("refused:", err)
"""


def test_the_runtime_refuses_a_second_collector():
    traces, receiver = Receiver(), Receiver()
    try:
        out = subprocess.run(
            [sys.executable, "-c", SECOND_COLLECTOR],
            env=_env(runtime_config(traces.endpoint, metrics=receiver.endpoint)),
            capture_output=True,
            text=True,
            timeout=30,
        )
    finally:
        traces.close()
        receiver.close()
    assert out.returncode == 0, out.stderr
    assert "refused:" in out.stdout, out.stdout + out.stderr
