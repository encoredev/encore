"""Request span and context helpers shared by Encore's HTTP server and middleware.

Each handled request receives a ``SERVER`` span continuing its incoming trace,
populated with OpenTelemetry's stable HTTP semantic convention attributes and
named after the route supplied by the deployed policy when available.
"""

from __future__ import annotations

from typing import Any, Iterable, Optional, Tuple, Union

from opentelemetry import context as context_api
from opentelemetry import propagate, trace
from opentelemetry.trace import Span, SpanKind, Status, StatusCode
from opentelemetry.trace.propagation.tracecontext import TraceContextTextMapPropagator

from .. import redaction
from ..internal._instrumentation import SDK_SCOPE
from ..internal import reqfields
from ..internal.runtime import EncoreError

#: Instrumentation scope name for server request spans.
SCOPE = SDK_SCOPE

_KNOWN_METHODS = frozenset(
    [
        "CONNECT",
        "DELETE",
        "GET",
        "HEAD",
        "OPTIONS",
        "PATCH",
        "POST",
        "PUT",
        "TRACE",
        "QUERY",
    ]
)

_W3C = TraceContextTextMapPropagator()


def _tracer() -> trace.Tracer:
    from ..tracing import tracer_provider

    return tracer_provider().get_tracer(SCOPE)


def has_active_span() -> bool:
    """Return whether an outer middleware has already started a valid span for this request."""
    return trace.get_current_span().get_span_context().is_valid


Headers = Iterable[Tuple[Union[str, bytes], Union[str, bytes]]]


def _text(value: Union[str, bytes]) -> str:
    return value.decode("latin-1") if isinstance(value, bytes) else value


def incoming_context(headers: Headers) -> context_api.Context:
    """Extract incoming trace context (via global propagators) and Request Context fields."""
    carrier: dict[str, str] = {}
    pairs = [(_text(k).lower(), _text(v)) for k, v in headers]
    for key, value in pairs:
        carrier.setdefault(key, value)
    ctx = propagate.extract(carrier)
    return reqfields.with_fields(reqfields.from_headers(pairs), ctx)


def fields_context(headers: Headers) -> context_api.Context:
    """Return the current context with only the Request Context fields from ``headers``.

    Used when an outer middleware already owns the request's trace span.
    """
    return reqfields.with_fields(reqfields.from_headers(headers))


def trace_headers(ctx: context_api.Context) -> dict[str, str]:
    """Serialize the W3C trace context headers for the active span in ``ctx``."""
    out: dict[str, str] = {}
    _W3C.inject(out, ctx)
    return out


def trace_metadata(
    method: str,
    raw_path: Union[bytes, str, None],
    raw_query: Union[bytes, str, None] = None,
    user_agent: Optional[str] = None,
) -> Tuple[Optional[str], Optional[str], Optional[str], Optional[str]]:
    """Return policy-redacted ``(route, path, query, user_agent)`` values."""
    if raw_path is None:
        return None, None, None, None
    target = (
        raw_path.decode("ascii", errors="surrogateescape")
        if isinstance(raw_path, bytes)
        else raw_path
    )
    if (
        not target.startswith("/")
        or not target.isascii()
        or "?" in target
        or "#" in target
    ):
        return None, None, None, None
    if raw_query:
        query = (
            raw_query.decode("ascii", errors="surrogateescape")
            if isinstance(raw_query, bytes)
            else raw_query
        )
        if query.isascii() and "#" not in query:
            target += "?" + query
    try:
        http = redaction.redactor().http(method, target)
        safe = http.request_url()
    except EncoreError:
        return None, None, None, None
    agent = None
    if user_agent:
        try:
            headers = http.request(headers=[("user-agent", user_agent)]).headers
            agent = next(
                (value for name, value in headers if name == "user-agent"), None
            )
        except (EncoreError, UnicodeError):
            pass
    return safe.route, safe.path, safe.query or None, agent or None


def start_request_span(
    ctx: context_api.Context,
    *,
    method: str,
    path: Optional[str],
    route: Optional[str],
    query: Optional[str],
    user_agent: Optional[str],
    scheme: str,
    host: Optional[str],
    port: Optional[int],
    protocol_version: Optional[str],
    client_address: Optional[str],
) -> Span:
    """Start a ``SERVER`` span for an incoming HTTP request under ``ctx``."""
    method = method.upper()
    known = method if method in _KNOWN_METHODS else "_OTHER"
    attributes: dict[str, Any] = {
        "http.request.method": known,
        "url.scheme": scheme,
    }
    if path is not None:
        attributes["url.path"] = path
    if query is not None:
        attributes["url.query"] = query
    if user_agent is not None:
        attributes["user_agent.original"] = user_agent
    if known == "_OTHER":
        attributes["http.request.method_original"] = method
    if host:
        attributes["server.address"] = host
    if port is not None:
        attributes["server.port"] = port
    if protocol_version:
        attributes["network.protocol.version"] = protocol_version
    if client_address:
        attributes["client.address"] = client_address
    name = method if known != "_OTHER" else "HTTP"
    if route is not None:
        attributes["http.route"] = route
        name = f"{name} {route}"
    return _tracer().start_span(name, ctx, kind=SpanKind.SERVER, attributes=attributes)


def split_host(host: Optional[str]) -> Tuple[Optional[str], Optional[int]]:
    """Split a ``Host`` header value into ``(address, port)``."""
    if not host:
        return None, None
    if host.startswith("["):
        address, _, rest = host[1:].partition("]")
        port = rest[1:] if rest.startswith(":") else ""
    else:
        address, _, port = host.rpartition(":") if ":" in host else (host, "", "")
    return address or None, int(port) if port.isdigit() else None


def finish_request_span(
    span: Span,
    *,
    status: Optional[int],
    error: Optional[BaseException],
) -> None:
    """End a request span with its HTTP status and any error."""
    if error is not None:
        span.record_exception(error)
        span.set_attribute("error.type", type(error).__qualname__)
        span.set_status(Status(StatusCode.ERROR, str(error) or None))
        # Unhandled exceptions result in an HTTP 500 response from the server.
        if status is None:
            status = 500
    if status is not None:
        span.set_attribute("http.response.status_code", status)
        if status >= 500:
            if error is None:
                span.set_attribute("error.type", str(status))
                span.set_status(Status(StatusCode.ERROR))
    span.end()
