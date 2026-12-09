"""Encore metrics over the OTel meter provider, over fake meters."""

from __future__ import annotations

from dataclasses import dataclass
from enum import Enum
from typing import Any, TypedDict, cast

import pytest

from encore import metrics
from encore.metrics._metrics import _version
from fake_metrics import FakeMeters


@pytest.fixture
def meters(monkeypatch: pytest.MonkeyPatch) -> FakeMeters:
    """Fake meters behind Encore's meter provider."""
    fake = FakeMeters()
    provider = metrics.meter_provider()
    assert isinstance(provider, metrics.MeterProvider)
    monkeypatch.setattr(provider, "_backend", fake)
    monkeypatch.setattr(provider, "_meters", {})
    return fake


class Outcome(TypedDict):
    method: str
    statusCode: int
    cached: bool


class Plan(Enum):
    FREE = "free"


SCOPES = [("service", "orders."), ("shared", ""), ("global", "")]


@pytest.mark.parametrize(("scope", "prefix"), SCOPES)
def test_every_metric_is_an_instrument_of_the_meter_encore(
    meters: FakeMeters, scope: Any, prefix: str
):
    # A service's own is exported as `<service>.<name>`, of the hosted
    # service, `orders`; a shared or global one keeps its name.
    plain = [
        (metrics.Counter, "counter"),
        (metrics.UpDownCounter, "up_down_counter"),
        (metrics.Gauge, "gauge"),
    ]
    for cls, kind in plain:
        cls(f"{cls.__name__}_m", scope=scope, unit="s", description="d")
        assert meters.instruments[-1].registration == (
            "encore.sdk",
            _version(),
            None,
            None,
            kind,
            f"{prefix}{cls.__name__}_m",
            "s",
            "d",
            None,
        )
    metrics.Histogram("h", scope=scope, buckets=[0.1, 1])
    assert meters.instruments[-1].registration[4:] == (
        "histogram",
        f"{prefix}h",
        "",
        "",
        [0.1, 1],
    )
    metrics.HistogramGroup[Outcome]("hg", scope=scope, unit="ms", buckets=[5])
    assert meters.instruments[-1].registration[4:] == (
        "histogram",
        f"{prefix}hg",
        "ms",
        "",
        [5],
    )


def test_the_scope_defaults_to_the_services_own(meters: FakeMeters):
    metrics.Counter("c")
    metrics.GaugeGroup[Outcome]("g")
    assert [i.registration[5] for i in meters.instruments] == ["orders.c", "orders.g"]


def test_an_unknown_scope_is_a_value_error(meters: FakeMeters):
    for make in [
        lambda: metrics.Counter("c", scope=cast(Any, "app")),
        lambda: metrics.Histogram("h", scope=cast(Any, "app")),
        lambda: metrics.CounterGroup[Outcome]("g", scope=cast(Any, "app")),
        lambda: metrics.HistogramGroup[Outcome]("hg", scope=cast(Any, "app")),
    ]:
        with pytest.raises(ValueError, match="'app'"):
            make()
    assert meters.instruments == []


def test_recording(meters: FakeMeters):
    c = metrics.Counter("c")
    c.increment()
    c.add(5)
    c.add(2.5)
    u = metrics.UpDownCounter("u", scope="shared")
    u.increment()
    u.decrement()
    u.add(-2)
    metrics.Gauge("g", scope="global").set(7)
    metrics.Histogram("h").record(0.25)
    assert [[r[:2] for r in i.records] for i in meters.instruments] == [
        [(1, None), (5, None), (2.5, None)],
        [(1, None), (-1, None), (-2, None)],
        [(7, None)],
        [(0.25, None)],
    ]


@pytest.mark.parametrize("scope", ["service", "shared", "global"])
def test_groups_record_their_labels_as_attributes(meters: FakeMeters, scope: Any):
    groups = [
        (metrics.CounterGroup, metrics.Counter, "increment"),
        (metrics.UpDownCounterGroup, metrics.UpDownCounter, "increment"),
        (metrics.GaugeGroup, metrics.Gauge, "set"),
        (metrics.HistogramGroup, metrics.Histogram, "record"),
    ]
    labels: Outcome = {"method": "GET", "statusCode": 200, "cached": True}
    for group_cls, plain_cls, record in groups:
        group = group_cls[Outcome](f"{group_cls.__name__}_g", scope=scope)
        metric = group.with_labels(labels)
        assert type(metric) is plain_cls
        getattr(metric, record)(*(() if record == "increment" else (1,)))
        group.with_labels(labels)
        assert len(meters.instruments) == 1
        assert meters.instruments[0].records == [
            (1, {"method": "GET", "status_code": 200, "cached": True}, None)
        ]
        meters.instruments.clear()

    other = metrics.CounterGroup[dict]("other")
    other.with_labels({"HTTPStatus": 404, "userID": "u"}).increment()
    assert meters.instruments[0].records[0][1] == {
        "http_status": 404,
        "user_id": "u",
    }
    for value in [1.5, Plan.FREE, None]:
        with pytest.raises(TypeError, match="label 'plan'"):
            other.with_labels({"plan": value})


def test_named_binds_record_under_the_name_with_the_declarations_options(
    meters: FakeMeters,
):
    # The declaration's unit, description and buckets are the runtime's to
    # fill in; the name is never a service's.
    served = metrics.CounterGroup[Outcome].named("served")
    assert type(served) is metrics.CounterGroup
    labels: Outcome = {"method": "GET", "statusCode": 200, "cached": False}
    served.with_labels(labels).increment()
    metrics.Histogram.named("latency").record(0.5)
    metrics.UpDownCounter.named("in_flight").decrement()
    metrics.GaugeGroup[Outcome].named("depth").with_labels(labels).set(3)
    assert [i.registration[4:] for i in meters.instruments] == [
        ("counter", "served", "", "", None),
        ("histogram", "latency", "", "", None),
        ("up_down_counter", "in_flight", "", "", None),
        ("gauge", "depth", "", "", None),
    ]


def test_a_reference_records_to_its_metric(meters: FakeMeters):
    counter = metrics.Counter("refs", scope="shared")
    assert counter.ref() is counter
    counter.ref().increment()
    group = metrics.CounterGroup[Request]("refs_by_route")
    assert group.ref() is group
    group.ref().with_labels(Request(routeName="/", retried=True)).increment()
    assert [i.records for i in meters.instruments] == [
        [(1, None, None)],
        [(1, {"route_name": "/", "retried": True}, None)],
    ]


def test_the_module_exports_the_public_api_alone():
    assert sorted(n for n in vars(metrics) if not n.startswith("_")) == sorted(
        metrics.__all__
    )


@dataclass(frozen=True)
class Request:
    routeName: str
    retried: bool


def test_dataclass_labels_record_their_fields(meters: FakeMeters):
    group = metrics.CounterGroup[Request]("requests_by_route")
    group.with_labels(Request(routeName="/orders", retried=False)).increment()
    assert meters.instruments[0].records == [
        (1, {"route_name": "/orders", "retried": False}, None)
    ]
    with pytest.raises(TypeError):
        group.with_labels(cast(Any, Request))


def test_records_through_the_runtime():
    class Labels(TypedDict):
        region: str

    metrics.Counter("runtime_counter").increment()
    metrics.HistogramGroup[Labels]("runtime_histogram", buckets=[1]).with_labels(
        {"region": "eu"}
    ).record(0.5)
