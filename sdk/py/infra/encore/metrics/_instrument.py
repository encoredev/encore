"""``opentelemetry.metrics`` instruments backed by the Encore runtime.

Each measurement crosses the native boundary once with its attributes and active
span context.
"""

from __future__ import annotations

from types import GeneratorType
from typing import Callable, Iterable, Optional, Protocol, Sequence, cast

from opentelemetry import metrics, trace
from opentelemetry.context import Context
from opentelemetry.metrics import CallbackOptions, Observation
from opentelemetry.util import types

from ..internal._instrumentation import sdk_logger
from ..tracing._encode import ctx_bytes
from ..tracing._span import Span

logger = sdk_logger(__name__)


class Native(Protocol):
    """Protocol for a registered native ``Instrument`` handle."""

    @property
    def id(self) -> int: ...

    def record(
        self,
        value: float,
        attrs: types.Attributes = None,
        span: Optional[bytes] = None,
    ) -> None: ...


def span_ctx(context: Optional[Context]) -> Optional[bytes]:
    """Return the 25-byte encoded context of the sampled span in ``context``, if any.

    Uses the current context when ``context`` is ``None``; attached as an exemplar.
    """
    span = trace.get_current_span(context)
    if type(span) is Span:
        return span.ctx_bytes if span._sampled else None
    if not isinstance(span, trace.Span):
        return None
    sc = span.get_span_context()
    return ctx_bytes(sc) if sc.trace_flags.sampled and sc.is_valid else None


class Counter(metrics.Counter):
    def __init__(
        self, native: Native, name: str, unit: str = "", description: str = ""
    ) -> None:
        self._record = native.record
        self.name, self.unit, self.description = name, unit, description

    def add(
        self,
        amount: float,
        attributes: types.Attributes = None,
        context: Optional[Context] = None,
    ) -> None:
        self._record(amount, attributes, span_ctx(context))


class UpDownCounter(metrics.UpDownCounter):
    def __init__(
        self, native: Native, name: str, unit: str = "", description: str = ""
    ) -> None:
        self._record = native.record
        self.name, self.unit, self.description = name, unit, description

    def add(
        self,
        amount: float,
        attributes: types.Attributes = None,
        context: Optional[Context] = None,
    ) -> None:
        self._record(amount, attributes, span_ctx(context))


class Histogram(metrics.Histogram):
    def __init__(
        self, native: Native, name: str, unit: str = "", description: str = ""
    ) -> None:
        self._record = native.record
        self.name, self.unit, self.description = name, unit, description

    def record(
        self,
        amount: float,
        attributes: types.Attributes = None,
        context: Optional[Context] = None,
    ) -> None:
        self._record(amount, attributes, span_ctx(context))


class Gauge(metrics._Gauge):
    def __init__(
        self, native: Native, name: str, unit: str = "", description: str = ""
    ) -> None:
        self._record = native.record
        self.name, self.unit, self.description = name, unit, description

    def set(
        self,
        amount: float,
        attributes: types.Attributes = None,
        context: Optional[Context] = None,
    ) -> None:
        self._record(amount, attributes, span_ctx(context))


Callback = Callable[[CallbackOptions], Iterable[Observation]]


def _callable(callback: metrics.CallbackT) -> Callback:
    """Normalize a callback function or generator into a callable accepting ``CallbackOptions``."""
    if not isinstance(callback, GeneratorType):
        return cast(Callback, callback)
    # Prime the generator to its first yield.
    next(callback)

    def send(options: CallbackOptions) -> Iterable[Observation]:
        try:
            return callback.send(options)
        except StopIteration:
            return ()

    return send


class _Observable:
    """Base observable instrument that evaluates callbacks during runtime collection."""

    def __init__(
        self,
        native: Native,
        name: str,
        callbacks: Optional[Sequence[metrics.CallbackT]] = None,
        unit: str = "",
        description: str = "",
    ) -> None:
        self._native = native
        self._id = native.id
        self._callbacks = [_callable(cb) for cb in callbacks or ()]
        self.name, self.unit, self.description = name, unit, description

    def observe(
        self,
        options: CallbackOptions,
        out: list[tuple[int, float, types.Attributes]],
    ) -> None:
        """Append observations from each callback to ``out``, dropping failing callbacks."""
        for callback in self._callbacks:
            try:
                observed = [
                    (self._id, o.value, o.attributes) for o in callback(options)
                ]
            except Exception:  # noqa: BLE001
                logger.exception("encore: observable instrument %s failed", self.name)
                continue
            out.extend(observed)


class ObservableCounter(_Observable, metrics.ObservableCounter):
    pass


class ObservableUpDownCounter(_Observable, metrics.ObservableUpDownCounter):
    pass


class ObservableGauge(_Observable, metrics.ObservableGauge):
    pass
