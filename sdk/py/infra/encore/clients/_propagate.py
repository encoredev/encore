"""Request Context and trace propagation for Encore's HTTP client adapters.

Request Context fields are attached only to requests targeting one of the
application's own services (matched by the origin of any URL returned by
``encore.env.service``), never to third-party APIs.

In system tests, outgoing calls to the app's services also carry the active
test ID and span context when none is already set in the current context.
"""

from __future__ import annotations

from contextlib import contextmanager
from threading import Lock
from typing import Any, Callable, Iterator, MutableMapping, Optional
from urllib.parse import urlsplit

from opentelemetry import context as context_api
from opentelemetry import trace as trace_api
from opentelemetry.trace.propagation.tracecontext import TraceContextTextMapPropagator
from opentelemetry.util.types import Attributes

from ..internal import reqfields, testscope
from ..internal._instrumentation import SDK_SCOPE
from ..tracing import tracer_provider

_DEFAULT_PORTS = {"http": 80, "https": 443}

_origins: set[tuple[str, str, Optional[int]]] = set()
_origins_lock = Lock()


def _origin(url: str) -> Optional[tuple[str, str, Optional[int]]]:
    try:
        parts = urlsplit(url)
        port = parts.port
    except ValueError:
        return None
    if not parts.scheme or parts.hostname is None:
        return None
    scheme = parts.scheme.lower()
    return (
        scheme,
        parts.hostname,
        port if port is not None else _DEFAULT_PORTS.get(scheme),
    )


def register(base_url: str) -> None:
    """Register ``base_url``'s origin as belonging to an application service."""
    origin = _origin(base_url)
    if origin is None:
        return
    with _origins_lock:
        _origins.add(origin)


def is_service(url: str) -> bool:
    """Return whether ``url`` matches the origin of a registered service base URL."""
    origin = _origin(url)
    return origin is not None and origin in _origins


def prepare(url: str, headers: MutableMapping[Any, Any], *, trace: bool = True) -> None:
    """Populate Request Context and trace headers on an outgoing request to ``url``.

    Always strips any existing Request Context headers first so redirects to
    external hosts never leak fields and service calls carry only the current
    context's fields. When ``trace=True`` (the default), injects W3C trace
    headers if a span is active and ``traceparent`` is not already set. Pass
    ``trace=False`` for clients that inject trace headers themselves (such as
    ``pyqwest``); see ``traced()``.
    """
    stale = [key for key in headers if _is_field_header(key)]
    for key in stale:
        # Deleting a key removes all its values in multidicts; check before deleting.
        if key in headers:
            del headers[key]
    if is_service(url):
        # In system tests, enrich context with the active test ID and span.
        context = testscope.outgoing()
        for name, value in reqfields.current(context).items():
            headers[reqfields.HEADER_PREFIX + name] = value
        if (
            trace
            and trace_api.get_current_span(context).get_span_context().is_valid
            and not any(_name(key) == "traceparent" for key in headers)
        ):
            _inject(headers, context)


def traced(url: str) -> Optional[context_api.Context]:
    """Return a system-test context to attach for clients that inject trace headers themselves.

    Returns ``None`` if ``url`` is not an app service, a valid span is already
    active, or no system-test span is available.
    """
    if not is_service(url):
        return None
    current = context_api.get_current()
    if trace_api.get_current_span(current).get_span_context().is_valid:
        return None
    context = testscope.outgoing(current)
    if not trace_api.get_current_span(context).get_span_context().is_valid:
        return None
    return context


def client_span(
    url: str, headers: MutableMapping[Any, Any], name: str, attributes: Attributes
) -> Optional[trace_api.Span]:
    """Inject a CLIENT child only for an internal request with a sampled parent."""
    if not is_service(url) or any(_name(key) == "traceparent" for key in headers):
        return None
    parent = trace_api.get_current_span()
    sc = parent.get_span_context()
    if not sc.is_valid or not sc.trace_flags.sampled:
        return None
    # Keep recorded Request Context fields out of transport span attributes.
    context = trace_api.set_span_in_context(parent, context_api.Context())
    span = (
        tracer_provider()
        .get_tracer(SDK_SCOPE)
        .start_span(
            name, context=context, kind=trace_api.SpanKind.CLIENT, attributes=attributes
        )
    )
    _inject(headers, trace_api.set_span_in_context(span, context))
    return span


_HTTP_METHODS = frozenset(
    "CONNECT DELETE GET HEAD OPTIONS PATCH POST PUT QUERY TRACE".split()
)


def http_span(
    url: str, headers: MutableMapping[Any, Any], method: Optional[str]
) -> Optional[trace_api.Span]:
    """Start an HTTP span unless this request belongs to a different protocol."""
    for key in headers:
        name = _name(key)
        if name == "content-type" and _name(headers[key]).startswith(
            "application/grpc"
        ):
            return None
        if name == "upgrade" and _name(headers[key]) == "websocket":
            return None
    method = (method or "").upper()
    known = method in _HTTP_METHODS
    return client_span(
        url,
        headers,
        method if known else "HTTP",
        {"http.request.method": method if known else "_OTHER"},
    )


def finish_http(
    span: trace_api.Span, status: Optional[int] = None, *, failed: bool = False
) -> None:
    """End an HTTP span without recording request data or exception text."""
    if status is not None:
        span.set_attribute("http.response.status_code", status)
    if failed or (status is not None and status >= 400):
        span.set_status(trace_api.StatusCode.ERROR)
    span.end()


@contextmanager
def http_request(
    url: str,
    headers: MutableMapping[Any, Any],
    method: Optional[str],
    *,
    span: Optional[trace_api.Span] = None,
    instrument: bool = True,
    finish: Callable[..., None] = finish_http,
) -> Iterator[Callable[[int, bool], None]]:
    """Propagate context and trace one HTTP send, optionally continuing a span."""
    if span is None and instrument:
        span = http_span(url, headers, method)
    injected = headers["traceparent"] if span is not None else None
    status = None

    def received(code: int, copied: bool) -> None:
        nonlocal status
        status = code
        # Copied headers must not carry the SDK child to another origin.
        if copied and injected is not None and clear_trace(headers, injected):
            _inject(headers, context_api.get_current())

    try:
        prepare(url, headers)
        yield received
    finally:
        if span is not None:
            finish(span, status, failed=status is None)


def clear_trace(headers: MutableMapping[Any, Any], injected: str) -> bool:
    """Remove W3C headers if they still belong to the SDK span."""
    if headers.get("traceparent") != injected:
        return False
    _drop(headers, {"traceparent", "tracestate"})
    return True


def _inject(headers: MutableMapping[Any, Any], context: context_api.Context) -> None:
    _drop(headers, {"tracestate"})
    _W3C.inject(headers, context)


def _drop(headers: MutableMapping[Any, Any], names: set[str]) -> None:
    for key in [key for key in headers if _name(key) in names]:
        if key in headers:
            del headers[key]


_W3C = TraceContextTextMapPropagator()


def _name(key: Any) -> str:
    return (key.decode("latin-1") if isinstance(key, bytes) else str(key)).lower()


def _is_field_header(name: Any) -> bool:
    if isinstance(name, bytes):
        name = name.decode("latin-1")
    return isinstance(name, str) and name.lower().startswith(reqfields.HEADER_PREFIX)
