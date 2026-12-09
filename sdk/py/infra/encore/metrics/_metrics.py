"""Encore metrics backed by the ``encore.sdk`` OpenTelemetry meter."""

from __future__ import annotations

import functools
import importlib.metadata
import re
from collections.abc import Mapping, Sequence
from dataclasses import fields, is_dataclass
from typing import Any, Generic, Literal, Optional, TypeVar

from opentelemetry import metrics as otel
from opentelemetry.util.types import AttributeValue

from ..internal._instrumentation import SDK_SCOPE
from ._provider import meter_provider


@functools.lru_cache(maxsize=None)
def _version() -> str:
    try:
        return importlib.metadata.version("encore-dev")
    except importlib.metadata.PackageNotFoundError:
        return ""


def _meter() -> otel.Meter:
    """Return the ``encore.sdk`` meter from Encore's meter provider."""
    return meter_provider().get_meter(SDK_SCOPE, _version())


@functools.lru_cache(maxsize=None)
def _hosted_service() -> str:
    """Return the name of the service hosted by this process, or ``""`` if none."""
    from ..env import app_meta

    hosted = app_meta().deploy.hosted_services
    return hosted[0].name if hosted else ""


_WORD = re.compile(r"(?<=[a-z0-9])(?=[A-Z])|(?<=[A-Z])(?=[A-Z][a-z])")


@functools.lru_cache(maxsize=1024)
def _snake(key: str) -> str:
    """Convert ``key`` to ``snake_case`` (e.g., ``regionName`` -> ``region_name``)."""
    return _WORD.sub("_", key).lower()


def _label(key: str, value: object) -> AttributeValue:
    """Validate and return a metric label value (``str``, ``int``, or ``bool``)."""
    # ``bool`` is a subclass of ``int``.
    if isinstance(value, (str, int)):
        return value
    raise TypeError(
        f"label {key!r} must be a str, int, or bool, got {type(value).__name__}"
    )


def _attributes(labels: object) -> dict[str, AttributeValue]:
    """Convert a mapping or dataclass instance into snake_case metric attributes."""
    if isinstance(labels, Mapping):
        items = labels.items()
    elif is_dataclass(labels) and not isinstance(labels, type):
        items = ((f.name, getattr(labels, f.name)) for f in fields(labels))
    else:
        raise TypeError("labels must be a mapping or a dataclass instance")
    return {_snake(k): _label(k, v) for k, v in items}


#: Metric ownership scope: declaring service only, shared across services, or app-wide.
_Scope = Literal["service", "shared", "global"]

_SCOPES = ("service", "shared", "global")


def _own(name: str, scope: str) -> bool:
    """Validate ``scope`` and return ``True`` if the metric is service-scoped.

    Raises:
        ValueError: If ``scope`` is not ``"service"``, ``"shared"``, or ``"global"``.
    """
    if scope not in _SCOPES:
        raise ValueError(
            f"metric {name!r}: invalid scope {scope!r} (expected one of {list(_SCOPES)!r})"
        )
    return scope == "service"


_M = TypeVar("_M", bound="_Metric")
_L = TypeVar("_L")
_R = TypeVar("_R")
_N = TypeVar("_N", bound="_Named")


def _create(
    kind: str,
    name: str,
    unit: str,
    description: str,
    buckets: Optional[Sequence[float]],
    own: bool,
) -> Any:
    """Create an OpenTelemetry instrument of ``kind``, prefixed with ``<service>.`` if ``own``."""
    meter = _meter()
    service = _hosted_service() if own else ""
    if service:
        name = f"{service}.{name}"
    if kind == "counter":
        return meter.create_counter(name, unit, description)
    if kind == "up_down_counter":
        return meter.create_up_down_counter(name, unit, description)
    if kind == "gauge":
        return meter.create_gauge(name, unit, description)
    return meter.create_histogram(
        name, unit, description, explicit_bucket_boundaries_advisory=buckets
    )


