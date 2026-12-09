"""Metrics: counters, gauges, and histograms for application telemetry.

Declare a metric as a module-level variable and record observations wherever
the measured event occurs::

    from encore import metrics

    orders = metrics.Counter("orders_placed", description="Orders placed.")
    queued = metrics.UpDownCounter("jobs_queued", unit="{job}")
    oven = metrics.Gauge("oven_temperature", unit="Cel")
    latency = metrics.Histogram("order_latency", unit="s", buckets=[0.1, 1, 10])

    orders.increment()
    queued.add(12)
    oven.set(180.5)
    latency.record(0.25)

- ``Counter``: a monotonically increasing total.
- ``UpDownCounter``: a total that can increase or decrease.
- ``Gauge``: the current value of a measurement.
- ``Histogram``: the distribution of recorded values.

Metric names must start with a letter and contain only letters, digits, ``_``,
``.``, ``-``, and ``/``. ``name``, ``unit``, ``description``, and ``buckets``
must be literals so Encore's static analyzer can read them. Specify ``unit`` in
the format you want exported (UCUM is recommended, such as ``"s"``, ``"By"``,
or ``"{request}"``). A histogram's ``buckets`` specify upper bounds.

Scope
-----

A metric's ``scope`` controls which services can record to it, just like
secrets:

- ``scope="service"`` (default): belongs to the declaring service; only that
  service may record to it. Names are unique within the service and exported as
  ``<service>.<name>``.
- ``scope="shared"``: shared across services under a single app-wide name. Each
  service that records to it is tracked as a writer.
- ``scope="global"``: available app-wide. Any code (including libraries outside
  services) can record to it without recording per-service usage.

Like ``name``, ``scope`` must be a string literal::

    requests = metrics.Counter("requests", scope="shared", unit="{request}")

Declare each shared or global metric once in the app. Other Python modules
import the declaration directly; code in another language binds it by name
using ``named()`` on the matching class (``Counter.named``,
``CounterGroup[L].named``, etc.), inheriting the declaration's labels, unit,
description, buckets, and unprefixed name::

    SERVED = CounterGroup[Served].named("greetings.served")

To pass a metric to another function, pass a reference via ``ref()``::

    count(SIGNUPS.ref())

Labels
------

Metric groups (``CounterGroup``, ``UpDownCounterGroup``, ``GaugeGroup``,
``HistogramGroup``) work with any scope and maintain a separate series for each
combination of label values. Define labels with a ``TypedDict`` or dataclass
using ``snake_case`` keys::

    from typing import TypedDict

    class Outcome(TypedDict):
        method: str
        status: int

    requests = metrics.CounterGroup[Outcome]("requests_handled")

    requests.with_labels({"method": "GET", "status": 200}).increment()

Or with a dataclass::

    from dataclasses import dataclass

    @dataclass(frozen=True)
    class Outcome:
        method: str
        status: int

    requests.with_labels(Outcome(method="GET", status=200)).increment()

Label values must be ``str``, ``int``, or ``bool``; any other type raises
``TypeError``. Because every distinct label combination creates a separate time
series, use labels only for bounded values (such as status codes or regions),
not unbounded identifiers like user IDs.

Under ``encore test``, metrics are recorded normally but not exported.

OpenTelemetry
-------------

Encore declarations use instruments from the ``encore.sdk`` meter. Obtain a meter
from Encore's provider for standard OpenTelemetry metrics API calls::

    from encore.metrics import meter_provider

    meter = meter_provider().get_meter("orders")
    orders = meter.create_counter("orders_placed", unit="{order}")
    orders.add(1, attributes={"outcome": "success"})

These instruments are exported alongside Encore metrics with their names
unchanged. A meter's instrumentation scope is distinct from an Encore metric's
service/shared/global scope, and the process resource identifies the recording
service. Use the standard API for observable instruments or attributes beyond
Encore's label types.

Encore declarations always use the cached, owned meter provider, independent
of the global provider. Pass ``meter_provider()`` directly to instrumentation,
or opt in once if your app owns global OpenTelemetry setup::

    from opentelemetry import metrics

    metrics.set_meter_provider(meter_provider())

Encore leaves the global meter and logger providers unchanged, including in
``encore.run`` and server middleware.
"""

from ._metrics import (
    Counter,
    UpDownCounter,
    Gauge,
    Histogram,
    CounterGroup,
    UpDownCounterGroup,
    GaugeGroup,
    HistogramGroup,
)
from ._provider import MeterProvider, meter_provider

__all__ = [
    "meter_provider",
    "MeterProvider",
    "Counter",
    "UpDownCounter",
    "Gauge",
    "Histogram",
    "CounterGroup",
    "UpDownCounterGroup",
    "GaugeGroup",
    "HistogramGroup",
]
