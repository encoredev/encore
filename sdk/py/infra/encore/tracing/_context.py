"""Encode and decode span contexts as the runtime's 25-byte buffers."""

from __future__ import annotations

import re

from opentelemetry import context as context_api
from opentelemetry import trace
from opentelemetry.trace import SpanContext, TraceFlags, TraceState

from ..internal import reqfields, testscope
from ._encode import CTX_LEN, ctx_bytes
from ._span import Span

#: The buffer representing an empty span context.
_NO_SPAN = bytes(CTX_LEN)

#: Wire format for a Request Context field value: unpadded base64url.
_WIRE = re.compile(r"[A-Za-z0-9_-]+")


def span_ctx_bytes(span: trace.Span) -> bytes | None:
    """Return the 25-byte context for ``span``, or ``None`` if invalid."""
    if isinstance(span, Span):
        return span.ctx_bytes
    sc = span.get_span_context()
    return ctx_bytes(sc) if sc.is_valid else None


def active_ctx_bytes(context: context_api.Context | None = None) -> bytes | None:
    """Return the span context bytes used as the parent for runtime operations.

    Returns the active span context as 25 bytes, or ``None`` if invalid. When
    the context includes the ``encore-test`` Request Context field (such as in
    requests made by a system test), the field's value is appended after the 25
    bytes (using 25 zero bytes if there is no valid span). The runtime uses this
    to attach ``encore.test.id`` to its spans, matching
    ``reqfields.span_attributes`` for spans started in Python.

    Args:
        context: The OpenTelemetry context to inspect, or ``None`` to use the
            current context.
    """
    # A system test's own operations are made for the test, under its span.
    context = testscope.own(context)
    raw = span_ctx_bytes(trace.get_current_span(context))
    test = reqfields.current(context).get(reqfields.TEST_FIELD)
    # Only a value in a field's wire form, base64url without padding: a
    # request may carry anything, and the runtime takes nothing else.
    if not test or not _WIRE.fullmatch(test):
        return raw
    return (raw or _NO_SPAN) + test.encode("ascii")


def span_context_from_bytes(raw: bytes, tracestate: str) -> SpanContext | None:
    """Decode a local ``SpanContext`` from a 25-byte buffer and tracestate.

    Returns ``None`` if the buffer is invalid. The resulting context has
    ``is_remote=False`` because it represents a span started by the runtime in
    this process (such as a request or delivered message).
    """
    if len(raw) != 25:
        return None
    ctx = SpanContext(
        trace_id=int.from_bytes(raw[:16], "big"),
        span_id=int.from_bytes(raw[16:24], "big"),
        is_remote=False,
        trace_flags=TraceFlags(raw[24]),
        trace_state=TraceState.from_header([tracestate])
        if tracestate
        else TraceState(),
    )
    return ctx if ctx.is_valid else None