class _Metric:
    _kind = ""
    _instrument: Any
    _attributes: Optional[dict[str, AttributeValue]]

    def __init__(
        self,
        name: str,
        *,
        scope: _Scope = "service",
        unit: str = "",
        description: str = "",
        tags: Optional[Mapping[str, str]] = None,
    ) -> None:
        """Declare a metric.

        Args:
            name: The metric's name.
            scope: Ownership scope as a string literal: ``"service"`` (only the
                declaring service records to it), ``"shared"`` (services
                binding it by name may record to it), or ``"global"`` (shared
                across the entire app).
            unit: Unit of measurement (for example, ``"ms"`` or ``"By"``).
            description: Human-readable description of what the metric measures.
            tags: Optional key-value metadata for Encore policies (for example,
                ``{"data": "pci"}``). Up to 32 entries. Keys and values must
                be at most 63 characters of lowercase letters, digits, ``_``,
                and ``-``; keys must start with a letter and may not start
                with ``encore``. Must be a dict of string literals (read by
                Encore's static analyzer and ignored at runtime).
        """
        self._setup(name, unit, description, None, _own(name, scope))

    def _setup(
        self,
        name: str,
        unit: str,
        description: str,
        buckets: Optional[Sequence[float]],
        own: bool,
    ) -> None:
        self._instrument = _create(self._kind, name, unit, description, buckets, own)
        self._attributes = None

    @classmethod
    def _labeled(
        cls: type[_M], instrument: Any, attributes: dict[str, AttributeValue]
    ) -> _M:
        metric = cls.__new__(cls)
        metric._instrument = instrument
        metric._attributes = attributes
        return metric

    def ref(self: _R) -> _R:
        """Return a reference to this metric that can be passed to helper functions.

        Encore's static analyzer tracks which services record to a metric from
        direct references; call ``ref()`` when passing a metric handle around.
        """
        return self


class _Named:
    """Mixin providing ``named()`` to bind a shared or global metric declared elsewhere."""

    def _setup(
        self,
        name: str,
        unit: str,
        description: str,
        buckets: Optional[Sequence[float]],
        own: bool,
    ) -> None:
        raise NotImplementedError

    @classmethod
    def named(cls: type[_N], name: str) -> _N:
        """Bind a ``"shared"`` or ``"global"`` metric declared elsewhere by ``name``.

        The metric may be declared in another service or language. It inherits
        the declaration's unit, description, and bucket boundaries, and uses
        ``name`` without a service prefix.

        Args:
            name: The declared metric name as a string literal.
        """
        bound = cls.__new__(cls)
        bound._setup(name, "", "", None, False)
        return bound


class _Counter(_Metric):
    _kind = "counter"

    def increment(self) -> None:
        """Increment the counter by 1."""
        self._instrument.add(1, self._attributes)

    def add(self, amount: float) -> None:
        """Add ``amount`` to the counter.

        Negative values are ignored because counters are monotonic.
        """
        self._instrument.add(amount, self._attributes)


class _UpDownCounter(_Metric):
    _kind = "up_down_counter"

    def increment(self) -> None:
        """Increment the counter by 1."""
        self._instrument.add(1, self._attributes)

    def decrement(self) -> None:
        """Decrement the counter by 1."""
        self._instrument.add(-1, self._attributes)

    def add(self, amount: float) -> None:
        """Add ``amount`` (positive or negative) to the counter."""
        self._instrument.add(amount, self._attributes)


class _Gauge(_Metric):
    _kind = "gauge"

    def set(self, value: float) -> None:
        """Set the gauge's current value to ``value``."""
        self._instrument.set(value, self._attributes)


