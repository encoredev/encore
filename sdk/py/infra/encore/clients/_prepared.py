"""Trace header ownership across Requests prepared-request copies."""

from __future__ import annotations

import weakref
from contextlib import contextmanager
from typing import Any, Callable, Iterator, MutableMapping, Optional

from opentelemetry import context
from opentelemetry.trace import Span, SpanContext, get_current_span

from ..internal import testscope
from . import _propagate


class _Traceparent(str):
    # PreparedRequest.copy() copies header values but not request attributes.
    owner: weakref.ReferenceType[Any]
    parent: SpanContext
    forwarded: bool
    state: str | bytes | None
    original_state: str | bytes | None

    def __reduce__(self) -> tuple[type[str], tuple[str]]:
        return str, (str(self),)


def _parent() -> SpanContext:
    return get_current_span(testscope.outgoing()).get_span_context()


def _mark_trace(
    request: Any,
    headers: MutableMapping[Any, Any],
    injected: str,
    parent: SpanContext,
    original: Optional[str | bytes],
    forwarded: bool,
) -> None:
    owned = _Traceparent(injected)
    owned.owner = weakref.ref(request)
    owned.parent = parent
    owned.forwarded = forwarded
    owned.state = headers.get("tracestate")
    owned.original_state = original
    headers["traceparent"] = owned


def prepare_for_adapter(request: Any, headers: MutableMapping[Any, Any]) -> None:
    """Propagate before send, so unwrapped adapters still get context."""
    explicit = "traceparent" in headers
    original = headers.get("tracestate")
    _propagate.prepare(request.url or "", headers)
    if not explicit and (injected := headers.get("traceparent")) is not None:
        _mark_trace(request, headers, injected, _parent(), original, False)


def start_trace(request: Any, headers: MutableMapping[Any, Any]) -> Optional[Span]:
    """Start a logical HTTP span and mark the wire context as SDK-owned."""
    clear_owned_trace(headers)
    original = headers.get("tracestate")
    span = _propagate.http_span(request.url or "", headers, request.method)
    if span is not None:
        _mark_trace(
            request, headers, headers["traceparent"], _parent(), original, False
        )
    return span


def clear_owned_trace(headers: MutableMapping[Any, Any]) -> None:
    """Clear the injected headers without discarding caller-owned tracestate."""
    owned = headers.get("traceparent")
    if isinstance(owned, _Traceparent):
        del headers["traceparent"]
        if headers.get("tracestate") == owned.state:
            headers.pop("tracestate", None)
            if owned.original_state is not None:
                headers["tracestate"] = owned.original_state


def forwards_caller(request: Any, headers: MutableMapping[Any, Any]) -> bool:
    """Whether this prepared redirect copy carries the caller's context."""
    previous = headers.get("traceparent")
    return (
        isinstance(previous, _Traceparent)
        and previous.owner() is not request
        and previous.parent == _parent()
        and previous.forwarded
    )


@contextmanager
def prepared_request(
    request: Any, headers: MutableMapping[Any, Any]
) -> Iterator[Callable[[Any], None]]:
    """Trace one adapter send and preserve parent propagation on copied hops."""
    previous = headers.get("traceparent")
    parent = _parent()
    original_state = headers.get("tracestate")
    inherited = False
    if isinstance(previous, _Traceparent):
        if original_state == previous.state:
            original_state = previous.original_state
        inherited = forwards_caller(request, headers)
        if not inherited:
            clear_owned_trace(headers)

    explicit = "traceparent" in headers and not inherited
    injected = previous if inherited else None
    forwarding = False
    try:
        with _propagate.http_request(
            request.url or "", headers, request.method
        ) as received:
            if not explicit:
                injected = headers.get("traceparent")

            def record(response: Any) -> None:
                nonlocal forwarding, injected
                forwarding = response.is_redirect
                owned = injected is not None and headers.get("traceparent") == injected
                received(response.status_code, forwarding)
                if owned:
                    injected = headers.get("traceparent")

            yield record
    finally:
        if injected is not None and headers.get("traceparent") == injected:
            _mark_trace(request, headers, injected, parent, original_state, forwarding)


def scrub(request: Any) -> None:
    """Strip SDK headers without removing caller-owned trace context."""
    clear_owned_trace(request.headers)
    _propagate.prepare("", request.headers, trace=False)


def uses_digest(request: Any, auth_type: type) -> bool:
    """Whether the prepared request carries a built-in Digest response hook."""
    hooks = request.hooks.get("response") or []
    if callable(hooks):
        hooks = [hooks]
    return any(isinstance(getattr(hook, "__self__", None), auth_type) for hook in hooks)


class DigestExchange:
    """A session-owned span and context across Digest replay and redirects."""

    def __init__(self) -> None:
        self.context = context.get_current()
        self.span: Optional[Span] = None
        self.status: Optional[int] = None
        self.started = False
        self.traceparent: Optional[_Traceparent] = None

    def prepare(self, request: Any) -> None:
        headers = request.headers
        token = context.attach(self.context)
        try:
            if not self.started:
                self.started = True
                self.span = start_trace(request, headers)
                prepare_for_adapter(request, headers)
                wire = headers.get("traceparent")
                if isinstance(wire, _Traceparent):
                    self.traceparent = wire
                return
            if self.traceparent is not None and "traceparent" not in headers:
                # An external hop got a scrubbed copy, not the exchange's context.
                headers["traceparent"] = self.traceparent
                state = self.traceparent.state
                if (
                    state is not None
                    and headers.get("tracestate") == self.traceparent.original_state
                ):
                    headers["tracestate"] = state
            _propagate.prepare(request.url or "", headers, trace=False)
        finally:
            context.detach(token)

    def finish(self, *, failed: bool) -> None:
        if self.span is not None:
            _propagate.finish_http(self.span, self.status, failed=failed)
