"""A recording span with Python-owned state.

Ending a span crosses to the native runtime once.
"""

from __future__ import annotations

import threading
import time
import traceback
from typing import Any, Mapping, Optional, Protocol, Sequence

from opentelemetry import trace
from opentelemetry.trace import (
    Link,
    SpanContext,
    SpanKind,
    Status,
    StatusCode,
    TraceFlags,
    TraceState,
)
from opentelemetry.util import types

from ..internal._instrumentation import sdk_logger
from ._encode import MAX_COUNT, Event, Scope, encode_end

logger = sdk_logger(__name__)


class Backend(Protocol):
    """The runtime's span lifecycle calls (the native ``Pipeline``)."""

    def start_span(
        self,
        name: str,
        kind: int,
        parent: Optional[bytes],
        tracestate: Optional[str],
        start_unix_nanos: Optional[int],
        packed: bytes,
    ) -> tuple[bytes, str, int, int]: ...

    def end_span(self, packed: bytes) -> None: ...


class Span(trace.Span):
    """A recording span: identity plus accumulated data."""

    def __init__(
        self,
        *,
        backend: Backend,
        scope: Scope,
        ctx_bytes: bytes,
        tracestate: str,
        name: str,
        kind: SpanKind,
        parent_span_id: bytes | None,
        start_unix_nanos: int,
        start_mono_nanos: int,
        attributes: types.Attributes = None,
        links: Sequence[Link] | None = None,
    ) -> None:
        self.ctx_bytes = ctx_bytes
        self._backend = backend
        self._scope = scope
        self._tracestate = tracestate
        self._name = name
        self._kind = kind
        self._parent_span_id = parent_span_id
        self._start_unix_nanos = start_unix_nanos
        self._start_mono_nanos = start_mono_nanos
        self._sampled = bool(ctx_bytes[24] & TraceFlags.SAMPLED)
        self._attrs: dict[str, Any] = {}
        self._links: list[Link] = list(links or ())[:MAX_COUNT] if self._sampled else []
        self._events: list[Event] = []
        self._status = Status(StatusCode.UNSET)
        self._ended = False
        self._lock = threading.Lock()
        self._ctx: SpanContext | None = None
        if self._sampled and attributes:
            self.set_attributes(attributes)

    # `name` and `kind` mirror the SDK's `ReadableSpan`; instrumentations read them.
    @property
    def name(self) -> str:
        return self._name

    @property
    def kind(self) -> SpanKind:
        return self._kind

    def get_span_context(self) -> SpanContext:
        if self._ctx is None:
            b = self.ctx_bytes
            self._ctx = SpanContext(
                trace_id=int.from_bytes(b[0:16], "big"),
                span_id=int.from_bytes(b[16:24], "big"),
                is_remote=False,
                trace_flags=TraceFlags(b[24]),
                trace_state=TraceState.from_header([self._tracestate])
                if self._tracestate
                else TraceState(),
            )
        return self._ctx

    def is_recording(self) -> bool:
        """Return whether the span is sampled and has not ended."""
        return self._sampled and not self._ended

    def _mutable(self, op: str) -> bool:
        if self._ended:
            logger.warning("encore: %s on ended span %s", op, self._name)
            return False
        return True

    def set_attribute(self, key: str, value: types.AttributeValue) -> None:
        if not self._sampled or not self._mutable("set_attribute"):
            return
        if not key or value is None:
            return
        if key not in self._attrs and len(self._attrs) >= MAX_COUNT:
            return
        self._attrs[key] = value

    def set_attributes(self, attributes: Mapping[str, types.AttributeValue]) -> None:
        if not self._sampled:
            return
        for k, v in attributes.items():
            self.set_attribute(k, v)

    def add_event(
        self,
        name: str,
        attributes: types.Attributes = None,
        timestamp: int | None = None,
    ) -> None:
        if not self._sampled or not self._mutable("add_event"):
            return
        if len(self._events) >= MAX_COUNT:
            return
        self._events.append(
            Event(name, time.time_ns() if timestamp is None else timestamp, attributes)
        )

    def add_link(
        self, context: SpanContext, attributes: types.Attributes = None
    ) -> None:
        if not self._sampled or not self._mutable("add_link"):
            return
        if not context.is_valid:
            return
        if len(self._links) < MAX_COUNT:
            self._links.append(Link(context, attributes))

    def update_name(self, name: str) -> None:
        if not self._mutable("update_name"):
            return
        self._name = name

    def set_status(
        self, status: Status | StatusCode, description: str | None = None
    ) -> None:
        if not self._sampled or not self._mutable("set_status"):
            return
        if isinstance(status, StatusCode):
            status = Status(status, description)
        # OK is final; UNSET never overrides.
        if status.status_code is StatusCode.UNSET:
            return
        if self._status.status_code is StatusCode.OK:
            return
        self._status = status

    def record_exception(
        self,
        exception: BaseException,
        attributes: types.Attributes = None,
        timestamp: int | None = None,
        escaped: bool = False,
    ) -> None:
        if not self._sampled:
            return
        attrs: dict[str, Any] = {
            "exception.type": type(exception).__qualname__,
            "exception.message": str(exception),
            "exception.stacktrace": "".join(
                traceback.format_exception(
                    type(exception), exception, exception.__traceback__
                )
            ),
        }
        if attributes:
            attrs.update(attributes)
        self.add_event("exception", attrs, timestamp)

    def end(self, end_time: int | None = None) -> None:
        with self._lock:
            if self._ended:
                logger.warning("encore: end called twice on span %s", self._name)
                return
            self._ended = True
        # The runtime keeps no state between start and end.
        if not self._sampled:
            return
        status = self._status
        try:
            self._backend.end_span(
                encode_end(
                    scope=self._scope,
                    name=self._name,
                    kind=self._kind.value,
                    status_code=status.status_code.value,
                    status_message=(status.description or "")
                    if status.status_code is StatusCode.ERROR
                    else "",
                    tracestate=self._tracestate,
                    ctx=self.ctx_bytes,
                    parent_span_id=self._parent_span_id,
                    start_unix_nanos=self._start_unix_nanos,
                    start_mono_nanos=self._start_mono_nanos,
                    end_unix_nanos=0 if end_time is None else end_time,
                    attributes=self._attrs,
                    events=self._events,
                    links=self._links,
                )
            )
        except Exception:
            logger.exception("encore: failed to end span %s", self._name)

    def __repr__(self) -> str:
        return f"Span(name={self._name!r}, ctx={self.ctx_bytes.hex()})"
