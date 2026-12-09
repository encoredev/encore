"""Python view of the native request span managed by ``encore.run``.

The Rust HTTP server starts and ends each request's span. While the app handles
a request, ``RequestSpan`` is installed as the active OpenTelemetry span so
calls such as ``trace.get_current_span().set_attribute(...)`` update the
server's span directly.
"""

from __future__ import annotations

import traceback
from typing import Any, Mapping, Optional, Union

from opentelemetry import trace
from opentelemetry.trace import SpanContext, Status, StatusCode
from opentelemetry.util import types

_STATUS = {StatusCode.UNSET: 0, StatusCode.OK: 1, StatusCode.ERROR: 2}


class RequestSpan(trace.Span):
    """OpenTelemetry ``Span`` backed by Encore's native HTTP request span."""

    def __init__(self, request: Any, ctx: SpanContext) -> None:
        self._request = request
        self._ctx = ctx

    def get_span_context(self) -> SpanContext:
        """Return the span's ``SpanContext``."""
        return self._ctx

    def is_recording(self) -> bool:
        """Return ``True`` if the span is sampled and the request has not finished."""
        return self._request.span_recording

    def set_attribute(self, key: str, value: types.AttributeValue) -> None:
        """Set a single attribute on the request span."""
        self._request.span_set_attribute(key, value)

    def set_attributes(self, attributes: Mapping[str, types.AttributeValue]) -> None:
        """Set multiple attributes on the request span."""
        for key, value in attributes.items():
            self._request.span_set_attribute(key, value)

    def add_event(
        self,
        name: str,
        attributes: types.Attributes = None,
        timestamp: Optional[int] = None,
    ) -> None:
        """Add an event at the current time or ``timestamp`` (nanoseconds since Unix epoch)."""
        pairs = list(attributes.items()) if attributes else None
        self._request.span_add_event(name, pairs, timestamp)

    def add_link(
        self, context: SpanContext, attributes: types.Attributes = None
    ) -> None:
        """No-op: server-managed request spans do not support adding links."""

    def update_name(self, name: str) -> None:
        """Rename the span."""
        self._request.span_update_name(name)

    def set_status(
        self, status: Union[Status, StatusCode], description: Optional[str] = None
    ) -> None:
        """Set the span's status code and optional description."""
        if isinstance(status, Status):
            code, description = status.status_code, status.description
        else:
            code = status
        self._request.span_set_status(_STATUS[code], description)

    def record_exception(
        self,
        exception: BaseException,
        attributes: types.Attributes = None,
        timestamp: Optional[int] = None,
        escaped: bool = False,
    ) -> None:
        """Record ``exception`` as an OpenTelemetry ``exception`` span event."""
        event: dict[str, Any] = {
            "exception.type": type(exception).__qualname__,
            "exception.message": str(exception),
            "exception.stacktrace": "".join(
                traceback.format_exception(
                    type(exception), exception, exception.__traceback__
                )
            ),
            "exception.escaped": str(escaped),
        }
        if attributes:
            event.update(attributes)
        self.add_event("exception", event, timestamp)

    def end(self, end_time: Optional[int] = None) -> None:
        """No-op: the HTTP server ends the request span when the response completes."""

    def __repr__(self) -> str:
        """Return a debug representation with trace and span IDs."""
        return f"RequestSpan(trace_id={self._ctx.trace_id:032x}, span_id={self._ctx.span_id:016x})"