class _Histogram(_Metric):
    _kind = "histogram"

    def __init__(
        self,
        name: str,
        *,
        scope: _Scope = "service",
        unit: str = "",
        description: str = "",
        buckets: Optional[Sequence[float]] = None,
        tags: Optional[Mapping[str, str]] = None,
    ) -> None:
        """Declare a histogram metric.

        Args:
            name: The metric's name.
            scope: Ownership scope as a string literal: ``"service"``,
                ``"shared"``, or ``"global"``.
            unit: Unit of measurement (for example, ``"ms"`` or ``"By"``).
            description: Human-readable description of what the metric measures.
            buckets: Optional ascending bucket upper bounds. Recorded values
                fall into the first bucket whose bound is ``>= value`` (or the
                overflow bucket past the last bound). Uses OpenTelemetry's
                default buckets when omitted.
            tags: Optional key-value metadata for Encore policies (for example,
                ``{"data": "pci"}``). Up to 32 entries. Keys and values must
                be at most 63 characters of lowercase letters, digits, ``_``,
                and ``-``; keys must start with a letter and may not start
                with ``encore``. Must be a dict of string literals (read by
                Encore's static analyzer and ignored at runtime).
        """
        self._setup(name, unit, description, buckets, _own(name, scope))

    def record(self, value: float) -> None:
        """Record a sample ``value`` in the histogram."""
        self._instrument.record(value, self._attributes)


class _Group(Generic[_L, _M]):
    _handle: type[_M]
    _instrument: Any

    def __init__(
        self,
        name: str,
        *,
        scope: _Scope = "service",
        unit: str = "",
        description: str = "",
        tags: Optional[Mapping[str, str]] = None,
    ) -> None:
        """Declare a labeled metric group with the same options as a single metric."""
        self._setup(name, unit, description, None, _own(name, scope))

    def _setup(
        self,
        name: str,
        unit: str,
        description: str,
        buckets: Optional[Sequence[float]],
        own: bool,
    ) -> None:
        self._instrument = _create(
            self._handle._kind, name, unit, description, buckets, own
        )

    def with_labels(self, labels: _L) -> _M:
        """Return a metric handle bound to ``labels``.

        Cache the returned handle on hot paths to avoid rebuilding label
        attributes on every recording.
        """
        return self._handle._labeled(self._instrument, _attributes(labels))

    def ref(self: _R) -> _R:
        """Return a reference to this metric group that can be passed to helper functions.

        Encore's static analyzer tracks which services record to a metric from
        direct references; call ``ref()`` when passing a group handle around.
        """
        return self


class _HistogramGroup(_Group[_L, _M]):
    def __init__(
        self,
        name: str,
        *,
        scope: _Scope = "service",
        unit: str = "",
        description: str = "",
        buckets: Optional[Sequence[float]] = None,
        tags: Optional[Mapping[str, str]] = None,
    ) -> None:
        """Declare a labeled histogram group with the same options as ``Histogram``."""
        self._setup(name, unit, description, buckets, _own(name, scope))


class Counter(_Counter, _Named):
    """A monotonically increasing counter (for example, total requests or bytes processed).

    Declare at module level; ``scope`` determines which services may record to it.
    """


class UpDownCounter(_UpDownCounter, _Named):
    """A counter that can increase or decrease (for example, in-flight requests or queue depth).

    Declare at module level; ``scope`` determines which services may record to it.
    """


class Gauge(_Gauge, _Named):
    """A metric representing the latest point-in-time value (for example, current memory usage).

    Declare at module level; ``scope`` determines which services may record to it.
    """


class Histogram(_Histogram, _Named):
    """A metric tracking the distribution of recorded values (for example, request latency or upload size).

    Declare at module level; ``scope`` determines which services may record to it.
    """


class CounterGroup(_Group[_L, Counter], _Named):
    """A ``Counter`` partitioned by label type ``L`` (a ``TypedDict`` or dataclass)."""

    _handle = Counter


class UpDownCounterGroup(_Group[_L, UpDownCounter], _Named):
    """An ``UpDownCounter`` partitioned by label type ``L`` (a ``TypedDict`` or dataclass)."""

    _handle = UpDownCounter


class GaugeGroup(_Group[_L, Gauge], _Named):
    """A ``Gauge`` partitioned by label type ``L`` (a ``TypedDict`` or dataclass)."""

    _handle = Gauge


class HistogramGroup(_HistogramGroup[_L, Histogram], _Named):
    """A ``Histogram`` partitioned by label type ``L`` (a ``TypedDict`` or dataclass)."""

    _handle = Histogram
