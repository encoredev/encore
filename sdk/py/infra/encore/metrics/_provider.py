"""Encore's ``opentelemetry.metrics.MeterProvider`` backed by the native runtime."""

from __future__ import annotations

import functools
from threading import Lock
from typing import Callable, Optional, Protocol, Sequence, TypeVar

from opentelemetry import metrics
from opentelemetry.metrics import CallbackOptions
from opentelemetry.util import types

from ..internal._instrumentation import sdk_logger
from ._instrument import (
    _Observable,
    Counter,
    DisabledCounter,
    Gauge,
    DisabledGauge,
    Histogram,
    DisabledHistogram,
    Native,
    ObservableCounter,
    ObservableGauge,
    ObservableUpDownCounter,
    UpDownCounter,
    DisabledUpDownCounter,
)

logger = sdk_logger(__name__)

#: Timeout budget in milliseconds passed to observable callbacks during collection.
COLLECT_TIMEOUT_MILLIS = 1000.0

Observed = list[tuple[int, float, types.Attributes]]


class Backend(Protocol):
    """Protocol for the native ``Meters`` runtime backend."""

    def instrument(
        self,
        scope_name: str,
        scope_version: Optional[str],
        scope_schema_url: Optional[str],
        scope_attrs: types.Attributes,
        kind: str,
        name: str,
        unit: str,
        description: str,
        boundaries: Optional[Sequence[float]],
    ) -> Native: ...

    def set_collector(self, collect: Callable[[], Observed]) -> None: ...


Sync = TypeVar("Sync", Counter, UpDownCounter, Histogram, Gauge)
Async = TypeVar("Async", ObservableCounter, ObservableUpDownCounter, ObservableGauge)


class Meter(metrics.Meter):
    """OpenTelemetry meter for a single instrumentation scope.

    Creating a synchronous instrument with matching parameters returns the
    previously created instance.
    """

    def __init__(
        self,
        provider: MeterProvider,
        name: str,
        version: Optional[str],
        schema_url: Optional[str],
        attributes: types.Attributes,
    ) -> None:
        super().__init__(name, version, schema_url)
        self._provider = provider
        self._attributes = attributes
        # Fixed at runtime startup. Older or custom backends may omit the flag.
        self._enabled = getattr(provider._backend, "enabled", True)
        self._sync: dict[tuple, metrics.Instrument] = {}
        self._lock = Lock()

    def _native(
        self,
        kind: str,
        name: str,
        unit: str,
        description: str,
        boundaries: Optional[Sequence[float]] = None,
    ) -> Native:
        return self._provider._backend.instrument(
            self.name,
            self.version,
            self.schema_url,
            self._attributes,
            kind,
            name,
            unit or "",
            description or "",
            None if boundaries is None else list(boundaries),
        )

    def _sync_instrument(
        self,
        cls: type[Sync],
        kind: str,
        name: str,
        unit: str,
        description: str,
        boundaries: Optional[Sequence[float]] = None,
    ) -> Sync:
        key = (
            kind,
            name.lower(),
            unit,
            description,
            None if boundaries is None else tuple(boundaries),
        )
        with self._lock:
            instrument = self._sync.get(key)
            if not isinstance(instrument, cls):
                native = self._native(kind, name, unit, description, boundaries)
                instrument = self._sync[key] = cls(native, name, unit, description)
            return instrument

    def _observable(
        self,
        cls: type[Async],
        kind: str,
        name: str,
        callbacks: Optional[Sequence[metrics.CallbackT]],
        unit: str,
        description: str,
    ) -> Async:
        native = self._native(kind, name, unit, description)
        instrument = cls(native, name, callbacks, unit, description)
        self._provider._observe(instrument)
        return instrument

    def create_counter(
        self, name: str, unit: str = "", description: str = ""
    ) -> Counter:
        return self._sync_instrument(
            Counter if self._enabled else DisabledCounter,
            "counter",
            name,
            unit,
            description,
        )

    def create_up_down_counter(
        self, name: str, unit: str = "", description: str = ""
    ) -> UpDownCounter:
        return self._sync_instrument(
            UpDownCounter if self._enabled else DisabledUpDownCounter,
            "up_down_counter",
            name,
            unit,
            description,
        )

    def create_histogram(
        self,
        name: str,
        unit: str = "",
        description: str = "",
        *,
        explicit_bucket_boundaries_advisory: Optional[Sequence[float]] = None,
    ) -> Histogram:
        return self._sync_instrument(
            Histogram if self._enabled else DisabledHistogram,
            "histogram",
            name,
            unit,
            description,
            explicit_bucket_boundaries_advisory,
        )

    def create_gauge(self, name: str, unit: str = "", description: str = "") -> Gauge:
        return self._sync_instrument(
            Gauge if self._enabled else DisabledGauge, "gauge", name, unit, description
        )

    def create_observable_counter(
        self,
        name: str,
        callbacks: Optional[Sequence[metrics.CallbackT]] = None,
        unit: str = "",
        description: str = "",
    ) -> ObservableCounter:
        return self._observable(
            ObservableCounter,
            "observable_counter",
            name,
            callbacks,
            unit,
            description,
        )

    def create_observable_up_down_counter(
        self,
        name: str,
        callbacks: Optional[Sequence[metrics.CallbackT]] = None,
        unit: str = "",
        description: str = "",
    ) -> ObservableUpDownCounter:
        return self._observable(
            ObservableUpDownCounter,
            "observable_up_down_counter",
            name,
            callbacks,
            unit,
            description,
        )

    def create_observable_gauge(
        self,
        name: str,
        callbacks: Optional[Sequence[metrics.CallbackT]] = None,
        unit: str = "",
        description: str = "",
    ) -> ObservableGauge:
        return self._observable(
            ObservableGauge,
            "observable_gauge",
            name,
            callbacks,
            unit,
            description,
        )


class MeterProvider(metrics.MeterProvider):
    """Encore's meter provider, managing one ``Meter`` per instrumentation scope.

    Use ``meter_provider()`` to access the process-wide instance. Invokes all
    registered observable instrument callbacks together when the runtime
    collects metrics.
    """

    def __init__(self, backend: Backend) -> None:
        self._backend = backend
        self._meters: dict[tuple, Meter] = {}
        self._observables: list[_Observable] = []
        self._lock = Lock()
        try:
            backend.set_collector(self._collect)
        except RuntimeError as err:
            # Another provider already registered its collector with the runtime.
            logger.warning("observable instruments will not be collected: %s", err)

    def get_meter(
        self,
        name: str,
        version: Optional[str] = None,
        schema_url: Optional[str] = None,
        attributes: types.Attributes = None,
    ) -> Meter:
        key = (
            name,
            version or "",
            schema_url or "",
            tuple((k, repr(v)) for k, v in sorted(attributes.items()))
            if attributes
            else (),
        )
        with self._lock:
            meter = self._meters.get(key)
            if meter is None:
                meter = self._meters[key] = Meter(
                    self, name, version, schema_url, attributes
                )
            return meter

    def _observe(self, instrument: _Observable) -> None:
        with self._lock:
            self._observables.append(instrument)

    def _collect(self) -> Observed:
        """Collect observations from all registered observable instruments."""
        options = CallbackOptions(timeout_millis=COLLECT_TIMEOUT_MILLIS)
        with self._lock:
            observables = list(self._observables)
        out: Observed = []
        for instrument in observables:
            instrument.observe(options, out)
        return out


@functools.cache
def meter_provider() -> MeterProvider:
    """Return the process-wide Encore ``MeterProvider`` backed by the native runtime."""
    from ..internal.runtime import runtime

    return MeterProvider(runtime().meters())
